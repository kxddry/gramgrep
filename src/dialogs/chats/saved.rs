use super::*;

enum Step {
    End,
    Continue,
    VisibleNext,
}

pub(super) async fn saved(
    app: &App,
    ac: &Account,
    c: &mut Value,
    pos: &mut Position,
    max: usize,
) -> Result<bool> {
    let mut rows = vec![];
    let mut more = false;
    for _ in 0..10 {
        app.charge(&ac.label, "peer_dialogs", None)?;
        let result = ac
            .client
            .invoke(&f::messages::GetSavedDialogs {
                exclude_pinned: pos.seen > 0 && !pos.pinned,
                parent_peer: None,
                offset_date: pos.date,
                offset_id: pos.id,
                offset_peer: pos.peer.clone(),
                limit: 100,
                hash: 0,
            })
            .await?;
        match consume(app, ac, pos, &mut rows, max, result).await? {
            Step::End => break,
            Step::VisibleNext => {
                more = true;
                break;
            }
            Step::Continue if !app.config.restricted() => {
                more = true;
                break;
            }
            // Only offer a restricted continuation after finding another
            // allowed source. Advance privately over any number of hidden pins.
            Step::Continue => {}
        }
    }
    c["saved_dialogs"] = Value::Array(rows);
    Ok(more)
}

async fn consume(
    app: &App,
    ac: &Account,
    pos: &mut Position,
    rows: &mut Vec<Value>,
    max: usize,
    result: e::messages::SavedDialogs,
) -> Result<Step> {
    use e::messages::SavedDialogs as S;
    let (dialogs, messages, chats, users, total) = match result {
        S::Dialogs(x) => (x.dialogs, x.messages, x.chats, x.users, None),
        S::Slice(x) => (
            x.dialogs,
            x.messages,
            x.chats,
            x.users,
            Some(pos.page_total(x.count)),
        ),
        S::NotModified(x) => {
            ensure!(
                x.count.max(0) as usize <= pos.seen,
                "DIALOG_STATE_UNAVAILABLE: missing saved dialogs"
            );
            return Ok(Step::End);
        }
    };
    let peers = live_entities(app, ac, chats, users).await?;
    let before = pos.seen;
    let mut after = pos.after.take();
    for d in dialogs {
        let e::SavedDialog::Dialog(d) = d else {
            bail!("DIALOG_STATE_UNAVAILABLE: unexpected saved dialog type");
        };
        let cid = pid(&d.peer);
        if let Some((anchor, _)) = after {
            if anchor == cid && d.pinned {
                after = None;
            }
            continue;
        }
        let allowed = app.config.allows(cid, None);
        if allowed && rows.len() == max {
            if !d.pinned {
                pos.pinned = false;
                pos.after = None;
            }
            return Ok(Step::VisibleNext);
        }
        let (p, base) = peers
            .get(&cid)
            .context("DIALOG_STATE_UNAVAILABLE: missing saved peer")?;
        let date = messages
            .iter()
            .filter_map(parts)
            .find(|&(n, m, _)| n == ac.user_id && m == d.top_message)
            .map_or(0, |t| t.2);
        ensure!(
            pos.id != d.top_message || pos.peer != (*p).into(),
            "INVALID_CURSOR: repeated saved dialog page"
        );
        advance(pos, *p, d.top_message, date, d.pinned);
        if allowed {
            rows.push(json!({"peer_id":cid,"title":base["title"],"top_message":d.top_message,"pinned":d.pinned}));
        }
    }
    ensure!(after.is_none(), "INVALID_CURSOR: saved dialogs changed");
    pos.pinned = false;
    pos.after = None;
    if total.is_some_and(|n| n > pos.seen) {
        ensure!(
            pos.seen > before,
            "DIALOG_STATE_UNAVAILABLE: missing saved dialogs"
        );
        Ok(Step::Continue)
    } else {
        Ok(Step::End)
    }
}

pub(super) async fn tags(ac: &Account, c: &mut Value) -> Result<()> {
    let tags = match ac
        .client
        .invoke(&f::messages::GetSavedReactionTags {
            peer: None,
            hash: 0,
        })
        .await?
    {
        e::messages::SavedReactionTags::NotModified => vec![],
        e::messages::SavedReactionTags::Tags(x) => x.tags,
    };
    c["saved_tags"] = Value::Array(tags.into_iter().map(|e::SavedReactionTag::Tag(x)| {
        json!({"reaction":record::reaction(&x.reaction),"title":x.title.map(|v|record::name(&v)),"count":x.count})
    }).collect());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::tests::fixture;
    use grammers_client::tl::{Deserializable, Serializable};

    fn page(ids: &[i64], count: i32) -> e::messages::SavedDialogs {
        let mut users = vec![];
        let mut dialogs = vec![];
        let mut messages = vec![];
        for &uid in ids {
            let bytes = [0u32.to_bytes(), 0u32.to_bytes(), uid.to_bytes()].concat();
            let mut u = t::User::from_bytes(&bytes).unwrap();
            u.access_hash = Some(8321200);
            u.first_name = Some(format!("source{uid}"));
            users.push(u.into());
            let top_message = 100 + uid as i32;
            let peer = t::PeerUser { user_id: uid }.into();
            let mut m = fixture(t::PeerUser { user_id: 10 }.into(), top_message);
            m.saved_peer_id = Some(peer);
            m.date = 4000 + top_message;
            messages.push(m.into());
            dialogs.push(
                t::SavedDialog {
                    peer: t::PeerUser { user_id: uid }.into(),
                    pinned: uid <= 22,
                    top_message,
                }
                .into(),
            );
        }
        t::messages::SavedDialogsSlice {
            count,
            dialogs,
            messages,
            chats: vec![],
            users,
        }
        .into()
    }

    #[tokio::test]
    async fn hidden_sources_advance_privately_across_pin_and_page_boundaries() -> Result<()> {
        let (_dir, app, ac) = crate::dialogs::tests::offline("10,21,22,23,25,27").await?;
        let mut pos = Position::default();
        let mut rows = vec![];
        for expected in [21, 22] {
            let step = consume(&app, &ac, &mut pos, &mut rows, 1, page(&[21, 22, 23], 7)).await?;
            assert!(matches!(step, Step::VisibleNext));
            assert_eq!(rows.remove(0)["peer_id"], expected);
            assert_eq!(pos.pinned, expected == 21);
            assert_eq!(pos.date, 0);
        }
        let step = consume(&app, &ac, &mut pos, &mut rows, 1, page(&[23, 24], 5)).await?;
        assert!(matches!(step, Step::Continue));
        assert_eq!((pos.id, pos.date, pos.seen), (124, 4124, 4));
        assert_eq!(input_id(&pos.peer, ac.user_id), Some(24));
        let step = consume(&app, &ac, &mut pos, &mut rows, 1, page(&[25, 26], 5)).await?;
        assert!(matches!(step, Step::VisibleNext));
        assert_eq!(rows.remove(0)["peer_id"], 23);
        assert!(matches!(
            consume(&app, &ac, &mut pos, &mut rows, 2, page(&[25, 26], 5)).await?,
            Step::Continue
        ));
        assert!(matches!(
            consume(&app, &ac, &mut pos, &mut rows, 2, page(&[27], 5)).await?,
            Step::End
        ));
        assert_eq!(
            rows.iter()
                .map(|r| r["peer_id"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [25, 27]
        );
        assert!(!json!(rows).to_string().contains("8321200"));
        Ok(())
    }

    #[tokio::test]
    async fn missing_source_pages_are_empty_only_after_reported_count() -> Result<()> {
        let (_dir, app, ac) = crate::dialogs::tests::offline("10,21").await?;
        let omitted = |count| t::messages::SavedDialogsNotModified { count }.into();
        let mut pos = Position::default();
        let mut rows = vec![];
        assert!(
            consume(&app, &ac, &mut pos, &mut rows, 1, omitted(2))
                .await
                .is_err()
        );
        assert!(
            consume(&app, &ac, &mut pos, &mut rows, 1, page(&[], 2))
                .await
                .is_err()
        );
        pos.seen = 2;
        assert!(matches!(
            consume(&app, &ac, &mut pos, &mut rows, 1, omitted(2)).await?,
            Step::End
        ));
        assert!(rows.is_empty());
        Ok(())
    }
}
