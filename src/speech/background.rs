use super::*;
use std::collections::HashSet;
use tokio::{sync::mpsc, task::JoinSet, time::sleep};

const QUEUE: usize = 16;
#[derive(Default)]
pub(super) struct Stats {
    pending: HashSet<(String, Recording)>,
    completed: u64,
    cached: u64,
    deferred: u64,
    dropped: u64,
    failed: u64,
}
pub fn health(events: &Events) -> Value {
    let stats = events.speech().stats.lock().unwrap();
    json!({"pending":stats.pending.len(),"completed":stats.completed,"cached":stats.cached,
        "deferred":stats.deferred,"dropped":stats.dropped,"failed":stats.failed})
}

impl Stats {
    fn enqueue(&mut self, label: &str, r: Recording, tx: &mpsc::Sender<Recording>) {
        let key = (label.to_owned(), r);
        if self.pending.contains(&key) {
            return;
        }
        if tx.try_send(r).is_ok() {
            self.pending.insert(key);
        } else {
            self.dropped += 1;
        }
    }
}

fn selected(rules: &str, label: &str, r: Recording, telegram: bool) -> bool {
    rules.split(',').any(|rule| {
        let mut fields = rule.trim().split(':');
        if fields.next() != Some(label) {
            return false;
        }
        let Some(chat) = fields.next() else {
            return false;
        };
        if chat == "*" {
            return telegram && fields.next().is_none();
        }
        chat == r.chat.to_string()
            && fields
                .next()
                .is_none_or(|t| r.topic.is_some_and(|topic| t == topic.to_string()))
            && fields.next().is_none()
    })
}
pub(super) fn allowed(app: &App, label: &str, r: Recording, tg: bool) -> bool {
    app.enabled("media")
        && r.note.is_some()
        && app.config.flag("TG_MIRROR_SYNC_ENABLED", true)
        && app
            .config
            .get("TG_MIRROR_AUTO_STT_PROVIDER")
            .unwrap_or("external")
            == if tg { "telegram" } else { "external" }
        && app.config.allows(r.chat, r.topic)
        && app
            .config
            .get("TG_MIRROR_AUTO_STT")
            .is_some_and(|rules| selected(rules, label, r, tg))
}
#[derive(Debug)]
struct Deferred(u64);
impl std::fmt::Display for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RATE_LIMITED")
    }
}
impl std::error::Error for Deferred {}

async fn process(
    app: &App,
    a: &Account,
    r: Recording,
    tg: bool,
    recognized: &mut Option<Value>,
) -> Result<bool> {
    ensure!(allowed(app, &a.label, r, tg), "ACCESS_DENIED");
    let _upload = if tg {
        None
    } else {
        Some(external::reserve(&app.events, &a.label, r).await)
    };
    r.current(app, &a.label, true, true)?;
    if r.cached(app, a)?.is_some() {
        return Ok(true);
    }
    app.charge(&a.label, "sync_media", Some(r.chat))?;
    // Keep an accepted provider response through a flood wait on the final live check.
    if let Some(data) = recognized.as_ref() {
        r.verify(app, a, true).await?;
        r.save_auto(app, &a.label, data, true)?;
        return Ok(false);
    }
    let flight = tg.then(|| telegram::request(app, a, r, true));
    let data = if let Some(request) = &flight {
        let text = timeout(Duration::from_secs(120), request.clone())
            .await?
            .map_err(|detail| match detail["retry_after_sec"].as_u64() {
                Some(seconds) => anyhow::Error::new(Deferred(seconds)),
                None => anyhow::anyhow!("TRANSCRIBE_FAILED"),
            })?;
        let Some(text) = text else { return Ok(true) };
        json!({"text":text,"origin":"telegram","model":"telegram"})
    } else {
        let (_, msg) = r.verify(app, a, true).await?;
        let media = msg.media().context("NO_AUDIO")?;
        let size = media
            .size()
            .filter(|n| (1..=external::MAX_BYTES).contains(n))
            .context("MEDIA_TOO_LARGE: invalid document size")?;
        let mut download = a.client.iter_download(&media);
        let mut bytes = Vec::new();
        while let Some(chunk) = download.next().await? {
            ensure!(chunk.len() <= size - bytes.len(), "MEDIA_TOO_LARGE");
            bytes.extend_from_slice(&chunk);
        }
        ensure!(bytes.len() == size, "INVALID_MEDIA: incomplete document");
        let row = crate::record::message(&msg);
        let mime = if r.note == Some(Note::Round) {
            "video/mp4"
        } else {
            row["media"]["mime"].as_str().unwrap_or("audio/ogg")
        };
        let Some(data) = app
            .audited(external::recognize(
                app,
                a,
                r,
                &bytes,
                mime,
                external::Mode::Background,
            ))
            .await?
        else {
            return Ok(true);
        };
        data
    };
    let data = recognized.insert(data);
    r.verify(app, a, true).await?;
    r.save_auto(app, &a.label, data, true)?;
    Ok(false)
}

async fn consume(app: App, label: String, mut rx: mpsc::Receiver<Recording>, tg: bool) {
    while let Some(r) = rx.recv().await {
        let mut recognized = None;
        loop {
            let result = timeout(Duration::from_secs(180), async {
                let a = app.account(&label)?;
                process(&app, &a, r, tg, &mut recognized)
                    .await
                    .inspect_err(|e| app.rpc_error(&a, e))
            })
            .await;
            if let Ok(Err(err)) = &result
                && let Some(seconds) = err
                    .downcast_ref::<Deferred>()
                    .map(|d| d.0)
                    .or_else(|| crate::failure(err)["error"]["retry_after_sec"].as_u64())
            {
                app.events.speech().stats.lock().unwrap().deferred += 1;
                sleep(Duration::from_secs(seconds.max(1))).await;
                continue;
            }
            let mut stats = app.events.speech().stats.lock().unwrap();
            stats.pending.remove(&(label.clone(), r));
            match result {
                Ok(Ok(true)) => stats.cached += 1,
                Ok(Ok(false)) => stats.completed += 1,
                _ => stats.failed += 1,
            }
            break;
        }
    }
}

pub fn worker(app: App) -> impl Future<Output = ()> {
    let events = app.events.subscribe();
    listen(app, events)
}

async fn listen(app: App, mut events: broadcast::Receiver<Value>) {
    let Some(rules) = app.config.get("TG_MIRROR_AUTO_STT") else {
        return;
    };
    if !app.enabled("media") || !app.config.flag("TG_MIRROR_SYNC_ENABLED", true) {
        return;
    }
    let tg = match app
        .config
        .get("TG_MIRROR_AUTO_STT_PROVIDER")
        .unwrap_or("external")
    {
        "telegram" => true,
        "external"
            if app
                .config
                .get("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY")
                .is_some() =>
        {
            false
        }
        _ => return,
    };
    let mut queues = HashMap::new();
    let mut tasks = JoinSet::new();
    for label in &app.config.labels {
        if !rules
            .split(',')
            .any(|s| s.trim().split(':').next() == Some(label))
        {
            continue;
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        queues.insert(label.as_str(), tx);
        tasks.spawn(consume(app.clone(), label.clone(), rx, tg));
    }
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                app.events.speech().stats.lock().unwrap().dropped += n;
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if event["kind"] != "new"
            || event["out"] != false
            || !matches!(kind(&event), "voice" | "video_note")
        {
            continue;
        }
        let Some(label) = event["account"].as_str() else {
            continue;
        };
        let Some(tx) = queues.get(label) else {
            continue;
        };
        let Some(r) = Recording::from_row(&event) else {
            continue;
        };
        if !allowed(&app, label, r, tg) {
            continue;
        }
        app.events
            .speech()
            .stats
            .lock()
            .unwrap()
            .enqueue(label, r, tx);
    }
}

#[test]
fn selectors_require_exact_scope() {
    let r = Recording {
        chat: -42,
        id: 1,
        source: 7,
        topic: Some(3),
        note: Some(Note::Voice),
    };
    assert!(selected("a:12, b:-42:3", "b", r, false));
    assert!(!selected("b:-42:4", "b", r, true));
    assert!(!selected("b:*", "b", r, false));
    assert!(selected("b:*", "b", r, true));
    assert!(!selected("a:*", "b", r, true));
    assert!(!selected("b:-042:3", "b", r, false));
    assert!(!selected("b:-42:03", "b", r, false));
    assert!(!selected("b:+42", "b", Recording { chat: 42, ..r }, false));
}

#[tokio::test]
async fn background_consent_is_provider_and_topic_specific() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = crate::Config::from_values(
        [
            ("TELEGRAM_EXPOSED_TOOLS".into(), "media".into()),
            ("TELEGRAM_ALLOWED_CHAT_IDS".into(), "37:7".into()),
            ("TG_MIRROR_AUTO_STT".into(), "default:*".into()),
            ("TG_MIRROR_AUTO_STT_PROVIDER".into(), "telegram".into()),
            (
                "TELEGRAM_TRANSCRIBE_OPENAI_API_KEY".into(),
                "fixture".into(),
            ),
        ]
        .into(),
        &dir.path().join(".env"),
    )?;
    let app = App::start(cfg, true).await?;
    let r = Recording::from_row(
        &json!({"chat_id":37,"msg_id":4,"topic_id":7,"media":{"kind":"voice","source_id":6}}),
    )
    .unwrap();
    assert!(allowed(&app, "default", r, true));
    assert!(!allowed(&app, "default", r, false));
    assert!(!allowed(
        &app,
        "default",
        Recording {
            topic: Some(8),
            ..r
        },
        true
    ));
    assert!(!allowed(
        &app,
        "default",
        Recording { note: None, ..r },
        true
    ));
    assert!(!allowed(&app, "other", r, true));
    Ok(())
}

#[test]
fn pending_deduplication_does_not_consume_queue_capacity_or_mix_accounts() {
    let a = Events::new();
    let b = Events::new();
    let (tx, mut rx) = mpsc::channel(2);
    let r = Recording::from_row(
        &json!({"chat_id":37,"msg_id":4,"media":{"kind":"voice","source_id":6}}),
    )
    .unwrap();
    {
        let mut stats = a.speech().stats.lock().unwrap();
        stats.enqueue("a", r, &tx);
        stats.enqueue("a", r, &tx);
        stats.enqueue("b", r, &tx);
        stats.enqueue("a", Recording { source: 7, ..r }, &tx);
    }
    assert_eq!(health(&a)["pending"], 2);
    assert_eq!(health(&a)["dropped"], 1);
    assert_eq!(health(&b)["pending"], 0);
    assert_eq!(rx.try_recv().unwrap(), r);
    assert_eq!(rx.try_recv().unwrap(), r);
}
