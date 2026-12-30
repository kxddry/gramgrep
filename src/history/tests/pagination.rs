use super::*;
use std::{cell::RefCell, collections::VecDeque};

const CHANNEL: i64 = 81;
const CHAT: i64 = -1_000_000_000_000 - CHANNEL;
const START: i32 = 1_798_588_800; // 2026-12-30 00:00:00 UTC
type Page = t::messages::ChannelMessages;

// Keep the real dispatch, scan, mirror and enrichment. Only replace the RPC.
tokio::task_local! {
    static PAGES: RefCell<VecDeque<(i32, Page)>>;
}

pub(in crate::history) fn next_page(bound: i32, limit: i32) -> Option<e::messages::Messages> {
    PAGES
        .try_with(|pages| {
            let (expected, page) = pages.borrow_mut().pop_front().expect("unexpected page");
            assert_eq!(bound, expected);
            assert!(page.messages.len() <= limit as usize);
            page.into()
        })
        .ok()
}

async fn history(
    app: &App,
    args: Value,
    pages: impl Into<VecDeque<(i32, Page)>>,
) -> Result<Output> {
    PAGES
        .scope(RefCell::new(pages.into()), app.call("messages", args))
        .await
}

async fn forum() -> Result<(tempfile::TempDir, App)> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str(
        "TELEGRAM_SESSION_NAME=home\nTELEGRAM_SESSION_NAME_WORK=work\nTELEGRAM_TRANSCRIBE_OPENAI_API_KEY=fixture",
        &dir.path().join("test.env"),
    )?;
    let app = App::start(cfg, true).await?;
    let account = Account::offline("work", 2);
    account
        .session
        .cache_peer(PeerInfo::Channel {
            id: CHANNEL,
            auth: Some(PeerAuth::from_hash(123)),
            kind: None,
        })
        .await
        .map_err(anyhow::Error::from_boxed)?;
    app.install_offline(account);
    Ok((dir, app))
}

fn page(messages: Vec<e::Message>, count: i32, inexact: bool) -> Page {
    let raw = [
        0u32.to_bytes(),
        0u32.to_bytes(),
        CHANNEL.to_bytes(),
        String::new().to_bytes(),
        e::ChatPhoto::Empty.to_bytes(),
        START.to_bytes(),
    ]
    .concat();
    let mut forum = t::Channel::from_bytes(&raw).unwrap();
    forum.megagroup = true;
    forum.forum = true;
    t::messages::ChannelMessages {
        inexact,
        pts: 1,
        count,
        offset_id_offset: None,
        messages,
        topics: vec![],
        chats: vec![forum.into()],
        users: vec![],
    }
}

fn message(id: i32, topic: i32) -> e::Message {
    let mut m = fixture(
        t::PeerChannel {
            channel_id: CHANNEL,
        }
        .into(),
        id,
    );
    m.date = START;
    if topic != 1 {
        let mut h = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
        h.forum_topic = true;
        h.reply_to_msg_id = Some(topic);
        m.reply_to = Some(h.into());
    }
    m.into()
}

fn ids(data: &Value) -> Vec<i64> {
    data["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn inexact_count_does_not_end_a_topic_scan() -> Result<()> {
    let (_dir, app) = forum().await?;
    let out = history(
        &app,
        json!({"chat":CHAT,"account":"work","topic_id":7,"from_date":"2026-12-30"}),
        [
            (0, page(vec![message(42, 7), message(41, 7)], 2, true)),
            (41, page(vec![message(40, 7)], 3, false)),
        ],
    )
    .await?;
    assert_eq!(ids(&out.data), [42, 41, 40]);
    assert_eq!(out.meta["truncated"], false);
    Ok(())
}

#[tokio::test]
async fn repeated_ids_do_not_consume_a_result_or_exhaust_the_count() -> Result<()> {
    let (_dir, app) = forum().await?;
    let args = json!({"chat":CHAT,"account":"work","topic_id":7,"after_id":40,"limit":4});
    let out = history(
        &app,
        args,
        [
            (
                40,
                page(
                    vec![message(42, 7), message(41, 7), message(41, 7)],
                    4,
                    false,
                ),
            ),
            (42, page(vec![message(43, 7), message(42, 7)], 4, false)),
            (43, page(vec![message(44, 7)], 4, false)),
        ],
    )
    .await?;
    assert_eq!(ids(&out.data), [41, 42, 43, 44]);
    assert_eq!(out.meta["returned"], 4);
    assert_eq!(out.meta["scanned"], 6);
    assert_eq!(out.meta["truncated"], false);
    Ok(())
}
