use super::*;

fn sample(id: usize) -> Value {
    json!({"account":"a","kind":"new","chat_id":1,"msg_id":id,"text":"private","media":{"kind":"voice","source_id":33}})
}

async fn read(bus: &Events, args: Value) -> Value {
    let mut filter = Filter::parse(&args, 90.0, bus).unwrap();
    filter.timeout = Duration::ZERO;
    bus.poll(filter, |_, _| true).await
}

#[tokio::test]
async fn filters_and_scope_precede_limit_and_redaction_is_local() {
    let bus = Events::new();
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
    let args = json!({"account":"a","chat":"1","after_seq":0,"limit":1,"include_text":false});
    let result = bus
        .poll(Filter::parse(&args, 90., &bus).unwrap(), |_, topic| {
            topic == Some(4)
        })
        .await;
    assert_eq!(result["last_seq"], 5);
    assert_eq!(result["events"][0]["seq"], 5);
    assert!(result["events"][0].get("text").is_none());
    assert_eq!(result["events"][0]["media"]["source_id"], 33);
    assert_eq!(result["settled"], true);
    let next = read(&bus, json!({"after_seq":5})).await;
    assert_eq!(next["events"][0]["text"], "private");
    assert_eq!(next["events"][0]["seq"], 6);
    for seq in 1..=6 {
        assert_eq!(live.recv().await.unwrap()["seq"], seq);
    }
}

#[tokio::test]
async fn boot_reset_and_exact_eviction_boundary() {
    let bus = Events::new();
    for i in 0..CAPACITY + 2 {
        bus.publish(sample(i));
    }
    let reset = read(
        &bus,
        json!({"boot_id":"previous","after_seq":9999,"limit":1}),
    )
    .await;
    assert_eq!(reset["boot_id"], bus.boot_id());
    assert_eq!(reset["reset"], true);
    assert_eq!(reset["gap"], true);
    assert_eq!(reset["last_seq"], 3);
    let edge = read(&bus, json!({"boot_id":bus.boot_id(),"after_seq":2})).await;
    assert_eq!(edge["gap"], false);
    assert_eq!(edge["reset"], false);
    let tail = read(&bus, json!({"boot_id":"previous"})).await;
    assert_eq!(tail["reset"], true);
    assert_eq!(tail["events"], json!([]));
    assert_eq!(tail["last_seq"], CAPACITY + 2);
    assert_eq!(tail["gap"], false);
    assert_eq!(tail["settled"], false);
}

#[tokio::test]
async fn future_only_waiters_get_the_same_burst() {
    let bus = Events::new();
    bus.publish(sample(0));
    let args = json!({"settle_sec":0.01,"timeout":1.0,"limit":3});
    let wait = || bus.poll(Filter::parse(&args, 90., &bus).unwrap(), |_, _| true);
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
    let bus = Events::new();
    bus.publish(json!({"chat_id":1,"kind":"delete"}));
    bus.publish(sample(2));
    let first = read(
        &bus,
        json!({"kinds":[" DELETE ","delete"],"limit":1,"settle_sec":1,"after_seq":0}),
    )
    .await;
    assert_eq!(first["last_seq"], 1);
    assert_eq!(first["settled"], false);
    for bad in [json!([]), json!(["bad"]), json!([2]), json!("delete")] {
        assert!(Filter::parse(&json!({"kinds":bad}), 90., &bus).is_err());
    }
}

#[tokio::test]
async fn future_cursor_and_slow_resolution_keep_new_events() {
    let bus = Events::new();
    for (i, after) in [-1, 1000].into_iter().enumerate() {
        let args = json!({"after_seq":after});
        let mut filter = Filter::parse(&args, 90., &bus).unwrap();
        filter.timeout = Duration::ZERO;
        bus.publish(sample(i));
        let result = bus.poll(filter, |_, _| true).await;
        assert_eq!(result["events"][0]["msg_id"], i);
        assert_eq!(result["last_seq"], i + 1);
    }
}

#[tokio::test]
async fn live_and_replay_exclude_private_message_fields() {
    let bus = Events::new();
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
    assert_eq!(read(&bus, json!({"after_seq":0})).await["events"][0], row);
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
