use super::*;
use futures::{
    FutureExt,
    future::{BoxFuture, Shared, WeakShared},
};
use tokio::sync::mpsc;

const PREMIUM_REQUIRED: &str =
    "PREMIUM_REQUIRED: Telegram Premium is required for voice recognition";

type Request = BoxFuture<'static, Result<Option<String>, Value>>;
pub(super) type Flights = HashMap<(String, Recording), Flight>;
pub(super) struct Flight {
    result: WeakShared<Request>,
    updates: mpsc::Sender<(i64, String)>,
}

// The RPC identifies a message, never its document. Keep updates private to
// this session and message, including finals received before the RPC returns.
pub fn update(events: &Events, label: &str, update: &tl::enums::Update) {
    if let tl::enums::Update::TranscribedAudio(u) = update
        && !u.pending
        && let Some(chat) = PeerId::from(&u.peer).bot_api_dialog_id()
    {
        let flights = events.speech().flights.lock().unwrap();
        for ((account, r), flight) in flights.iter() {
            if account == label && r.chat == chat && r.id == u.msg_id {
                let _ = flight
                    .updates
                    .try_send((u.transcription_id, clean(&u.text)));
            }
        }
    }
}

async fn telegram(
    app: &App,
    a: &Account,
    r: Recording,
    background: bool,
    mut updates: mpsc::Receiver<(i64, String)>,
) -> Result<Option<String>> {
    if !background {
        app.charge(&a.label, "media", Some(r.chat))?;
    }
    ensure!(
        matches!(a.client.get_me().await?.raw,tl::enums::User::User(u) if u.premium),
        PREMIUM_REQUIRED
    );
    let (peer, _) = r.verify(app, a, background).await?;
    if r.cached(app, a)?.is_some() {
        return Ok(None);
    }
    let tl::enums::messages::TranscribedAudio::Audio(result) = a
        .client
        .invoke(&tl::functions::messages::TranscribeAudio {
            peer: peer.into(),
            msg_id: r.id,
        })
        .await?;
    let text = if !result.pending {
        clean(&result.text)
    } else {
        loop {
            let (tid, text) = updates.recv().await.context("TRANSCRIBE_FAILED")?;
            if tid == result.transcription_id {
                break text;
            }
        }
    };
    ensure!(!text.is_empty(), "EMPTY_TRANSCRIPT");
    Ok(Some(text))
}

pub(super) fn request(app: &App, a: &Account, r: Recording, background: bool) -> Shared<Request> {
    let key = (a.label.clone(), r);
    let mut flights = app.events.speech().flights.lock().unwrap();
    if let Some(active) = flights.get(&key).and_then(|f| f.result.upgrade()) {
        return active;
    }
    flights.retain(|_, f| f.result.upgrade().is_some());
    let (app, a) = (app.clone(), a.clone());
    let (updates, rx) = mpsc::channel(16);
    let future = async move {
        telegram(&app, &a, r, background, rx).await.map_err(|e| {
            app.rpc_error(&a, &e);
            crate::failure(&e)["error"].take()
        })
    }
    .boxed()
    .shared();
    flights.insert(
        key,
        Flight {
            result: future.downgrade().unwrap(),
            updates,
        },
    );
    future
}

#[test]
fn premium_checks_and_rpc_errors_use_codes_for_optional_recognition() {
    let local = crate::failure(&anyhow::anyhow!(PREMIUM_REQUIRED));
    assert_eq!(local["error"]["code"], "PREMIUM_REQUIRED");
    assert!(read_error(&local["error"]).is_none());
    let rpc = tl::types::RpcError {
        error_code: 403,
        error_message: "PREMIUM_ACCOUNT_REQUIRED".into(),
    };
    let remote = crate::failure(&grammers_client::InvocationError::Rpc(rpc.into()).into());
    assert!(read_error(&remote["error"]).is_none());
    assert_eq!(
        read_error(&json!({"code":"REQUEST_FAILED","message":"PREMIUM_REQUIRED"})),
        Some("TRANSCRIBE_FAILED")
    );
    assert_eq!(
        read_error(&json!({"code":"FLOOD_WAIT","retry_after_sec":5})),
        Some("FLOOD_WAIT")
    );
}

#[tokio::test]
async fn non_premium_read_suggests_media_without_uploading() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = crate::Config::from_profile_str(
        "TELEGRAM_TRANSCRIBE_ON_READ=true\nTELEGRAM_TRANSCRIBE_OPENAI_API_KEY=fixture\nTELEGRAM_TRANSCRIBE_OPENAI_URL=http://127.0.0.1:1",
        &dir.path().join("test.env"),
    )?;
    let app = App::start(cfg, true).await?;
    let a = Account::offline("default", 7);
    let mut row = json!({"chat_id":37,"id":4,"text":"","media":{"kind":"voice","source_id":6}});
    let r = Recording::from_row(&row).unwrap();
    app.mirror
        .upsert_messages(&a.label, std::slice::from_ref(&row))?;
    // Supply the same result as the Premium check without opening a session.
    let error = crate::failure(&anyhow::anyhow!(PREMIUM_REQUIRED))["error"].take();
    let request: Shared<Request> = futures::future::ready(Err(error)).boxed().shared();
    let (updates, _rx) = mpsc::channel(1);
    app.events.speech().flights.lock().unwrap().insert(
        (a.label.clone(), r),
        Flight {
            result: request.downgrade().unwrap(),
            updates,
        },
    );
    read_scope(enrich(&app, &a, &mut row, &Messages::default())).await;
    assert_eq!(row["transcribe"]["args"]["action"], "transcribe");
    assert_eq!(row["transcribe"]["uploads_audio"], true);
    assert!(row.get("transcript_error").is_none());
    assert!(r.cached(&app, &a)?.is_none());
    assert!(!app.config.data_dir.join("audit.jsonl").exists());
    Ok(())
}

#[test]
fn pending_and_unrelated_updates_are_ignored_even_during_an_early_final() {
    let events = Events::new();
    let r = Recording::from_row(
        &json!({"chat_id":-12,"msg_id":9,"media":{"kind":"voice","source_id":1}}),
    )
    .unwrap();
    let request: Shared<Request> = futures::future::pending().boxed().shared();
    let (updates, mut rx) = mpsc::channel(1);
    events.speech().flights.lock().unwrap().insert(
        ("work".into(), r),
        Flight {
            result: request.downgrade().unwrap(),
            updates,
        },
    );
    let mut notice = tl::types::UpdateTranscribedAudio {
        pending: true,
        peer: tl::types::PeerChat { chat_id: 12 }.into(),
        msg_id: 9,
        transcription_id: 32,
        text: " hello ".into(),
    };
    update(&events, "work", &notice.clone().into());
    notice.pending = false;
    update(&Events::new(), "work", &notice.clone().into());
    for _ in 0..200 {
        update(&events, "other", &notice.clone().into());
    }
    notice.msg_id = 10;
    update(&events, "work", &notice.clone().into());
    assert!(rx.try_recv().is_err());
    notice.msg_id = 9;
    update(&events, "work", &notice.into());
    assert_eq!(rx.try_recv().unwrap(), (32, "hello".into()));
}
