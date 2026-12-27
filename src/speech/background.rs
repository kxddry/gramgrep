use super::*;
use grammers_client::message::Message;
use tokio::{sync::mpsc, task::JoinSet, time::sleep};

const QUEUE: usize = 16;
#[derive(Default, serde::Serialize)]
struct Stats {
    pending: u64,
    completed: u64,
    cached: u64,
    deferred: u64,
    dropped: u64,
    failed: u64,
}
static STATS: LazyLock<Mutex<Stats>> = LazyLock::new(Default::default);
pub fn health() -> Value {
    json!(*STATS.lock().unwrap())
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
        chat.parse::<i64>() == Ok(r.chat)
            && fields
                .next()
                .is_none_or(|t| t.parse::<i32>().is_ok_and(|topic| Some(topic) == r.topic))
            && fields.next().is_none()
    })
}
fn allowed(app: &App, a: &Account, r: Recording, tg: bool) -> bool {
    app.enabled("media")
        && app.config.allows(r.chat, r.topic)
        && app
            .config
            .get("TG_MIRROR_AUTO_STT")
            .is_some_and(|rules| selected(rules, &a.label, r, tg))
}
pub(super) async fn verify(app: &App, a: &Account, r: Recording) -> Result<Message> {
    let peer = session::resolve(app, a, &json!(r.chat)).await?;
    let msg = session::verified(app, a, peer, r.id, r.topic).await?;
    let row = crate::record::message(&msg);
    ensure!(
        Recording::from_row(&row) == Some(r)
            && row["out"] == false
            && matches!(kind(&row), "voice" | "video_note"),
        "STALE_RECORDING"
    );
    Ok(msg)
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
    ensure!(allowed(app, a, r, tg), "ACCESS_DENIED");
    if r.cached(app, a)?.is_some() {
        return Ok(true);
    }
    app.charge(&a.label, "sync_media", Some(r.chat))?;
    let msg = verify(app, a, r).await?;
    // Keep an accepted provider response through a flood wait on the final live check.
    if let Some(data) = recognized.as_ref() {
        r.save(app, a, data)?;
        return Ok(false);
    }
    let data = if tg {
        let text = timeout(Duration::from_secs(120), request(app, a, r))
            .await?
            .map_err(|detail| match detail["retry_after_sec"].as_u64() {
                Some(seconds) => anyhow::Error::new(Deferred(seconds)),
                None => anyhow::anyhow!("TRANSCRIBE_FAILED"),
            })?;
        json!({"text":text,"origin":"telegram","model":"telegram"})
    } else {
        let media = msg.media().context("NO_AUDIO")?;
        let mut download = a.client.iter_download(&media);
        let mut bytes = Vec::new();
        while let Some(chunk) = download.next().await? {
            ensure!(
                bytes.len() + chunk.len() <= external::MAX_BYTES,
                "MEDIA_TOO_LARGE"
            );
            bytes.extend_from_slice(&chunk);
        }
        let row = crate::record::message(&msg);
        let mime = if kind(&row) == "video_note" {
            "video/mp4"
        } else {
            row["media"]["mime"].as_str().unwrap_or("audio/ogg")
        };
        app.audited(external::recognize(app, a, r, &bytes, mime, false, true))
            .await?
    };
    let data = recognized.insert(data);
    verify(app, a, r).await?;
    r.save(app, a, data)?;
    Ok(false)
}

async fn consume(app: App, a: Account, mut rx: mpsc::Receiver<Recording>, tg: bool) {
    while let Some(r) = rx.recv().await {
        let mut recognized = None;
        loop {
            let result = timeout(
                Duration::from_secs(180),
                process(&app, &a, r, tg, &mut recognized),
            )
            .await;
            if let Ok(Err(err)) = &result {
                app.limits.observe(&a.label, err);
                if let Some(seconds) = err
                    .downcast_ref::<Deferred>()
                    .map(|d| d.0)
                    .or_else(|| crate::failure(err)["error"]["retry_after_sec"].as_u64())
                {
                    STATS.lock().unwrap().deferred += 1;
                    sleep(Duration::from_secs(seconds.max(1))).await;
                    continue;
                }
            }
            let mut stats = STATS.lock().unwrap();
            stats.pending -= 1;
            match result {
                Ok(Ok(true)) => stats.cached += 1,
                Ok(Ok(false)) => stats.completed += 1,
                _ => stats.failed += 1,
            }
            break;
        }
    }
}

pub async fn worker(app: App) {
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
    let mut events = app.events.subscribe();
    let mut queues = HashMap::new();
    let mut tasks = JoinSet::new();
    for (label, a) in app.accounts.iter() {
        if !rules
            .split(',')
            .any(|s| s.trim().split(':').next() == Some(label))
        {
            continue;
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        queues.insert(label.as_str(), tx);
        tasks.spawn(consume(app.clone(), a.clone(), rx, tg));
    }
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                STATS.lock().unwrap().dropped += n;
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
        if !allowed(&app, &app.accounts[label], r, tg) {
            continue;
        }
        let mut stats = STATS.lock().unwrap();
        if tx.try_send(r).is_ok() {
            stats.pending += 1
        } else {
            stats.dropped += 1
        }
    }
}

#[test]
fn selectors_require_exact_scope() {
    let r = Recording {
        chat: -42,
        id: 1,
        source: 7,
        topic: Some(3),
    };
    assert!(selected("a:12, b:-42:3", "b", r, false));
    assert!(!selected("b:-42:4", "b", r, true));
    assert!(!selected("b:*", "b", r, false));
    assert!(selected("b:*", "b", r, true));
    assert!(!selected("a:*", "b", r, true));
}
