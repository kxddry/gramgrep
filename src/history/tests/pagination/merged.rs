use super::*;
use proptest::prelude::*;

const LABELS: [&str; 2] = ["default", "work"];
type Key = (String, i64, i32);

fn keys(data: &Value) -> Vec<Key> {
    data["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["account"].as_str().unwrap().into(),
                row["chat_id"].as_i64().unwrap(),
                row["id"].as_i64().unwrap() as i32,
            )
        })
        .collect()
}

fn key(label: &str, id: i32) -> Key {
    (label.to_owned(), CHAT, id)
}

// Sources are in increasing ID order. Telegram returns each slice newest first,
// even when the caller scans forwards. Duplicates count towards the RPC limit.
fn slice(rows: &[e::Message], ascending: bool, bound: i32, limit: i32) -> Page {
    let mut matching: Vec<_> = rows
        .iter()
        .filter(|m| {
            bound == 0
                || if ascending {
                    m.id() > bound
                } else {
                    m.id() < bound
                }
        })
        .collect();
    if !ascending {
        matching.reverse();
    }
    let count = matching.len() as i32;
    matching.truncate(limit as usize);
    if ascending {
        matching.reverse();
    }
    page(
        matching.into_iter().cloned().collect(),
        count,
        count > limit,
    )
}

async fn sources(rows: [Vec<e::Message>; 2]) -> Result<(tempfile::TempDir, App)> {
    let (dir, mut app) = forum().await?;
    install(&app, Account::offline("default", 1)).await?;
    app.history_page = Some(Arc::new(move |label, ascending, bound, limit| {
        let i = LABELS.iter().position(|&s| s == label).unwrap();
        Ok(slice(&rows[i], ascending, bound, limit))
    }));
    Ok((dir, app))
}

fn continuation(out: &Output) -> Result<Value> {
    assert_eq!(out.meta["truncated"], true);
    assert!(out.meta.get("next_after_id").is_none());
    assert!(out.meta.get("next_before_id").is_none());
    Ok(json!(
        out.meta["next_cursor"]
            .as_str()
            .context("missing merged cursor")?
    ))
}

async fn walk(app: &App, mut args: Value, max_pages: usize) -> Result<Vec<Key>> {
    let mut got = Vec::new();
    for _ in 0..max_pages {
        let out = app.call("messages", args.clone()).await?;
        assert!(out.meta.get("account_errors").is_none(), "{}", out.meta);
        let rows = keys(&out.data);
        assert_eq!(out.meta["returned"], rows.len());
        assert!(rows.len() <= args["limit"].as_u64().unwrap() as usize);
        got.extend(rows);
        if out.meta["truncated"] == false {
            assert!(out.meta.get("next_cursor").is_none());
            return Ok(got);
        }
        args["cursor"] = continuation(&out)?;
    }
    bail!("history did not finish in {max_pages} pages")
}

#[tokio::test]
async fn same_second_and_same_id_keep_both_accounts() -> Result<()> {
    let (_dir, app) = sources([
        vec![
            message(41, 7),
            message(42, 7),
            message(42, 7),
            message(44, 7),
        ],
        vec![message(42, 7), message(43, 7), message(44, 7)],
    ])
    .await?;
    let args = json!({"chat":CHAT,"topic_id":7,"account":"all","limit":1});
    let expected = vec![
        key("default", 44),
        key("work", 44),
        key("work", 43),
        key("default", 42),
        key("work", 42),
        key("default", 41),
    ];
    // A scalar before_id drops the other account's 44 at the first tie.
    let first = app.call("messages", args.clone()).await?;
    let mut scalar = args.clone();
    scalar["before_id"] = first.data["messages"][0]["id"].clone();
    assert_eq!(
        keys(&app.call("messages", scalar).await?.data),
        [key("work", 43)]
    );
    assert_eq!(walk(&app, args, 8).await?, expected);
    Ok(())
}

#[tokio::test]
async fn sparse_forum_waits_for_the_missing_head() -> Result<()> {
    let span = 2 * PAGE as i32;
    for asc in [true, false] {
        let mut sparse = vec![message(301, 1)];
        if asc {
            sparse.splice(0..0, (301 - span..301).map(|id| message(id, 7)));
        } else {
            sparse.extend((302..302 + span).map(|id| message(id, 7)));
        }
        let other = if asc { 400 } else { 200 };
        let (_dir, app) = sources([sparse, vec![message(other, 1)]]).await?;
        let mut args = json!({"chat":CHAT,"topic_id":1,"account":"all","reverse":asc,"limit":2});
        let first = app.call("messages", args.clone()).await?;
        assert_eq!(keys(&first.data), []);
        args["cursor"] = continuation(&first)?;
        assert_eq!(
            walk(&app, args, 2).await?,
            [key("default", 301), key("work", other)]
        );
    }
    Ok(())
}

#[tokio::test]
async fn sparse_prefix_stops_before_an_unseen_earlier_match() -> Result<()> {
    let mut sparse = vec![message(10, 1)];
    sparse.extend((11..10 + 2 * PAGE as i32).map(|id| message(id, 7)));
    sparse.push(message(250, 1));
    let (_dir, app) =
        sources([sparse, vec![message(5, 1), message(9, 1), message(251, 1)]]).await?;
    let args = json!({"chat":CHAT,"topic_id":1,"account":"all","limit":4});
    assert_eq!(
        walk(&app, args, 3).await?,
        [
            key("work", 251),
            key("default", 250),
            key("default", 10),
            key("work", 9),
            key("work", 5)
        ]
    );
    Ok(())
}

#[tokio::test]
async fn recover_after_a_partial_read_without_rewinding_either_label() -> Result<()> {
    let (_dir, mut app) = sources([
        vec![message(10, 7), message(30, 7), message(50, 7)],
        vec![message(20, 7), message(40, 7), message(60, 7)],
    ])
    .await?;
    let mut args = json!({"chat":CHAT,"account":"all","limit":2});
    let first = app.call("messages", args.clone()).await?;
    assert_eq!(keys(&first.data), [key("work", 60), key("default", 50)]);
    args["cursor"] = continuation(&first)?;
    let normal = app.history_page.clone().unwrap();
    app.history_page = Some(Arc::new(move |label, asc, bound, limit| {
        if label == "work" {
            bail!("TIMEOUT: try again");
        }
        normal(label, asc, bound, limit)
    }));
    let partial = app.call("messages", args.clone()).await?;
    assert_eq!(partial.meta["account_errors"]["work"]["code"], "TIMEOUT");
    assert_eq!(partial.data["accounts"], json!(["default"]));
    assert_eq!(
        keys(&partial.data),
        [key("default", 30), key("default", 10)]
    );
    args["cursor"] = continuation(&partial)?;
    let err = app.call("messages", args.clone()).await.err().unwrap();
    assert_eq!(crate::failure(&err)["error"]["code"], "TIMEOUT");
    app.history_page = Some(Arc::new(|label, asc, bound, limit| {
        assert_eq!(label, "work");
        assert_eq!(bound, 60);
        Ok(slice(
            &[message(20, 7), message(40, 7), message(60, 7)],
            asc,
            bound,
            limit,
        ))
    }));
    assert_eq!(
        walk(&app, args, 1).await?,
        [key("work", 40), key("work", 20)]
    );
    Ok(())
}

#[tokio::test]
async fn cursor_binds_all_arguments_and_resolved_peer() -> Result<()> {
    let (_dir, app) = sources([vec![message(10, 1)], vec![message(10, 1)]]).await?;
    for label in LABELS {
        app.mirror.set_alias(label, CHAT, Some("team"))?;
    }
    let mut args = json!({"account":"all","chat":"team","limit":1});
    let first = app.call("messages", args.clone()).await?;
    args["cursor"] = continuation(&first)?;
    for change in [
        json!({"limit":2}),
        json!({"topic_id":7}),
        json!({"after_id":1}),
        json!({"before_id":10}),
        json!({"reverse":true}),
        json!({"account":"work"}),
        json!({"chat":CHAT}),
        json!({"from_date":"2026-12-30"}),
        json!({"query":"x"}),
        json!({"from_user":"me"}),
        json!({"ids":[10]}),
        json!({"around_id":10}),
        json!({"unread_only":true}),
        json!({"cursor":"no-such-token"}),
    ] {
        let mut other = args.clone();
        other
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        let err = app.call("messages", other).await.err().unwrap();
        assert_eq!(
            crate::failure(&err)["error"]["code"],
            "INVALID_CURSOR",
            "{change}"
        );
    }
    for _ in 0..2 {
        assert_eq!(walk(&app, args.clone(), 1).await?, [key("work", 10)]);
    }
    app.mirror.set_alias("work", CHAT, None)?;
    app.mirror.set_alias("work", -33, Some("team"))?;
    let err = app.call("messages", args).await.err().unwrap();
    assert_eq!(crate::failure(&err)["error"]["code"], "INVALID_CURSOR");
    Ok(())
}

// Generate gaps, overlaps and timestamp ties. The two ID spaces need not be
// synchronized. The oracle uses the fixture, never a cursor or a server count.
async fn check_union(
    inputs: [Vec<i32>; 2],
    ascending: bool,
    limit: usize,
    shift: i32,
) -> Result<()> {
    let mut expected = Vec::new();
    let mut rows = [Vec::new(), Vec::new()];
    let (low, high) = (4, 498);
    for (index, mut ids) in inputs.into_iter().enumerate() {
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            let topic = if id % 7 == 0 { 8 } else { 7 };
            let second = id / 5 + if index == 0 { 0 } else { shift };
            let e::Message::Message(mut m) = message(id, topic) else {
                unreachable!()
            };
            m.date += second;
            rows[index].push(m.into());
            if low < id && id < high && topic == 7 && (1..=99).contains(&second) {
                expected.push(((second, id), key(LABELS[index], id)));
            }
        }
    }
    expected.sort_by(|(a, _), (b, _)| if ascending { a.cmp(b) } else { b.cmp(a) });
    let expected: Vec<_> = expected.into_iter().map(|(_, key)| key).collect();
    let (_dir, app) = sources(rows).await?;
    let args = json!({"chat":CHAT,"topic_id":7,"account":"all","reverse":ascending,
        "after_id":low,"before_id":high,"limit":limit,"sync_to_db":false,
        "from_date":"2026-12-30T00:00:01Z","to_date":"2026-12-30T00:01:39Z"});
    assert_eq!(walk(&app, args, expected.len() + 4).await?, expected);
    Ok(())
}

#[tokio::test]
async fn cross_rpc_and_tool_limits_in_both_directions() -> Result<()> {
    for asc in [true, false] {
        for limit in [1, DEFAULT_LIMIT, PAGE - 1, PAGE, PAGE + 1, MAX_LIMIT] {
            check_union(
                [
                    (1..=500).step_by(2).collect(),
                    (3..=500).step_by(2).collect(),
                ],
                asc,
                limit,
                2,
            )
            .await?;
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn stable_pages_equal_the_sorted_union(
        a in prop::collection::vec(1i32..120,0..40),
        b in prop::collection::vec(1i32..120,0..40),
        asc in any::<bool>(), limit in 1usize..14, shift in -3i32..4
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(check_union([a,b],asc,limit,shift)).unwrap();
    }
}

#[tokio::test]
async fn overlapping_rpc_pages_keep_only_emitted_transcription_hints() -> Result<()> {
    let n = |id| note(id, 7, 0, false);
    let (_dir, mut app) = sources([vec![n(42), n(43), n(44)], vec![n(42), n(44)]]).await?;
    let normal = app.history_page.take().unwrap();
    app.history_page = Some(Arc::new(move |label, asc, bound, limit| {
        if label == "default" {
            return Ok(match bound {
                0 => page(vec![n(44), n(43), n(43)], 3, false),
                43 => page(vec![n(43), n(42)], 1, false),
                _ => panic!("unexpected bound {bound}"),
            });
        }
        normal(label, asc, bound, limit)
    }));
    app.mirror
        .save_transcript("work", CHAT, 44, 44, &json!({"text":"cached"}))?;
    let mut args = json!({"chat":CHAT,"topic_id":7,"account":"all","limit":3});
    let first = app.call("messages", args.clone()).await?;
    assert_eq!(
        keys(&first.data),
        [key("default", 44), key("work", 44), key("default", 43)]
    );
    assert_eq!(first.data["messages"][1]["transcript"], "cached");
    let hints = first.data["batch_transcribe"].as_array().unwrap();
    assert_eq!(hints.len(), 1);
    assert_eq!(
        hints[0]["args"],
        json!({
            "action":"transcribe","chat":CHAT,"topic_id":7,"account":"default","msg_ids":[44,43]
        })
    );
    args["cursor"] = continuation(&first)?;
    let last = app.call("messages", args).await?;
    assert_eq!(keys(&last.data), [key("default", 42), key("work", 42)]);
    assert_eq!(last.meta["truncated"], false);
    let hints = last.data["batch_transcribe"].as_array().unwrap();
    assert_eq!(hints.len(), 2);
    for (hint, label) in hints.iter().zip(LABELS) {
        assert_eq!(hint["args"]["account"], label);
        assert_eq!(hint["args"]["msg_ids"], json!([42]));
    }
    Ok(())
}

#[tokio::test]
async fn offline_label_can_join_after_the_other_is_exhausted() -> Result<()> {
    let (_dir, mut app) = forum().await?;
    app.history_page = Some(Arc::new(|label, _, bound, _| {
        assert_eq!(bound, 0);
        let id = if label == "work" { 10 } else { 20 };
        Ok(page(vec![message(id, 7)], 1, false))
    }));
    let mut args = json!({"chat":CHAT,"account":"all"});
    let first = app.call("messages", args.clone()).await?;
    assert_eq!(
        first.meta["account_errors"]["default"]["code"],
        "ACCOUNT_OFFLINE"
    );
    assert_eq!(keys(&first.data), [key("work", 10)]);
    args["cursor"] = continuation(&first)?;
    install(&app, Account::offline("default", 1)).await?;
    let last = app.call("messages", args).await?;
    assert_eq!(last.data["accounts"], json!(["default"]));
    assert_eq!(keys(&last.data), [key("default", 20)]);
    assert_eq!(last.meta["truncated"], false);
    Ok(())
}

#[tokio::test]
async fn a_changed_account_invalidates_the_whole_cursor() -> Result<()> {
    let (_dir, app) = sources([vec![message(9, 7), message(10, 7)], vec![message(8, 7)]]).await?;
    let mut args = json!({"chat":CHAT,"account":"all","limit":1});
    let first = app.call("messages", args.clone()).await?;
    args["cursor"] = continuation(&first)?;
    install(&app, Account::offline("work", 3)).await?;
    let err = app.call("messages", args).await.err().unwrap();
    assert_eq!(crate::failure(&err)["error"]["code"], "INVALID_CURSOR");
    Ok(())
}

#[tokio::test]
async fn visible_lookahead_is_required_under_a_topic_allowlist() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str(
        &format!(
            "TELEGRAM_SESSION_NAME=home\nTELEGRAM_SESSION_NAME_WORK=work\nTELEGRAM_ALLOWED_CHAT_IDS={CHAT}:7"
        ),
        &dir.path().join("test.env"),
    )?;
    let mut app = App::start(cfg, true).await?;
    for (label, user) in [("default", 1), ("work", 2)] {
        install(&app, Account::offline(label, user)).await?;
    }
    app.history_page = Some(Arc::new(|label, asc, bound, limit| {
        let topic = if label == "default" { 7 } else { 8 };
        let mut rows: Vec<_> = (1..=100).map(|id| message(id, 8)).collect();
        rows.extend([message(101, topic), message(102, topic)]);
        Ok(slice(&rows, asc, bound, limit))
    }));
    let mut args = json!({"chat":CHAT,"account":"all","limit":1});
    for id in [102, 101] {
        let out = app.call("messages", args.clone()).await?;
        assert_eq!(keys(&out.data), [key("default", id)]);
        assert_eq!(out.meta["scanned"], 1);
        if id == 102 {
            args["cursor"] = continuation(&out)?;
        } else {
            assert_eq!(out.meta["truncated"], false);
            assert!(out.meta.get("next_cursor").is_none());
        }
    }
    Ok(())
}

#[tokio::test]
async fn reordered_dates_cannot_advance_past_an_unseen_id() -> Result<()> {
    let (_dir, app) = sources([vec![note(11, 7, 2, false), note(12, 7, 1, false)], vec![]]).await?;
    for limit in [1, 2] {
        let mut args = json!({"chat":CHAT,"account":"all","limit":limit});
        if limit == 1 {
            args["cursor"] = continuation(&app.call("messages", args.clone()).await?)?;
        }
        let err = app.call("messages", args).await.err().unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], "INVALID_RESPONSE");
    }
    Ok(())
}

#[tokio::test]
async fn subsecond_interval_can_be_valid_but_empty() -> Result<()> {
    let (_dir, mut app) = sources([vec![], vec![]]).await?;
    app.history_page = Some(Arc::new(|_, _, _, _| panic!("no whole second in range")));
    for account in ["work", "all"] {
        let mut args = json!({"chat":CHAT,"topic_id":7,"account":account,
            "from_date":"2026-12-30T03:00:00.001+03:00","to_date":"2026-12-30T00:00:00.999Z"});
        let out = app.call("messages", args.clone()).await?;
        assert_eq!(out.data["messages"], json!([]));
        assert_eq!(out.meta["truncated"], false);
        assert!(out.meta.get("next_cursor").is_none());
        args["from_date"] = json!("2026-12-30T00:00:00.9999Z");
        let err = app.call("messages", args).await.err().unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], "INVALID_DATE");
        let end_of_day = json!({"chat":CHAT,"account":account,
            "from_date":"2026-12-30T23:59:59.999Z","to_date":"2026-12-30"});
        let out = app.call("messages", end_of_day).await?;
        assert_eq!(out.data["messages"], json!([]));
        assert_eq!(out.meta["truncated"], false);
    }
    Ok(())
}

#[tokio::test]
async fn only_emitted_notes_use_the_shared_read_budget() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str(
        "TELEGRAM_SESSION_NAME=home\nTELEGRAM_SESSION_NAME_WORK=work\nTELEGRAM_TRANSCRIBE_ON_READ=true",
        &dir.path().join("test.env"),
    )?;
    let mut app = App::start(cfg, true).await?;
    for (label, user) in [("default", 1), ("work", 2)] {
        install(&app, Account::offline(label, user)).await?;
        // Exhaust the local media quota. No recognition RPC can start.
        while app.charge(label, "media", Some(CHAT)).is_ok() {}
    }
    app.history_page = Some(Arc::new(|label, asc, bound, limit| {
        let second = i32::from(label == "work");
        let notes: Vec<_> = (10..15).map(|id| note(id, 7, second, false)).collect();
        Ok(slice(&notes, asc, bound, limit))
    }));
    let mut args = json!({"chat":CHAT,"account":"all","topic_id":7,"limit":5});
    for label in ["work", "default"] {
        let out = app.call("messages", args.clone()).await?;
        assert_eq!(out.meta["returned"], 5);
        for row in out.data["messages"].as_array().unwrap() {
            assert_eq!(row["account"], label);
            assert_eq!(row["transcript_error"], "RATE_LIMITED", "{row}");
            assert_ne!(row["transcript_skipped"], "limit");
        }
        if label == "work" {
            args["cursor"] = continuation(&out)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn only_emitted_rows_reach_the_mirror() -> Result<()> {
    let (_dir, app) = sources([vec![note(42, 7, 0, true)], vec![note(42, 7, 0, false)]]).await?;
    let mut args = json!({"chat":CHAT,"topic_id":7,"account":"all","limit":1});
    for (i, label) in LABELS.iter().enumerate() {
        let out = app.call("messages", args.clone()).await?;
        assert_eq!(keys(&out.data), [key(label, 42)]);
        let count: i64 = app.mirror.lock()?.query_row(
            "SELECT count(*) FROM messages WHERE chat_id=? AND msg_id=42",
            [CHAT],
            |r| r.get(0),
        )?;
        assert_eq!(count, (i + 1) as i64);
        args["cursor"] = out.meta["next_cursor"].clone();
    }
    Ok(())
}

#[tokio::test]
async fn stale_snapshot_keeps_the_failed_position() -> Result<()> {
    let (_dir, mut app) = sources([
        vec![message(11, 7), message(13, 7)],
        vec![message(10, 7), message(12, 7)],
    ])
    .await?;
    let mut args = json!({"chat":CHAT,"account":"all","limit":2});
    let first = app.call("messages", args.clone()).await?;
    assert_eq!(keys(&first.data), [key("default", 13), key("work", 12)]);
    args["cursor"] = continuation(&first)?;
    let normal = app.history_page.clone().unwrap();
    let original = normal.clone();
    let db = app.mirror.clone();
    app.history_page = Some(Arc::new(move |label, asc, bound, limit| {
        if label == "work" {
            // Wrap the same change log that guards history against live edits.
            let ids = (1..=crate::mirror::RECENT_EDITS as i32).collect::<Vec<_>>();
            db.set_pinned(label, CHAT, &ids, true)?;
        }
        normal(label, asc, bound, limit)
    }));
    // A partial response must resume the failed account. If the entire
    // snapshot expired, retry both accounts with the original cursor.
    let mut received = match app.call("messages", args.clone()).await {
        Ok(partial) => {
            assert_eq!(
                partial.meta["account_errors"]["work"]["code"],
                "STALE_SNAPSHOT"
            );
            args["cursor"] = continuation(&partial)?;
            keys(&partial.data)
        }
        Err(err) => {
            assert_eq!(crate::failure(&err)["error"]["code"], "STALE_SNAPSHOT");
            Vec::new()
        }
    };
    app.history_page = Some(original);
    received.extend(walk(&app, args, 1).await?);
    assert_eq!(received, [key("default", 11), key("work", 10)]);
    Ok(())
}

#[tokio::test]
async fn all_failed_sources_report_the_longest_wait() -> Result<()> {
    let (_dir, mut app) = sources([vec![], vec![]]).await?;
    app.history_page = Some(Arc::new(|label, _, _, _| {
        let delay = if label == "work" { 11 } else { 2 };
        let rpc = t::RpcError {
            error_code: 420,
            error_message: format!("FLOOD_WAIT_{delay}"),
        };
        Err(grammers_client::InvocationError::Rpc(rpc.into()).into())
    }));
    let err = app
        .call("messages", json!({"chat":CHAT,"account":"all"}))
        .await
        .err()
        .unwrap();
    assert_eq!(crate::failure(&err)["error"]["retry_after_sec"], 11);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_branches_keep_their_own_bounds_at_an_inclusive_second() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str(
        "TELEGRAM_SESSION_NAME_A=a\nTELEGRAM_SESSION_NAME_B=b\nTELEGRAM_SESSION_NAME_C=c",
        &dir.path().join("test.env"),
    )?;
    let mut app = App::start(cfg, true).await?;
    for (label, user) in [("a", 1), ("b", 2), ("c", 3)] {
        install(&app, Account::offline(label, user)).await?;
    }
    app.history_page = Some(Arc::new(|_, asc, bound, limit| {
        let rows = [
            note(41, 7, 0, false),
            note(42, 7, 1, true),
            note(43, 7, 1, false),
            note(44, 7, 2, true),
        ];
        Ok(slice(&rows, asc, bound, limit))
    }));
    let mut args = json!({"chat":CHAT,"topic_id":7,"account":"all","limit":2,
        "from_date":"2026-12-30T00:00:00.999Z","to_date":"2026-12-30T03:00:01+03:00"});
    let first = app.call("messages", args.clone()).await?;
    assert_eq!(keys(&first.data), [key("a", 43), key("b", 43)]);
    args["cursor"] = continuation(&first)?;
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let branch = || {
        let (app, args, gate) = (app.clone(), args.clone(), gate.clone());
        tokio::spawn(async move {
            gate.wait().await;
            walk(&app, args, 2).await
        })
    };
    let (left, right) = tokio::try_join!(branch(), branch())?;
    let tail = [key("c", 43), key("a", 42), key("b", 42), key("c", 42)];
    assert_eq!(left?, tail);
    assert_eq!(right?, tail);
    assert_eq!(walk(&app, args, 2).await?, tail);
    let count: i64 = app.mirror.lock()?.query_row(
        "SELECT count(*) FROM messages WHERE chat_id=?",
        [CHAT],
        |r| r.get(0),
    )?;
    assert_eq!(count, 6);
    Ok(())
}
