use super::*;
use crate::dialogs::tests::offline;
use grammers_client::tl::{Deserializable, Serializable};
use std::future::ready;

fn request() -> People {
    People {
        action: Some(Person::StoryViewers),
        account: Some("default".into()),
        story_id: Some(31),
        ..Default::default()
    }
}

fn view(user_id: i64) -> e::StoryView {
    t::StoryView {
        blocked: false,
        blocked_my_stories_from: false,
        user_id,
        date: 123,
        reaction: Some(t::ReactionCustomEmoji { document_id: 45 }.into()),
    }
    .into()
}

fn page(views: Vec<e::StoryView>, offset: Option<&str>) -> StoryViewsList {
    StoryViewsList {
        count: views.len() as i32,
        views_count: views.len() as i32,
        forwards_count: 0,
        reactions_count: 1,
        views,
        users: vec![],
        chats: vec![],
        next_offset: offset.map(String::from),
    }
}

#[tokio::test]
async fn validate_before_account_selection_including_local_and_merged_aliases() -> Result<()> {
    let (_dir, app, ac) = offline("20").await?;
    for (field, invalid) in [
        ("account", Value::Null),
        ("account", json!("all")),
        ("account", json!(" ")),
        ("query", json!("other")),
        ("story_scope", json!("archive")),
        ("story_id", Value::Null),
        ("story_id", json!(0)),
        ("story_id", json!(-7)),
        ("action", json!("stories")),
        ("action", json!("aliases")),
        ("action", json!("contacts")),
    ] {
        let mut args = json!(request());
        args[field] = invalid;
        let error = app
            .call("people", args)
            .await
            .err()
            .context("unexpected success")?;
        assert!(
            error.to_string().starts_with("INVALID_ARGUMENT:"),
            "{error}"
        );
    }
    let aliases = json!({"action":"aliases","story_id":1,"account":"all"});
    assert!(app.call("people", aliases).await.is_err());
    let mut args = request();
    args.query = Some(" me ".into());
    args.validate_story()?;
    let error = people(&app, &ac, &args)
        .await
        .err()
        .context("unexpected lookup")?;
    assert!(error.to_string().starts_with("ACCESS_DENIED:"));
    Ok(())
}

#[tokio::test]
async fn only_self_and_public_interaction_details_without_message_contents() -> Result<()> {
    let (_dir, app, ac) = offline("").await?;
    let mut message = record::tests::fixture(t::PeerChannel { channel_id: 42 }.into(), 9);
    message.date = 456;
    message.message = "private body".into();
    let forward = t::StoryViewPublicForward {
        blocked: false,
        blocked_my_stories_from: false,
        message: message.into(),
    };
    let repost = t::StoryViewPublicRepost {
        blocked: false,
        blocked_my_stories_from: false,
        peer_id: t::PeerUser { user_id: 22 }.into(),
        story: t::StoryItemDeleted { id: 64 }.into(),
    };
    let mut user =
        t::User::from_bytes(&[0u32.to_bytes(), 0u32.to_bytes(), 21i64.to_bytes()].concat())?;
    user.first_name = Some("Al\u{202e}ice".into());
    user.username = Some("alice".into());
    user.phone = Some("private number".into());
    let mut response = page(vec![view(21), repost.into(), forward.into()], None);
    response.views_count = 40;
    response.forwards_count = 2;
    response.users.push(user.into());
    let output = list(&app, &ac, &request(), |req| {
        assert_eq!(req.peer, e::InputPeer::PeerSelf);
        assert_eq!((req.id, req.limit), (31, 50));
        assert!(req.offset.is_empty() && req.q.is_none() && !req.just_contacts);
        ready(Ok(response.clone()))
    })
    .await?;
    assert_eq!(
        output.data,
        json!({
            "owner_id":10,"story_id":31,"count":3,"views_count":40,"forwards_count":2,"reactions_count":1,
            "viewers":[
                {"kind":"view","peer_id":21,"date_utc":iso(123),"reaction":"custom:45","name":"Alice","username":"alice"},
                {"kind":"public_repost","peer_id":22,"date_utc":null,"repost_story_id":64},
                {"kind":"public_forward","peer_id":-1000000000042i64,"date_utc":iso(456),"message_id":9}
            ]
        })
    );
    assert_eq!(output.meta["partial"], true);
    assert_eq!(output.meta["truncated"], false);
    Ok(())
}

#[tokio::test]
async fn unavailable_viewers_and_missing_forward_destinations_are_partial() -> Result<()> {
    let (_dir, app, ac) = offline("").await?;
    let mut expired = page(vec![], None);
    expired.views_count = 5;
    let missing = t::StoryViewPublicForward {
        blocked: false,
        blocked_my_stories_from: false,
        message: t::MessageEmpty {
            id: 8,
            peer_id: None,
        }
        .into(),
    };
    for response in [expired, page(vec![missing.into()], None)] {
        let out = list(&app, &ac, &request(), |_| ready(Ok(response.clone()))).await?;
        assert_eq!(out.data["viewers"], json!([]));
        assert_eq!(out.meta["partial"], true);
        assert_eq!(out.meta["truncated"], false);
        assert!(out.meta.get("next_cursor").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn cursor_binds_identity_and_story_and_resumes_telegram_offset() -> Result<()> {
    let (_dir, app, ac) = offline("").await?;
    let mut args = People {
        limit: Some(1),
        ..request()
    };
    let first = list(&app, &ac, &args, |req| {
        assert_eq!(req.limit, 1);
        ready(Ok(page(vec![view(21)], Some("private offset"))))
    })
    .await?;
    let token = first.meta["next_cursor"]
        .as_str()
        .context("missing cursor")?;
    assert_ne!(token, "private offset");
    for key in [
        CursorScope::StoryViewers("other".into(), 10, 31),
        CursorScope::StoryViewers("default".into(), 20, 31),
        CursorScope::StoryViewers("default".into(), 10, 32),
    ] {
        assert!(app.dialog_cursors.load(&key, Some(token)).is_err());
    }
    args.cursor = Some(token.into());
    args.limit = None;
    let resumed = list(&app, &ac, &args, |req| {
        assert_eq!(req.offset, "private offset");
        ready(Ok(page(vec![view(22)], Some(""))))
    })
    .await?;
    assert_eq!(resumed.data["viewers"][0]["peer_id"], 22);
    assert!(resumed.meta["next_cursor"].is_null());
    let stuck = list(&app, &ac, &args, |req| {
        ready(Ok(page(vec![], Some(&req.offset))))
    })
    .await;
    assert!(
        stuck
            .err()
            .unwrap()
            .to_string()
            .starts_with("INVALID_CURSOR:")
    );
    Ok(())
}

#[tokio::test]
async fn restricted_pages_hide_totals_and_continue_only_for_a_visible_hit() -> Result<()> {
    let (_dir, app, ac) = offline("10,21,22").await?;
    let mut args = People {
        limit: Some(1),
        ..request()
    };
    let first = list(&app, &ac, &args, |req| {
        ready(Ok(match req.offset.as_str() {
            "" => page(vec![view(23)], Some("a")),
            "a" => page(vec![view(21)], Some("b")),
            "b" => page(vec![view(23)], Some("c")),
            "c" => page(vec![view(22)], Some("d")),
            _ => panic!("read past next visible entry"),
        }))
    })
    .await?;
    assert_eq!(
        first.data,
        json!({"owner_id":10,"story_id":31,"viewers":[
            {"kind":"view","date_utc":iso(123),"peer_id":21,"reaction":"custom:45"}
        ]})
    );
    assert_eq!(first.meta["scanned"], 2);
    args.cursor = Some(
        first.meta["next_cursor"]
            .as_str()
            .context("missing cursor")?
            .into(),
    );
    let last = list(&app, &ac, &args, |req| {
        ready(Ok(match req.offset.as_str() {
            "c" => page(vec![view(22)], Some("d")),
            "d" => page(vec![view(23)], None),
            _ => panic!("wrong resume offset"),
        }))
    })
    .await?;
    assert_eq!(
        last.meta,
        json!({"returned":1,"scanned":1,"partial":true,"truncated":false})
    );
    assert_eq!(last.data["viewers"][0]["peer_id"], 22);
    Ok(())
}
