use super::*;

#[test]
fn parsed_requests_keep_ids_names_accounts_and_enums() -> Result<()> {
    let request = Request::parse(
        "message_action",
        json!({"account":"work","chat":-7,"to_chat":"42","action":"forward","msg_ids":[1,2]}),
    )?;
    assert_eq!(request.name(), "message_action");
    assert_eq!(request.account(), Some("work"));
    let Request::MessageAction(args) = request else {
        panic!("wrong request variant");
    };
    assert_eq!(args.chat, Peer::Id(-7));
    assert_eq!(args.to_chat, Some(Peer::Name("42".into())));
    assert_eq!(args.action, Action::Forward);
    assert_eq!(args.msg_ids, Some(vec![1, 2]));
    assert_eq!(json!(Action::ClickButton), "click_button");
    assert_eq!(json!(args)["to_chat"], "42");
    Ok(())
}

#[test]
fn archive_default_and_explicit_null_are_distinct() -> Result<()> {
    assert_eq!(Chats::default().archived, Some(false));
    assert_eq!(
        schema::<Chats>()["properties"]["archived"]["default"],
        false
    );
    for (input, expected) in [
        (json!({}), Some(false)),
        (json!({"archived":false}), Some(false)),
        (json!({"archived":true}), Some(true)),
        (json!({"archived":null}), None),
    ] {
        let Request::Chats(args) = Request::parse("chats", input)? else {
            panic!("wrong request variant");
        };
        assert_eq!(args.archived, expected);
    }
    Ok(())
}

#[test]
fn nested_schemas_describe_only_supported_fields() {
    let messages = schema::<Messages>();
    let targets = messages["properties"]["chats"]["items"]["anyOf"]
        .as_array()
        .unwrap();
    let chat = targets.iter().find(|v| v["type"] == "object").unwrap();
    assert!(chat.get("required").is_none());
    let names = ["chat", "chat_id", "id"];
    assert_eq!(
        chat["oneOf"],
        json!(names.map(|key| json!({"required": [key]})))
    );
    for key in names {
        assert_eq!(
            chat["properties"][key],
            json!({"type":["integer","string"]})
        );
        assert!(Request::parse("messages", json!({"chats":[{(key):1}]})).is_ok());
    }
    assert_eq!(chat["properties"]["account"]["type"], "string");
    let media = schema::<Media>();
    let batch = schema::<Batch>();
    let step = &batch["properties"]["steps"]["items"];
    assert!(step["properties"].get("where").is_some());
    assert!(step["properties"].get("filter").is_none());
    for entry in [chat, &media["properties"]["targets"]["items"], step] {
        assert_eq!(entry["additionalProperties"], false);
    }
}

#[test]
fn chat_overrides_distinguish_inherit_clear_and_set() -> Result<()> {
    let Request::Messages(args) = Request::parse(
        "messages",
        json!({"chats":[42, {"id":"a"}, {"chat_id":3,"after_id":null,"topic_id":5},
            {"chat":4,"account":"work","after_id":0,"topic_id":null}]}),
    )?
    else {
        panic!("wrong request variant");
    };
    let entries = args.chats.unwrap();
    assert_eq!(entries[0], Either::First(Peer::Id(42)));
    assert_eq!(json!(entries[1]), json!({"chat":"a"}));
    assert_eq!(
        json!(entries[2]),
        json!({"chat":3,"after_id":null,"topic_id":5})
    );
    let Either::Second(last) = &entries[3] else {
        panic!("expected chat target");
    };
    assert_eq!(last.account.as_deref(), Some("work"));
    assert_eq!(last.after_id, Some(Some(0)));
    assert_eq!(last.topic_id, Some(None));
    Ok(())
}

#[test]
fn nested_entries_are_closed_objects() {
    for (name, args) in [
        ("messages", json!({"chats":[{"id":1,"account":null}]})),
        ("messages", json!({"chats":[{"account":"work"}]})),
        ("messages", json!({"chats":[{"chat":1,"id":2}]})),
        ("messages", json!({"chats":[{"chat":1,"unexpected":2}]})),
        ("messages", json!({"chats":[[1,"work",null,null]]})),
        (
            "media",
            json!({"targets":[{"chat":1,"msg_id":1,"force":true}]}),
        ),
        ("media", json!({"targets":[[1,null,null,1,null,null]]})),
        ("batch", json!({"steps":[{"id":"a","tool":"sql","typo":1}]})),
        (
            "batch",
            json!({"steps":[["a","sql",null,null,null,null,null,null]]}),
        ),
    ] {
        assert!(
            Request::parse(name, args)
                .unwrap_err()
                .to_string()
                .starts_with("INVALID_ARGUMENT:")
        );
    }
}

#[test]
fn batch_keeps_substitutions_until_resolution() -> Result<()> {
    let request = Request::parse(
        "batch",
        json!({"steps":[{"id":"read","tool":"messages","args":{"chat":"$item.id"},
            "where":{"id":{"gt":5}},"select":["id"]}]}),
    )?;
    assert_eq!(request.account(), None);
    let Request::Batch(args) = request else {
        panic!("wrong request variant");
    };
    let step = &args.steps[0];
    assert_eq!(step.args, Some(json!({"chat":"$item.id"})));
    assert_eq!(step.filter, json!({"id":{"gt":5}}));
    assert_eq!(json!(step)["where"], step.filter);
    Ok(())
}

#[test]
fn diagnostics_do_not_echo_values_or_user_supplied_keys() {
    for (name, args) in [
        ("watch", json!({"action":"PRIVATE_PAYLOAD"})),
        ("watch", json!({"secret":{"key":"PRIVATE_PAYLOAD"}})),
        ("watch", json!({"PRIVATE_PAYLOAD":1})),
        ("messages", json!({"after_map":{"PRIVATE_PAYLOAD":"bad"}})),
        ("media", json!({"targets":[{"PRIVATE_PAYLOAD":1}]})),
        ("send", json!({"text":"PRIVATE_PAYLOAD"})),
    ] {
        let error = Request::parse(name, args).unwrap_err();
        assert!(error.to_string().starts_with("INVALID_ARGUMENT:"));
        assert!(!format!("{error:?}").contains("PRIVATE_PAYLOAD"));
    }
}
