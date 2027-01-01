use super::*;

/// One local snapshot per account page. A dialog card alone (including one
/// just created by this request) says nothing about the retained history.
pub(super) fn attach(app: &App, ac: &Account, args: &Chats, cards: &mut [Value]) -> Result<()> {
    if !args.includes(ChatInfo::Coverage) || cards.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = cards
        .iter_mut()
        .map(|card| {
            card["coverage"] = Value::Null;
            card["id"]
                .as_i64()
                .filter(|&id| app.config.allows(id, None))
        })
        .collect();
    let db = app.mirror.lock()?;
    // Visit the short ID list first to use both columns of the chats primary key.
    let mut statement = db.prepare_cached(
        "SELECT ids.key, history_complete, oldest_synced_date_utc, synced_messages_count,
                last_backfill_at, backfill_msg_id
         FROM json_each(?2) ids CROSS JOIN chats ON account=?1 AND chat_id=ids.value
         WHERE synced_messages_count>0 OR last_backfill_at IS NOT NULL OR history_complete=1",
    )?;
    let mut rows = statement.query(params![ac.label, json!(ids)])?;
    while let Some(row) = rows.next()? {
        let card = &mut cards[row.get::<_, u32>(0)? as usize];
        // A live top can be newer than the mirror even with sync_to_db=false.
        let complete = row.get::<_, Option<bool>>(1)? == Some(true)
            && row.get::<_, Option<i64>>(5)? >= card["last_msg_id"].as_i64();
        card["coverage"] = json!({
            "history_complete": complete,
            "oldest_synced_date_utc": row.get::<_, Option<String>>(2)?,
            "synced_messages_count": row.get::<_, Option<i64>>(3)?,
            "last_backfill_at": row.get::<_, Option<String>>(4)?,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialogs::tests::offline;

    #[tokio::test]
    async fn coverage_matches_each_account_and_live_top_without_writing() -> Result<()> {
        let (_dir, app, ac) = offline("").await?;
        let other = Account::offline("work", 11);
        let date = "2026-12-27T18:00:00Z";
        let checked = "2026-12-28T00:00:00Z";
        for label in [&ac.label, &other.label] {
            app.mirror.upsert_chat(label, &json!({"id":23}))?;
            app.mirror
                .upsert_messages(label, &[json!({"chat_id":23,"id":5,"date_utc":date})])?;
        }
        app.mirror
            .upsert_messages(&other.label, &[json!({"chat_id":23,"id":9})])?;
        app.mirror.lock()?.execute(
            "UPDATE chats SET last_backfill_at=?,backfill_msg_id=5,history_complete=1
             WHERE account=? AND chat_id=23",
            params![checked, ac.label],
        )?;
        let args: Chats = serde_json::from_value(json!({
            "include":["coverage"],"account":"all","sync_to_db":false
        }))?;
        let mut cards = [json!({"id":23,"last_msg_id":5}), json!({"id":77})];
        attach(&app, &ac, &Chats::default(), &mut cards)?;
        assert!(cards[0].get("coverage").is_none());
        attach(&app, &ac, &args, &mut cards)?;
        assert_eq!(
            cards[0]["coverage"],
            json!({
                "history_complete":true, "oldest_synced_date_utc":date,
                "synced_messages_count":1, "last_backfill_at":checked
            })
        );
        assert_eq!(cards[1].get("coverage"), Some(&Value::Null));
        attach(&app, &other, &args, &mut cards)?;
        assert_eq!(cards[0]["coverage"]["synced_messages_count"], 2);
        assert_eq!(cards[0]["coverage"]["history_complete"], false);
        assert!(cards[0]["coverage"]["last_backfill_at"].is_null());

        let mut card = json!({"id":23,"last_msg_id":6});
        let one: Chats = serde_json::from_value(json!({
            "chat":23,"include":["coverage"],"sync_to_db":false
        }))?;
        attach(&app, &ac, &one, std::slice::from_mut(&mut card))?;
        assert_eq!(card["coverage"]["history_complete"], false);
        card["last_msg_id"] = json!(5);
        attach(&app, &ac, &one, std::slice::from_mut(&mut card))?;
        assert_eq!(card["coverage"]["history_complete"], true);
        Ok(())
    }

    #[tokio::test]
    async fn coverage_never_exposes_totals_for_topic_only_or_unseen_chats() -> Result<()> {
        let (_dir, app, ac) = offline("-1000000000081:7,-19,-20").await?;
        let args: Chats = serde_json::from_value(json!({"include":["coverage"]}))?;
        let mut cards = [
            json!({"id":-1000000000081_i64}),
            json!({"id":-19}),
            json!({"id":-20}),
        ];
        for card in &cards {
            save_card(&app, &ac, card, Instant::now())?;
        }
        app.mirror.upsert_messages(
            &ac.label,
            &[
                json!({"chat_id":-1000000000081_i64,"id":10,"topic_id":8}),
                json!({"chat_id":-20,"id":11}),
                json!({"chat_id":-20,"id":12,"is_deleted":true}),
            ],
        )?;
        attach(&app, &ac, &args, &mut cards)?;
        assert_eq!(cards[0].get("coverage"), Some(&Value::Null));
        assert_eq!(cards[1].get("coverage"), Some(&Value::Null));
        assert_eq!(cards[2]["coverage"]["synced_messages_count"], 1);
        assert_eq!(cards[2]["coverage"]["history_complete"], false);
        Ok(())
    }
}
