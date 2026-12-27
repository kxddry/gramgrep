use super::*;
use futures::FutureExt;

#[tokio::test]
async fn uploads_share_only_the_same_document_and_account() {
    let events = Events::new();
    let r = Recording::from_row(
        &json!({"chat_id":37,"id":4,"topic_id":7,"media":{"kind":"voice","source_id":6}}),
    )
    .unwrap();
    let first = external::reserve(&events, "a", r).await;
    let explicit = Recording {
        note: None,
        topic: None,
        ..r
    };
    assert!(
        external::reserve(&events, "a", explicit)
            .now_or_never()
            .is_none()
    );
    assert!(external::reserve(&events, "b", r).now_or_never().is_some());
    assert!(
        external::reserve(&events, "a", Recording { source: 7, ..r })
            .now_or_never()
            .is_some()
    );
    drop(first);
    assert!(
        external::reserve(&events, "a", explicit)
            .now_or_never()
            .is_some()
    );
}
#[test]
fn timed_cache_never_substitutes_telegram() {
    let data = json!({"text":"external","origin":"external","telegram_text":"alternate","segments":[{"start":0,"end":1,"text":"external"}]});
    assert_eq!(select(&data, true, false).unwrap()["text"], "alternate");
    assert_eq!(select(&data, false, false).unwrap()["text"], "external");
    assert_eq!(select(&data, true, true).unwrap()["text"], "external");
    assert!(select(&json!({"text":"ok","origin":"telegram"}), true, true).is_none());
}
#[test]
fn skips_ephemeral_and_missing_documents() {
    let mut row = json!({"id":4,"chat_id":37,"media":{"type":"voice","source_id":6}});
    assert!(Recording::from_row(&row).is_some());
    row["media"]["ttl_seconds"] = json!(30);
    assert!(Recording::from_row(&row).is_none());
    row["media"] = json!({"type":"voice"});
    assert!(Recording::from_row(&row).is_none());
}
#[tokio::test]
async fn budget_is_scoped_to_one_read() {
    for _ in 0..2 {
        read_scope(async {
            let timeout = Duration::from_secs(55);
            for _ in 0..READ_REQUESTS {
                assert!(
                    READ.with(|b| b.lock().unwrap().remaining(timeout))
                        .is_some()
                )
            }
            assert!(
                READ.with(|b| b.lock().unwrap().remaining(timeout))
                    .is_none()
            );
        })
        .await;
    }
    read_scope(async {
        assert!(
            READ.with(|b| b.lock().unwrap().remaining(RESPONSE_RESERVE))
                .is_none()
        );
    })
    .await;
}
#[tokio::test]
async fn stale_records_cannot_supply_or_store_recognition() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = crate::Config::from_values(Default::default(), &dir.path().join(".env"))?;
    let app = App::start(cfg, true).await?;
    let mut row = json!({"chat_id":37,"id":4,"topic_id":7,"out":false,"media":{"kind":"voice","source_id":6}});
    let r = Recording::from_row(&row).unwrap();
    let data = json!({"text":"never","origin":"telegram"});
    assert!(r.current(&app, "a", true, true).is_err());
    r.current(&app, "a", false, false)?;
    app.mirror.upsert_messages("a", &[row.clone()])?;
    r.current(&app, "a", true, true)?;
    row["out"] = json!(true);
    app.mirror.live_edit("a", 37, 4, Some(&row))?;
    assert!(r.current(&app, "a", true, true).is_err());
    assert!(r.save_auto(&app, "a", &data, true).is_err());
    r.current(&app, "a", true, false)?;
    row["out"] = json!(false);
    row["topic_id"] = json!(8);
    app.mirror.live_edit("a", 37, 4, Some(&row))?;
    assert!(r.current(&app, "a", false, false).is_err());
    assert!(r.save_auto(&app, "a", &data, false).is_err());
    row["topic_id"] = json!(7);
    row["media"]["source_id"] = json!(99);
    app.mirror.live_edit("a", 37, 4, Some(&row))?;
    assert!(r.current(&app, "a", true, false).is_err());
    assert!(r.save_auto(&app, "a", &data, false).is_err());
    app.mirror.delete("a", 37, &[4])?;
    assert!(r.current(&app, "a", false, false).is_err());
    assert!(r.save_auto(&app, "a", &data, false).is_err());
    assert!(app.mirror.transcript("a", 37, 4, 6)?.is_none());
    Ok(())
}

#[test]
fn telegram_document_identity_and_direction() {
    use tl::types as t;
    let mut msg = crate::record::tests::fixture(t::PeerUser { user_id: 37 }.into(), 4);
    let mut doc = t::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: true,
        alt_documents: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
        document: Some(
            t::Document {
                id: 6,
                access_hash: 456,
                file_reference: vec![],
                date: 123,
                mime_type: "audio/ogg".into(),
                size: 100,
                thumbs: None,
                video_thumbs: None,
                dc_id: 1,
                attributes: vec![],
            }
            .into(),
        ),
    };
    msg.media = Some(doc.clone().into());
    let row = crate::record::raw(&msg.clone().into());
    let r = Recording::from_row(&row).unwrap();
    assert_eq!(r.note, Some(Note::Voice));
    assert!(r.matches(&row, true));
    msg.out = true;
    let outgoing = crate::record::raw(&msg.clone().into());
    assert!(!r.matches(&outgoing, true));
    assert!(r.matches(&outgoing, false));
    msg.out = false;
    doc.voice = false;
    doc.round = true;
    msg.media = Some(doc.clone().into());
    let round = crate::record::raw(&msg.clone().into());
    assert_eq!(Recording::from_row(&round).unwrap().note, Some(Note::Round));
    assert!(!r.matches(&round, true));
    doc.ttl_seconds = Some(1);
    msg.media = Some(doc.into());
    assert!(Recording::from_row(&crate::record::raw(&msg.into())).is_none());
    assert!(
        Recording::from_row(&json!({"chat_id":37,"msg_id":4,"media_type":"voice","source_id":6}))
            .is_none()
    );
}
