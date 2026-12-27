use super::*;

async fn fixture() -> Result<(tempfile::TempDir, App)> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_values(
        [
            ("TELEGRAM_EXPOSED_TOOLS".into(), "watch".into()),
            ("TELEGRAM_SESSION_NAME".into(), "personal".into()),
            ("TELEGRAM_SESSION_NAME_WORK".into(), "work".into()),
            ("TELEGRAM_ALLOWED_CHAT_IDS".into(), "42,-18:7".into()),
        ]
        .into(),
        &dir.path().join(".env"),
    )?;
    Ok((dir, App::start(cfg, true).await?))
}

#[test]
fn selectors() {
    let rule = json!({"account":"*","chat_id":3,"topic_id":5,"sender_id":8,"direction":"incoming","kinds":["edit"],"contains":"/hello [0-9]+/"});
    let mut event = json!({"account":"a","kind":"edit","chat_id":3,"topic_id":5,"sender_id":8,"out":false,"text":"Hello 42"});
    let compiled = Matcher::compile(&rule).unwrap();
    assert!(compiled.matches(&rule, &event));
    for key in [
        "topic_id",
        "sender_id",
        "kind",
        "text",
        "chat_id",
        "out",
        "account",
    ] {
        let mut other = event.clone();
        other[key] = Value::Null;
        assert!(!compiled.matches(&rule, &other));
    }
    event["out"] = json!(true);
    assert!(!compiled.matches(&rule, &event));
    let rule = json!({"account":"*","direction":"all","kinds":["edit"],"contains":"/^$/"});
    let empty = Matcher::compile(&rule).unwrap();
    event["text"] = Value::Null;
    assert!(!empty.matches(&rule, &event));
    event["text"] = json!("");
    assert!(empty.matches(&rule, &event));
    assert!(pattern(r"/^(\p{L})+$/").unwrap().is_match("привет"));
    assert!(pattern("/(a+)+/").unwrap().is_match("aaa"));
    assert!(pattern("/a{1000000000}/").is_err());
    assert!(pattern("//").is_err());
}

#[tokio::test]
async fn lifecycle() -> Result<()> {
    let (_dir, app) = fixture().await?;
    for bad in [Peer::Name(" ".into()), Peer::Id(0), Peer::Id(i64::MAX)] {
        assert!(peer(&app, "*", Some(&bad)).await.is_err());
    }
    let err = peer(&app, "*", Some(&Peer::Name("+123".into())))
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("ACCOUNT_OFFLINE"));
    assert_eq!(
        peer(&app, "*", Some(&Peer::Name("-123".into()))).await?,
        Some(-123)
    );
    let input = Watch {
        action: Some(WatchAction::Create),
        chat: Some(Peer::Id(42)),
        webhook_url: Some("http://127.0.0.1:8080/private".into()),
        secret: Some("sensitive".into()),
        ..Default::default()
    };
    assert!(
        run(
            &app,
            &Watch {
                account: Some(" ".into()),
                ..input.clone()
            }
        )
        .await
        .is_err()
    );
    let view = run(&app, &input).await?.data;
    let id = text(&view["watch"], "id");
    assert!(!id.is_empty());
    assert_eq!(view["watch"]["account"], "*");
    assert_eq!(view["watch"]["kinds"], json!(["new"]));
    assert_eq!(view["watch"]["direction"], "incoming");
    assert_eq!(view["watch"]["one_shot"], true);
    assert!(view["watch"]["expires_at"].is_null());
    assert!(!view.to_string().contains("private"));
    assert!(!view.to_string().contains("sensitive"));
    assert!(watched(&app, "default")?.contains(&42));
    let list = run(
        &app,
        &Watch {
            account: Some("default".into()),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(list.data["watches"][0], view["watch"]);
    let db = store::open(&app.config.data_dir)?;
    store::fired(&db, id, Some("HTTP 500"))?;
    assert_eq!(store::list(&db, false, None)?.len(), 1);
    store::fired(&db, id, None)?;
    assert!(store::list(&db, false, None)?.is_empty());
    assert_eq!(store::list(&db, true, None)?[0].view["fired_count"], 1);
    let list = run(
        &app,
        &Watch {
            include_disabled: Some(true),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(list.data["watches"][0]["enabled"], false);
    run(
        &app,
        &Watch {
            action: Some(WatchAction::Delete),
            watch_id: Some(id.into()),
            ..Default::default()
        },
    )
    .await?;
    assert!(store::list(&db, true, None)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn invalid_input_cannot_list_or_broaden_a_watch() -> Result<()> {
    let (_dir, app) = fixture().await?;
    for (field, invalid) in [
        ("action", json!("unsupported")),
        ("action", json!({"create":null})),
        ("watch_id", json!("existing")),
        ("include_disabled", json!(false)),
        ("account", json!("unknown")),
        ("account", json!(false)),
        ("chat", json!(0)),
        ("chat", json!(" ")),
        ("chat", json!(-18)),
        ("topic_id", json!(0)),
        ("sender", json!("")),
        ("sender", json!(i64::MAX)),
        ("kinds", json!([])),
        ("kinds", json!(["new", "unknown"])),
        ("direction", json!("both")),
        ("contains", json!("//")),
        ("ttl_sec", json!(0)),
        ("ttl_sec", json!(-1)),
        ("one_shot", json!("false")),
    ] {
        let mut args = json!({"action":"create","chat":42,"webhook_url":"http://127.0.0.1:8080/"});
        args[field] = invalid;
        assert!(app.call("watch", args).await.is_err(), "{field}");
    }
    for action in ["test", "delete"] {
        assert!(
            app.call("watch", json!({"action":action,"watch_id":" "}))
                .await
                .is_err()
        );
    }
    for args in [
        json!({"watch_id":"existing"}),
        json!({"chat":42}),
        json!({"action":"list","topic_id":7}),
        json!({"webhook_url":"http://127.0.0.1:8080/"}),
    ] {
        assert!(app.call("watch", args).await.is_err());
    }
    assert!(app.call("watch", json!({"action":"create"})).await.is_err());
    assert!(store::list(&store::open(&app.config.data_dir)?, true, None)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn wildcard_and_account_rules_keep_selectors_and_expiry() -> Result<()> {
    let (_dir, app) = fixture().await?;
    let input = Watch {
        action: Some(WatchAction::Create),
        webhook_url: Some("http://127.0.0.1:8080/".into()),
        account: Some(" WORK ".into()),
        chat: Some(Peer::Name(" -18 ".into())),
        topic_id: Some(7),
        sender: Some(Peer::Name("23".into())),
        kinds: Some(vec![Event::Edit, Event::Reaction]),
        direction: Some(Direction::Outgoing),
        settle_sec: Some(0.0),
        one_shot: Some(false),
        ttl_sec: Some(600),
        ..Default::default()
    };
    let created = run(&app, &input).await?.data;
    let rule = &created["watch"];
    let id = text(rule, "id");
    assert_eq!(
        created["coalesce_key_template"],
        format!("tg:{id}:work:-18")
    );
    let expires: chrono::DateTime<Utc> = text(rule, "expires_at").parse()?;
    let started: chrono::DateTime<Utc> = text(rule, "created_at").parse()?;
    assert_eq!(expires - started, chrono::TimeDelta::seconds(600));
    let db = store::open(&app.config.data_dir)?;
    let remove = json!({"action":"delete","account":"work","watch_id":id,"chat":42});
    assert!(app.call("watch", remove).await.is_err());
    store::fired(&db, id, None)?;
    let row = &store::list(&db, false, Some(id))?[0].view;
    assert_eq!(row["fired_count"], 1);
    assert_eq!(row["settle_sec"], 0.0);
    let event = json!({"account":"work","chat_id":-18,"topic_id":7,"sender_id":23,"kind":"reaction","out":true});
    let matcher = Matcher::compile(row)?;
    assert!(matcher.matches(row, &event));
    for (key, wrong) in [
        ("account", json!("default")),
        ("chat_id", json!(42)),
        ("topic_id", json!(8)),
        ("sender_id", json!(24)),
        ("kind", json!("new")),
        ("out", json!(false)),
    ] {
        let mut other = event.clone();
        other[key] = wrong;
        assert!(!matcher.matches(row, &other), "{key}");
    }
    assert!(watched(&app, "default")?.is_empty());
    assert!(watched(&app, "work")?.contains(&-18));
    for account in ["*", "all"] {
        let wildcard = run(
            &app,
            &Watch {
                account: Some(account.into()),
                ..input.clone()
            },
        )
        .await?
        .data;
        assert_eq!(wildcard["watch"]["account"], "*");
        assert!(watched(&app, "default")?.contains(&-18));
        let wid = text(&wildcard["watch"], "id");
        let remove = json!({"action":"delete","account":"work","watch_id":wid});
        assert!(app.call("watch", remove).await.is_err());
        app.call(
            "watch",
            json!({"action":"delete","account":account,"watch_id":wid}),
        )
        .await?;
    }
    assert!(!watched(&app, "default")?.contains(&-18));
    Ok(())
}

#[tokio::test]
async fn wildcard_lookup_uses_the_default_account_without_narrowing_the_rule() -> Result<()> {
    let (_dir, app) = fixture().await?;
    app.install_offline(crate::Account::offline("default", 42));
    let args = json!({
        "action":"create","account":"*","chat":"me","sender":"self",
        "webhook_url":"http://127.0.0.1:8080/"
    });
    let created = app.call("watch", args).await?;
    let rule = &created.data["watch"];
    assert_eq!(rule["account"], "*");
    assert_eq!(rule["chat_id"], 42);
    assert_eq!(rule["sender_id"], 42);
    assert!(watched(&app, "work")?.contains(&42));
    Ok(())
}

#[tokio::test]
async fn test_action_posts_without_consuming_a_one_shot_watch() -> Result<()> {
    use axum::{Json, Router, routing::post};
    use std::time::Duration;

    let (_dir, app) = fixture().await?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let url = format!("http://{}/fixture", listener.local_addr()?);
    let (tx, mut requests) = tokio::sync::mpsc::channel(1);
    let router = Router::new().route(
        "/fixture",
        post(move |Json(body): Json<Value>| async move {
            tx.try_send(body).unwrap();
        }),
    );
    let created = app
        .call(
            "watch",
            json!({
                "action":"create","webhook_url":url,"account":"work","chat":-18,"topic_id":7
            }),
        )
        .await?;
    let id = text(&created.data["watch"], "id");
    let check = async {
        let response = app
            .call(
                "watch",
                json!({"action":"test","watch_id":id,"account":"work"}),
            )
            .await?;
        assert_eq!(response.data["delivered"], true);
        let body = requests.recv().await.context("missing test POST")?;
        assert_eq!(body["event"], "telegram.watch_test");
        assert_eq!(body["account"], "work");
        assert_eq!(body["chat_id"], -18);
        assert_eq!(body["topic_id"], 7);
        assert_eq!(body["messages"], json!([]));
        let list = app
            .call("watch", json!({"action":"list","account":"work"}))
            .await?;
        assert_eq!(list.data["watches"][0], created.data["watch"]);
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        _ = axum::serve(listener, router) => bail!("test server stopped"),
        result = tokio::time::timeout(Duration::from_secs(5), check) => result??,
    }
    Ok(())
}
