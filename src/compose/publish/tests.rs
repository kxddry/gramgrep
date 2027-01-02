use super::*;

fn target(id: i64) -> Target {
    Target::offline(PeerId::user(id).unwrap(), None)
}

fn assigned(random_id: i64, id: i32) -> e::Update {
    t::UpdateStoryId { random_id, id }.into()
}

fn story(user_id: i64, item: impl Into<e::StoryItem>) -> e::Update {
    t::UpdateStory {
        peer: t::PeerUser { user_id }.into(),
        story: item.into(),
    }
    .into()
}

fn item() -> t::StoryItem {
    record::tests::story(42, 100, 86_500)
}

fn receipt(updates: Vec<e::Update>) -> Result<Value> {
    let result = t::Updates {
        updates,
        chats: vec![],
        users: vec![],
        date: 100,
        seq: 1,
    }
    .into();
    Ok(confirm("test", target(7), StoryAudience::CloseFriends, 55, &result)?.data)
}

#[test]
fn personal_story_sends_one_explicit_rule_and_the_formatted_caption() {
    use e::InputPrivacyRule::*;
    for (audience, rule) in [
        (StoryAudience::Everyone, InputPrivacyValueAllowAll),
        (StoryAudience::Contacts, InputPrivacyValueAllowContacts),
        (
            StoryAudience::CloseFriends,
            InputPrivacyValueAllowCloseFriends,
        ),
    ] {
        let body = format_body(Some("🚀<b>go</b>"), Some(Parse::Html));
        let call = request(audience, e::InputMedia::Empty, body.clone());
        assert_eq!(call.peer, e::InputPeer::PeerSelf);
        assert_eq!(call.privacy_rules, [rule]);
        assert_eq!((call.caption, call.entities), (Some(body.0), body.1));
        assert_eq!(call.period, Some(86_400));
        assert!(!call.pinned);
        let bare = request(audience, e::InputMedia::Empty, Body::default());
        assert!(bare.caption.is_none() && bare.entities.is_none());
    }
}

#[test]
fn matching_story_id_is_sufficient_but_cannot_verify_the_audience_alone() -> Result<()> {
    let evidence = t::UpdateShort {
        update: assigned(55, 42),
        date: 100,
    }
    .into();
    let output = confirm("test", target(7), StoryAudience::Contacts, 55, &evidence)?;
    assert_eq!(
        output.data,
        json!({
            "sent":true,"published":true,"delivery_state":"published",
            "account":"test","peer_id":7,"story_id":42,
            "story_audience":"contacts","audience_verified":false
        })
    );
    let mut entry = item();
    entry.close_friends = true;
    entry.privacy = Some(vec![e::PrivacyRule::PrivacyValueAllowCloseFriends]);
    let data = receipt(vec![story(7, entry), assigned(56, 43), assigned(55, 42)])?;
    assert_eq!(data["date_utc"], record::iso(100));
    assert_eq!(data["expire_date_utc"], record::iso(86_500));
    assert_eq!(data["pinned"], false);
    assert_eq!(data["story_audience"], "close_friends");
    assert_eq!(data["audience_verified"], true);
    Ok(())
}

#[test]
fn audience_evidence_distinguishes_absent_rules_from_an_unexpected_audience() -> Result<()> {
    use e::PrivacyRule::*;
    let mut entry = item();
    assert!(!verify_audience(&entry, StoryAudience::Contacts)?);
    entry.contacts = true;
    assert!(verify_audience(&entry, StoryAudience::Contacts)?);
    entry.privacy = Some(vec![PrivacyValueAllowContacts, PrivacyValueDisallowAll]);
    assert!(verify_audience(&entry, StoryAudience::Contacts)?);
    entry.privacy = Some(vec![PrivacyValueAllowContacts, PrivacyValueAllowAll]);
    assert!(verify_audience(&entry, StoryAudience::Contacts).is_err());
    entry.privacy = Some(vec![PrivacyValueAllowAll]);
    assert!(verify_audience(&entry, StoryAudience::Everyone).is_err());
    entry.contacts = false;
    assert!(verify_audience(&entry, StoryAudience::Everyone)?);
    Ok(())
}

#[test]
fn story_receipt_rejects_missing_ambiguous_or_contradictory_evidence() {
    let ok = assigned(55, 42);
    let mut wrong_author = item();
    wrong_author.from_id = Some(t::PeerUser { user_id: 8 }.into());
    let mut wrong_rules = item();
    wrong_rules.close_friends = true;
    wrong_rules.privacy = Some(vec![e::PrivacyRule::PrivacyValueAllowAll]);
    let mut wrong_flags = item();
    wrong_flags.public = true;
    let mut wrong_period = item();
    wrong_period.expire_date -= 1;
    let mut pinned = item();
    pinned.pinned = true;
    for updates in [
        vec![],
        vec![story(7, item())],
        vec![assigned(56, 42)],
        vec![assigned(55, 0)],
        vec![
            t::UpdateMessageId {
                random_id: 55,
                id: 42,
            }
            .into(),
        ],
        vec![ok.clone(), ok.clone()],
        vec![ok.clone(), assigned(55, 43)],
        vec![ok.clone(), assigned(56, 42)],
        vec![ok.clone(), story(8, item())],
        vec![ok.clone(), story(7, wrong_author)],
        vec![ok.clone(), story(7, wrong_rules)],
        vec![ok.clone(), story(7, wrong_flags)],
        vec![ok.clone(), story(7, wrong_period)],
        vec![ok.clone(), story(7, pinned)],
        vec![ok.clone(), story(7, item()), story(7, item())],
        vec![ok, story(7, t::StoryItemDeleted { id: 42 })],
    ] {
        let error = crate::failure(&receipt(updates).unwrap_err());
        assert_eq!(error["error"]["code"], "SEND_UNCONFIRMED");
        assert_eq!(error["error"]["detail"]["delivery"], "unknown");
    }
}

#[tokio::test]
async fn disconnected_publication_is_audited_once_without_the_caption() -> Result<()> {
    let (_dir, app, account) = crate::compose::tests::offline().await?;
    let missing: Send = serde_json::from_value(json!({"chat":"me","account":"default"}))?;
    let args = Send {
        story_audience: Some(StoryAudience::Contacts),
        ..missing.clone()
    };
    let log = app.config.data_dir.join("audit.jsonl");
    assert!(check_slot(&app, &account).await.is_err());
    let send = |owner, args| {
        app.audited(publish(
            &app,
            &account,
            target(owner),
            args,
            e::InputMedia::Empty,
            ("private caption".into(), None),
        ))
    };
    assert!(send(7, &missing).await.is_err());
    assert!(send(8, &args).await.is_err());
    assert!(!log.exists());
    let error = crate::failure(&send(7, &args).await.err().unwrap());
    assert_eq!(error["error"]["code"], "SEND_UNCONFIRMED");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("active stories")
    );
    app.stop.cancel();
    let error = crate::failure(&send(7, &args).await.err().unwrap());
    assert_eq!(error["error"]["code"], "CANCELLED");
    let log = std::fs::read_to_string(log)?;
    assert!(!log.contains("private caption"));
    let rows = log
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Value>, _>>()?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["action"], "publish_story");
    assert_eq!(rows[0]["chat_id"], 7);
    assert_eq!(rows[0]["id"], rows[1]["id"]);
    assert_eq!(rows[1]["ok"], false);
    Ok(())
}
