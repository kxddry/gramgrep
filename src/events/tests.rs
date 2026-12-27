use super::*;

async fn fixture() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = crate::Config::from_values(
        [
            ("TELEGRAM_SESSION_NAME_A".into(), "fixture_a".into()),
            ("TELEGRAM_SESSION_NAME_B".into(), "fixture_b".into()),
        ]
        .into(),
        &dir.path().join("test.env"),
    )
    .unwrap();
    (dir, App::start(cfg, true).await.unwrap())
}

fn sample(id: usize) -> Value {
    json!({"account":"a","kind":"new","chat_id":1,"msg_id":id,"text":"private","media":{"kind":"voice","source_id":33}})
}

async fn read(app: &App, args: Value) -> Value {
    let args = serde_json::from_value(args).unwrap();
    let mut filter = Filter::new(app, &args).await.unwrap();
    filter.timeout = Duration::ZERO;
    app.events.poll(filter, |_, _| true).await
}

#[tokio::test]
async fn filters_and_scope_precede_limit_and_redaction_is_local() {
    let (_dir, app) = fixture().await;
    let bus = &app.events;
    let mut live = bus.subscribe();
    for extra in [
        json!({"account":"b"}),
        json!({"chat_id":2}),
        json!({"kind":"edit"}),
        json!({"topic_id":3}),
        json!({"topic_id":4}),
        json!({"topic_id":4}),
    ] {
        let mut row = sample(1);
        row.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        bus.publish(row);
    }
    let args = Wait {
        account: Some("a".into()),
        chat: Some(Peer::Name("1".into())),
        after_seq: Some(0),
        limit: Some(1),
        include_text: Some(false),
        ..Default::default()
    };
    let result = bus
        .poll(Filter::new(&app, &args).await.unwrap(), |_, topic| {
            topic == Some(4)
        })
        .await;
    assert_eq!(result["last_seq"], 5);
    assert_eq!(result["events"][0]["seq"], 5);
    assert!(result["events"][0].get("text").is_none());
    assert_eq!(result["events"][0]["media"]["source_id"], 33);
    assert_eq!(result["settled"], true);
    let next = read(&app, json!({"after_seq":5})).await;
    assert_eq!(next["events"][0]["text"], "private");
    assert_eq!(next["events"][0]["seq"], 6);
    for seq in 1..=6 {
        assert_eq!(live.recv().await.unwrap()["seq"], seq);
    }
}

#[tokio::test]
async fn boot_reset_and_exact_eviction_boundary() {
    let (_dir, app) = fixture().await;
    let bus = &app.events;
    for i in 0..CAPACITY + 2 {
        bus.publish(sample(i));
    }
    let reset = read(
        &app,
        json!({"boot_id":"previous","after_seq":9999,"limit":1}),
    )
    .await;
    assert_eq!(reset["boot_id"], bus.boot_id());
    assert_eq!(reset["reset"], true);
    assert_eq!(reset["gap"], true);
    assert_eq!(reset["last_seq"], 3);
    let edge = read(&app, json!({"boot_id":bus.boot_id(),"after_seq":2})).await;
    assert_eq!(edge["gap"], false);
    assert_eq!(edge["reset"], false);
    let tail = read(&app, json!({"boot_id":"previous"})).await;
    assert_eq!(tail["reset"], true);
    assert_eq!(tail["events"], json!([]));
    assert_eq!(tail["last_seq"], CAPACITY + 2);
    assert_eq!(tail["gap"], false);
    assert_eq!(tail["settled"], false);
}

#[tokio::test]
async fn future_only_waiters_get_the_same_burst() {
    let (_dir, app) = fixture().await;
    let bus = &app.events;
    bus.publish(sample(0));
    let args = Wait {
        settle_sec: Some(0.01),
        timeout: Some(1.0),
        limit: Some(3),
        ..Default::default()
    };
    let wait = || async {
        bus.poll(Filter::new(&app, &args).await.unwrap(), |_, _| true)
            .await
    };
    let (a, b, _) = tokio::join!(biased; wait(),wait(),async{
        bus.publish(sample(1));
        tokio::task::yield_now().await;
        bus.publish(sample(2));
        bus.publish(json!({"chat_id":1,"kind":"reaction"}));
    });
    assert_eq!(a, b);
    assert_eq!(a["settled"], true);
    assert_eq!(a["events"].as_array().unwrap().len(), 2);
    assert_eq!(a["events"][0]["msg_id"], 1);
    assert_eq!(a["last_seq"], 4);
}

#[tokio::test]
async fn full_page_does_not_claim_settled() {
    let (_dir, app) = fixture().await;
    let bus = &app.events;
    bus.publish(json!({"chat_id":1,"kind":"delete"}));
    bus.publish(sample(2));
    let first = read(
        &app,
        json!({"kinds":["delete","delete"],"limit":1,"settle_sec":1,"after_seq":0}),
    )
    .await;
    assert_eq!(first["last_seq"], 1);
    assert_eq!(first["settled"], false);
    for bad in [
        json!([]),
        json!(["bad"]),
        json!([2]),
        json!("delete"),
        json!([" DELETE ", "delete"]),
    ] {
        assert!(
            app.call("wait", json!({"kinds":bad, "after_seq":0,"timeout":0.1}))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn future_cursor_and_slow_resolution_keep_new_events() {
    let (_dir, app) = fixture().await;
    let bus = &app.events;
    for (i, after) in [-1, 1000].into_iter().enumerate() {
        let args = Wait {
            after_seq: Some(after),
            ..Default::default()
        };
        let mut filter = Filter::new(&app, &args).await.unwrap();
        filter.timeout = Duration::ZERO;
        bus.publish(sample(i));
        let result = bus.poll(filter, |_, _| true).await;
        assert_eq!(result["events"][0]["msg_id"], i);
        assert_eq!(result["last_seq"], i + 1);
    }
}

#[tokio::test]
async fn live_and_replay_exclude_private_message_fields() {
    let (_dir, app) = fixture().await;
    let bus = &app.events;
    let mut live = bus.subscribe();
    let mut event = sample(1);
    event["transcript"] = json!("sensitive");
    event["media"]["phone"] = json!("sensitive");
    event["media"]["file_reference"] = json!("sensitive");
    event["reactions"] = json!([{"emoji":"ok","count":1,"private":"sensitive"}]);
    event["recent_reactions"] = json!([{"peer_id":2,"date":"now","private":"sensitive"}]);
    bus.publish(event);
    let row = live.try_recv().unwrap();
    assert!(!row.to_string().contains("sensitive"));
    assert_eq!(row["media"], sample(1)["media"]);
    assert_eq!(row["reactions"][0]["emoji"], "ok");
    assert_eq!(row["recent_reactions"][0]["peer_id"], 2);
    assert_eq!(read(&app, json!({"after_seq":0})).await["events"][0], row);
}

#[tokio::test]
async fn wait_rechecks_policy_before_returning_cached_events() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = crate::Config::from_values(
        [(
            "TELEGRAM_ALLOWED_CHAT_IDS".into(),
            "-1000000000888:7".into(),
        )]
        .into(),
        &dir.path().join("test.env"),
    )?;
    let app = App::start(cfg, true).await?;
    let chat = -1000000000888_i64;
    for topic in [None, Some(6), Some(7)] {
        app.events.publish(json!({"account":"default","kind":"new","chat_id":chat,"topic_id":topic,"text":"secret"}));
    }
    let output = app
        .call(
            "wait",
            json!({"account":"default","chat":chat,"after_seq":0,"limit":1,"include_text":false}),
        )
        .await?;
    assert_eq!(output.meta["returned"], 1);
    assert_eq!(output.data["last_seq"], 3);
    assert_eq!(output.data["events"][0]["topic_id"], 7);
    assert!(output.data["events"][0].get("text").is_none());
    assert!(app.call("wait", json!({"chat":123})).await.is_err());
    assert!(
        app.call("wait", json!({"account":"unconfigured"}))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn numeric_chat_keeps_account_scope_and_invalid_selectors_fail() -> Result<()> {
    let (_dir, app) = fixture().await;
    for (account, topic) in [("a", json!(1)), ("a", json!("1")), ("b", json!(2))] {
        app.events
            .publish(json!({"account":account, "chat_id":-42, "kind":"edit", "topic_id":topic}));
    }
    let args = Wait {
        account: Some("all".into()),
        chat: Some(Peer::Name(" -42 ".into())),
        kinds: Some(vec![Event::Edit]),
        after_seq: Some(0),
        timeout: Some(0.1),
        ..Default::default()
    };
    let all = wait(&app, &args).await?;
    assert_eq!(all.meta["returned"], 2);
    assert!(all.meta.get("account").is_none());
    assert_eq!(all.data["events"][0]["account"], "a");
    assert_eq!(all.data["events"][1]["account"], "b");
    let scoped = wait(
        &app,
        &Wait {
            account: Some("b".into()),
            chat: Some(Peer::Id(-42)),
            ..args
        },
    )
    .await?;
    assert_eq!(scoped.meta["returned"], 1);
    assert_eq!(scoped.meta["account"], "b");
    assert_eq!(scoped.data["events"][0]["topic_id"], 2);
    for bad in [
        json!({"chat":0}),
        json!({"chat":i64::MAX}),
        json!({"chat":"9223372036854775808"}),
        json!({"chat":" "}),
        json!({"chat":false}),
        json!({"account":""}),
        json!({"after_seq":-2}),
    ] {
        let mut input = json!({"timeout":0.1,"after_seq":0});
        input
            .as_object_mut()
            .unwrap()
            .extend(bad.as_object().unwrap().clone());
        assert!(app.call("wait", input).await.is_err(), "{bad}");
    }
    for name in ["+42", "@someone"] {
        let err = app
            .call("wait", json!({"chat":name,"timeout":0.1}))
            .await
            .err()
            .unwrap();
        assert!(err.to_string().starts_with("ACCOUNT_OFFLINE"));
    }
    Ok(())
}

#[tokio::test]
async fn named_chat_resolution_pins_the_account_even_for_all() -> Result<()> {
    let (_dir, app) = fixture().await;
    app.install_offline(Account::offline("a", 42));
    app.install_offline(Account::offline("b", 23));
    for (account, chat) in [("b", 42), ("a", 42), ("b", 23)] {
        app.events
            .publish(json!({"account":account,"chat_id":chat,"kind":"new"}));
    }
    for (account, expected, chat) in [("all", "a", 42), ("b", "b", 23)] {
        let output = app
            .call(
                "wait",
                json!({
                    "account":account,"chat":"me","after_seq":0,"timeout":0.1
                }),
            )
            .await?;
        assert_eq!(output.meta["account"], expected);
        assert_eq!(output.meta["returned"], 1);
        assert_eq!(output.data["events"][0]["account"], expected);
        assert_eq!(output.data["events"][0]["chat_id"], chat);
    }
    Ok(())
}

#[tokio::test]
async fn selector_rpc_errors_preserve_flood_wait_and_retire_only_the_revoked_session() -> Result<()>
{
    use grammers_client::{InvocationError, tl::types::RpcError};

    let (_dir, app) = fixture().await;
    let a = Account::offline("a", 42);
    let b = Account::offline("b", 23);
    app.install_offline(a.clone());
    app.install_offline(b.clone());
    let failed = |code, name: &str| {
        Err(InvocationError::Rpc(
            RpcError {
                error_code: code,
                error_message: name.into(),
            }
            .into(),
        )
        .into())
    };
    let flooded = resolved_id(&app, &a, failed(420, "FLOOD_WAIT_60")).unwrap_err();
    assert_eq!(crate::failure(&flooded)["error"]["retry_after_sec"], 60);
    assert!(app.limits.cooling_down("a"));
    assert!(!app.limits.cooling_down("b"));
    let next = app
        .call(
            "wait",
            json!({"account":"all","chat":"@somebody","timeout":0.1}),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(crate::failure(&next)["error"]["code"], "FLOOD_WAIT");

    let revoked = resolved_id(&app, &b, failed(401, "SESSION_REVOKED")).unwrap_err();
    assert_eq!(crate::failure(&revoked)["error"]["code"], "SESSION_REVOKED");
    assert!(app.account("a").is_ok());
    assert!(app.account("b").is_err());
    Ok(())
}
