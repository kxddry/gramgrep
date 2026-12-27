use super::*;

const PIN_CHATS: usize = 8;
const RESERVED_ORDINARY: usize = 2;
const OLDER_PAGES: usize = 4;

#[derive(Default, Clone)]
pub(super) struct Coverage {
    newest: Option<i32>,
    pending: Option<i32>,
    complete: bool,
    retained_start: Option<i32>,
    last: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Window {
    First,
    Newer(i32),
    Older(i32),
}

impl Coverage {
    fn plan(&self, top: i32) -> Option<Window> {
        match self.newest {
            Some(id) if id == top => self.pending.map(Window::Older),
            Some(id) if id < top => Some(Window::Newer(id)),
            _ => Some(Window::First),
        }
    }

    fn advance(&self, window: Window, page: &Page, priority: bool) -> Self {
        let complete =
            !page.more && !page.expired && (!matches!(window, Window::Newer(_)) || self.complete);
        let pending = if page.expired || complete {
            None
        } else if matches!(window, Window::Newer(_)) && !page.more && self.pending.is_some() {
            self.pending
        } else if priority || !matches!(window, Window::First) {
            page.oldest
        } else {
            None
        };
        let newest = if matches!(window, Window::Older(_)) {
            self.newest
        } else {
            page.newest
        };
        Self {
            newest,
            pending,
            complete,
            retained_start: self
                .retained_start
                .filter(|_| !matches!(window, Window::First)),
            last: None,
        }
    }
}

struct Page {
    rows: Vec<Value>,
    more: bool,
    consistent: bool,
    expired: bool,
    newest: Option<i32>,
    oldest: Option<i32>,
    total: Option<i32>,
}

impl Pass<'_> {
    fn page(
        &self,
        target: &Target,
        result: e::messages::Messages,
        limit: i32,
        window: Option<Window>,
    ) -> Result<Page> {
        use e::messages::Messages as M;
        let (messages, users, chats, count, inexact, offset) = match result {
            M::Messages(m) => (m.messages, m.users, m.chats, None, false, None),
            M::Slice(m) => (
                m.messages,
                m.users,
                m.chats,
                Some(m.count),
                m.inexact,
                m.offset_id_offset,
            ),
            M::ChannelMessages(m) => (
                m.messages,
                m.users,
                m.chats,
                Some(m.count),
                m.inexact,
                m.offset_id_offset,
            ),
            _ => anyhow::bail!("DIALOG_STATE_UNAVAILABLE: missing message page"),
        };
        let senders = dialogs::entities(self.account, chats, users);
        let n = messages.len() as i32;
        let count_gap = count.is_some_and(|total| match (window, offset) {
            // With no offset we cannot tell how many of the total were
            // already visited. Verify the tail with one more request.
            (Some(Window::Older(_)), None) => n > 0 && total > n,
            _ => total.saturating_sub(offset.unwrap_or_default()) > n,
        });
        let expected_offset =
            offset.is_none_or(|o| o == 0 || (o > 0 && matches!(window, Some(Window::Older(_)))));
        let mut page = Page {
            rows: Vec::new(),
            more: count_gap || (n >= limit && (window.is_some() || count.is_none())),
            consistent: !inexact && expected_offset && count.is_none_or(|total| total >= n),
            total: count,
            newest: None,
            oldest: None,
            expired: false,
        };
        let mut seen = HashSet::new();
        let mut last_id = None;
        for m in messages {
            let id = m.id();
            let valid = match window {
                Some(Window::Older(before)) => id < before,
                Some(Window::Newer(after)) => id > after,
                _ => true,
            };
            if !valid || !seen.insert(id) || record::chat_id(&m) != Some(target.cid) || id <= 0 {
                page.consistent = false;
                continue;
            }
            if window.is_some() && last_id.is_some_and(|last| id >= last) {
                page.consistent = false;
            }
            last_id = Some(id);
            if date(&m).is_some_and(|d| i64::from(d) < self.cutoff) {
                page.expired = true;
                // Remember an expired top even if the dialog lacked a preview.
                // Its history needs no further work until the top changes.
                page.newest = Some(page.newest.unwrap_or(id).max(id));
                continue;
            }
            let Some(mut row) = self.sink.message(&target.chat, &m) else {
                page.consistent = false;
                continue;
            };
            if let Some((_, sender)) = row["sender_id"].as_i64().and_then(|id| senders.get(&id)) {
                row["sender_name"] = sender["title"].clone();
                row["sender_username"] = sender["username"].clone();
            }
            if window.is_none() {
                row["is_pinned"] = json!(true);
            }
            page.newest = Some(page.newest.unwrap_or(id).max(id));
            page.oldest = Some(page.oldest.unwrap_or(id).min(id));
            page.rows.push(row);
        }
        if matches!(window, Some(Window::First | Window::Newer(_))) && !seen.contains(&target.top) {
            page.consistent = false;
        }
        Ok(page)
    }

    async fn backfill(&self, t: &Target, previous: &Coverage, window: Window) -> Result<()> {
        let (after, before) = match window {
            Window::First => (0, 0),
            Window::Older(id) => (0, id),
            Window::Newer(id) => (id, 0),
        };
        let started = Started::now();
        let result = self
            .rpc(
                "sync_history",
                rpc::GetHistory {
                    peer: t.peer.into(),
                    offset_id: before,
                    offset_date: 0,
                    add_offset: 0,
                    limit: self.page_size,
                    max_id: before,
                    min_id: after,
                    hash: 0,
                },
            )
            .await?;
        let page = self.page(t, result, self.page_size, Some(window))?;
        let cid = t.cid;
        let next = previous.advance(window, &page, t.priority != Priority::Ordinary);
        let top = t.top;
        self.store(move |sink| sink.save_history(cid, top, &page, &next, started))
            .await
    }

    pub(super) async fn history(
        &self,
        targets: &[Target],
        coverage: &HashMap<i64, Coverage>,
    ) -> Result<()> {
        let empty = Coverage::default();
        let mut work: Vec<_> = targets
            .iter()
            .filter(|t| t.active(self.cutoff) && t.top > 0)
            .filter_map(|t| {
                let previous = coverage.get(&t.cid).unwrap_or(&empty);
                Some((t, previous, previous.plan(t.top)?))
            })
            .collect();
        work.sort_by_key(|(t, c, _)| (t.priority, &c.last));
        let (mut older, mut ordinary) = (0, 0);
        for (t, previous, window) in work {
            if matches!(window, Window::Older(_)) {
                if older >= OLDER_PAGES {
                    continue;
                }
                older += 1;
            }
            if t.priority == Priority::Ordinary {
                if ordinary >= self.ordinary {
                    break;
                }
                ordinary += 1;
            }
            if let Err(e) = self.backfill(t, previous, window).await {
                if e.is::<crate::rate::Limited>() {
                    break;
                }
                tracing::warn!("Incomplete history page");
            }
        }
        Ok(())
    }

    async fn pin_page(&self, target: &Target) -> Result<()> {
        let started = Started::now();
        let result = self
            .rpc(
                "sync_pins",
                rpc::Search {
                    peer: target.peer.into(),
                    q: String::new(),
                    from_id: None,
                    saved_peer_id: None,
                    saved_reaction: None,
                    top_msg_id: None,
                    filter: e::MessagesFilter::InputMessagesFilterPinned,
                    min_date: 0,
                    max_date: 0,
                    offset_id: 0,
                    add_offset: 0,
                    limit: PAGE,
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                },
            )
            .await?;
        let page = self.page(target, result, PAGE, None)?;
        let cid = target.cid;
        self.store(move |sink| sink.save_pins(cid, &page, started))
            .await
    }

    pub(super) async fn pins(&self, targets: &[Target], rotation: &mut Rotation) {
        for t in pin_targets(targets, rotation) {
            let result = self.pin_page(t).await;
            if result
                .as_ref()
                .is_err_and(|e| e.is::<crate::rate::Limited>())
            {
                break;
            }
            rotation.pins.insert(t.cid, Started::now());
            if result.is_err() {
                tracing::warn!("Pinned message refresh incomplete");
            }
        }
    }
}

fn pin_targets<'a>(targets: &'a [Target], rotation: &Rotation) -> Vec<&'a Target> {
    let mut sorted: Vec<_> = targets.iter().collect();
    sorted.sort_by_key(|t| (rotation.pins.get(&t.cid), t.priority));
    let (mut priority, ordinary): (Vec<_>, Vec<_>) = sorted
        .into_iter()
        .partition(|t| t.priority != Priority::Ordinary);
    priority.truncate(PIN_CHATS - ordinary.len().min(RESERVED_ORDINARY));
    priority.extend(ordinary.into_iter().take(PIN_CHATS - priority.len()));
    priority
}

impl Sink {
    fn save_pins(&self, cid: i64, page: &Page, started: Started) -> Result<()> {
        self.mirror.snapshot(&self.label, started, |tx, changes| {
            let accepted = Mirror::put_messages(tx, &self.label, &page.rows, changes, false)?;
            if accepted
                && page.consistent
                && !page.more
                && !page.expired
                && self.config.allows(cid, None)
                && !changes
                    .iter()
                    .any(|change| matches!(change, Change::Message(chat,_) if *chat==cid))
            {
                let ids: Vec<_> = page.rows.iter().map(|r| &r["id"]).collect();
                tx.execute(
                    "UPDATE messages SET is_pinned=0 WHERE account=? AND chat_id=? AND is_pinned=1
                    AND msg_id NOT IN (SELECT value FROM json_each(?))",
                    params![self.label, cid, json!(ids)],
                )?;
            }
            Ok(())
        })
    }

    fn save_history(
        &self,
        cid: i64,
        top: i32,
        page: &Page,
        next: &Coverage,
        started: Started,
    ) -> Result<()> {
        self.mirror.snapshot(&self.label, started, |tx, changes| {
            // A rejected peer, ambiguous count, intervening deletion or
            // topic-only read proves no coverage. Keep the previous cursor.
            let accepted = Mirror::put_messages(tx, &self.label, &page.rows, changes, false)?;
            let advance = accepted && page.consistent
                && self.config.allows(cid, None)
                && next.newest.is_some_and(|n| n >= top)
                && (!page.more || page.oldest.is_some() || page.expired);
            let now = Utc::now().to_rfc3339();
            if advance && tx.execute(
                    "UPDATE chats SET last_backfill_at=?3,backfill_msg_id=?4,backfill_before_id=?5,
                     history_complete=(?6 AND coalesce(last_msg_id,0)<=?4
                     AND (?8 IS NULL OR oldest_synced_msg_id<=?8)
                     AND NOT EXISTS(SELECT 1 FROM messages WHERE account=?1 AND chat_id=?2 AND msg_id>?4 AND is_deleted=0))
                     WHERE account=?1 AND chat_id=?2 AND (NOT ?6 OR synced_messages_count>=?7)",
                    params![self.label,cid,now,next.newest,next.pending,next.complete,
                        page.total.unwrap_or(0).max(1),next.retained_start]
                )? == 1 {
                return Ok(());
            }
            tx.execute(
                "UPDATE chats SET last_backfill_at=?,history_complete=0 WHERE account=? AND chat_id=?",
                params![now,self.label,cid]
            )?;
            Ok(())
        })
    }

    pub(super) fn coverage(&self, cards: &[Value]) -> Result<HashMap<i64, Coverage>> {
        let ids: Vec<_> = cards.iter().map(|card| &card["id"]).collect();
        let db = self.mirror.lock()?;
        let mut query = db.prepare(
            "SELECT chat_id,backfill_msg_id,backfill_before_id,history_complete,last_backfill_at,oldest_synced_msg_id
            FROM chats WHERE account=? AND last_backfill_at IS NOT NULL
            AND chat_id IN (SELECT value FROM json_each(?))",
        )?;
        let rows = query
            .query_map(params![self.label, json!(ids)], |r| {
                Ok((
                    r.get(0)?,
                    Coverage {
                        newest: r.get(1)?,
                        pending: r.get(2)?,
                        complete: r.get(3)?,
                        last: r.get(4)?,
                        retained_start: r.get(5)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn page(high: i32, low: i32, more: bool) -> Page {
        Page {
            consistent: true,
            newest: Some(high),
            oldest: Some(low),
            more,
            expired: false,
            rows: Vec::new(),
            total: None,
        }
    }

    #[test]
    fn restart_recovers_only_the_requested_chats_and_preserves_a_gap() -> Result<()> {
        let (dir, mut sink) = crate::sync::tests::fixture("")?;
        let card = json!({"id":101,"last_msg_id":20});
        sink.mirror.upsert_chat("a", &card)?;
        let mut batch = page(20, 19, true);
        batch.rows = vec![
            json!({"chat_id":101,"id":20}),
            json!({"chat_id":101,"id":19}),
        ];
        let initial = Coverage::default().advance(Window::First, &batch, true);
        sink.save_history(101, 20, &batch, &initial, Started::now())?;
        // A preview ahead of the history and a partial page cannot close the gap.
        sink.mirror
            .upsert_chat("a", &json!({"id":101,"last_msg_id":22}))?;
        let mut invalid = page(22, 21, false);
        invalid.consistent = false;
        sink.save_history(
            101,
            22,
            &invalid,
            &initial.advance(Window::Newer(20), &invalid, true),
            Started::now(),
        )?;
        drop(sink.mirror);
        sink.mirror = Mirror::open(dir.path())?;
        assert!(sink.coverage(&[json!({"id":102})])?.is_empty());
        let saved = sink.coverage(&[card])?;
        let progress = &saved[&101];
        assert_eq!(progress.plan(22), Some(Window::Newer(20)));
        assert_eq!(progress.pending, Some(19));
        assert!(!progress.complete);
        assert_eq!(sink.events.last_seq(), 0);
        Ok(())
    }

    #[test]
    fn outstanding_gap_survives_another_increment_then_stops_at_retention() {
        let mut c = Coverage::default();
        c = c.advance(c.plan(20).unwrap(), &page(20, 19, true), true);
        assert_eq!(c.plan(20), Some(Window::Older(19)));
        c = c.advance(c.plan(21).unwrap(), &page(21, 21, false), true);
        assert_eq!(c.plan(21), Some(Window::Older(19)));
        c = c.advance(
            c.plan(21).unwrap(),
            &Page {
                expired: true,
                ..page(18, 17, false)
            },
            true,
        );
        assert!(!c.complete);
        assert_eq!(c.plan(21), None);
    }

    #[test]
    fn full_increment_cannot_certify_history_until_gap_closes() {
        let c = Coverage::default().advance(Window::First, &page(20, 20, false), false);
        assert!(c.complete);
        assert_eq!(c.plan(20), None);
        let c = c.advance(c.plan(23).unwrap(), &page(23, 22, true), false);
        assert!(!c.complete);
        assert_eq!(c.plan(23), Some(Window::Older(22)));
        let c = c.advance(c.plan(23).unwrap(), &page(21, 20, false), false);
        assert!(c.complete);
        assert_eq!(c.newest, Some(23));
        assert_eq!(c.pending, None);
    }

    #[test]
    fn pinned_rotation_reserves_ordinary_slots() {
        let targets: Vec<_> = (1..=12)
            .map(|id| Target {
                cid: id,
                peer: PeerId::user(id).unwrap().to_ambient_ref(),
                chat: json!({}),
                top: 7,
                priority: if id > 8 {
                    Priority::Ordinary
                } else {
                    Priority::Pinned
                },
            })
            .collect();
        let mut rotation = Rotation::default();
        let batch = pin_targets(&targets, &rotation);
        assert_eq!(batch.len(), 8);
        assert_eq!(
            batch
                .iter()
                .filter(|t| t.priority == Priority::Ordinary)
                .count(),
            2
        );
        for t in batch {
            rotation.pins.insert(t.cid, Started::now());
        }
        let next = pin_targets(&targets, &rotation);
        for id in [7, 8, 11, 12] {
            assert!(next.iter().any(|t| t.cid == id));
        }
    }
    #[test]
    fn history_and_watermark_rollback_as_one_transaction() -> Result<()> {
        let (_dir, sink) = crate::sync::tests::fixture("")?;
        let card = json!({"id":101,"last_msg_id":20});
        sink.mirror.upsert_chat("a", &card)?;
        let mut batch = page(20, 19, false);
        batch.rows = vec![
            json!({"chat_id":101,"id":20,"text":"page"}),
            json!({"chat_id":101,"id":19}),
        ];
        let first = Coverage::default().advance(Window::First, &batch, true);
        sink.mirror.lock()?.execute_batch(
            "CREATE TRIGGER reject_progress BEFORE UPDATE OF backfill_msg_id ON chats
             BEGIN SELECT raise(ABORT,'rollback'); END;",
        )?;
        assert!(
            sink.save_history(101, 20, &batch, &first, Started::now())
                .is_err()
        );
        assert_eq!(
            sink.mirror.lock()?.query_row(
                "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'page'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        sink.mirror
            .lock()?
            .execute_batch("DROP TRIGGER reject_progress")?;
        let started = Started::now();
        sink.mirror.delete("a", 101, &[19])?;
        sink.save_history(101, 20, &batch, &first, started)?;
        let saved = sink.coverage(&[card])?;
        assert!(!saved[&101].complete);
        assert_eq!(saved[&101].plan(20), Some(Window::First));
        Ok(())
    }

    #[test]
    fn empty_tail_with_a_count_gap_keeps_the_older_cursor() -> Result<()> {
        let (_dir, sink) = crate::sync::tests::fixture("")?;
        let card = json!({"id":101,"last_msg_id":20});
        sink.mirror.upsert_chat("a", &card)?;
        let mut batch = page(20, 20, true);
        batch.rows.push(json!({"chat_id":101,"id":20}));
        let first = Coverage::default().advance(Window::First, &batch, true);
        sink.save_history(101, 20, &batch, &first, Started::now())?;
        let mut tail = page(0, 0, false);
        tail.newest = None;
        tail.oldest = None;
        tail.total = Some(2);
        let next = first.advance(Window::Older(20), &tail, true);
        sink.save_history(101, 20, &tail, &next, Started::now())?;
        let current = sink.coverage(&[card])?;
        assert_eq!(current[&101].plan(20), Some(Window::Older(20)));
        assert!(!current[&101].complete);
        Ok(())
    }

    #[test]
    fn retention_during_an_increment_cannot_recertify_expired_rows() -> Result<()> {
        let (_dir, sink) = crate::sync::tests::fixture("")?;
        let card = json!({"id":101,"last_msg_id":20});
        sink.mirror.upsert_chat("a", &card)?;
        let mut initial = page(20, 19, false);
        initial.rows = vec![
            json!({"chat_id":101,"id":20,"date_utc":"2099-01-01T00:00:00Z"}),
            json!({"chat_id":101,"id":19,"date_utc":"2000-01-01T00:00:00Z"}),
        ];
        sink.save_history(
            101,
            20,
            &initial,
            &Coverage::default().advance(Window::First, &initial, true),
            Started::now(),
        )?;
        let prior = sink.coverage(std::slice::from_ref(&card))?;
        assert!(prior[&101].complete);
        let started = Started::now();
        sink.mirror.prune(&sink.label, 1)?;
        let mut increment = page(21, 21, false);
        increment.rows = vec![json!({"chat_id":101,"id":21,"date_utc":"2099-01-02T00:00:00Z"})];
        let progress = prior[&101].advance(Window::Newer(20), &increment, true);
        sink.save_history(101, 21, &increment, &progress, started)?;
        let saved = sink.coverage(&[card])?;
        assert_eq!(saved[&101].newest, Some(21));
        assert!(!saved[&101].complete);
        Ok(())
    }

    #[test]
    fn a_pin_list_may_only_clear_flags_with_fresh_complete_evidence() -> Result<()> {
        let (_dir, sink) = crate::sync::tests::fixture("")?;
        sink.mirror
            .upsert_messages("a", &[json!({"chat_id":101,"id":1,"text":"keep"})])?;
        let pinned = || -> Result<bool> {
            Ok(sink.mirror.lock()?.query_row(
                "SELECT is_pinned FROM messages WHERE msg_id=1",
                [],
                |r| r.get(0),
            )?)
        };
        let mut empty = page(0, 0, false);
        let started = Started::now();
        sink.mirror.set_pinned("a", 101, &[1], true)?;
        sink.save_pins(101, &empty, started)?;
        assert!(pinned()?);
        empty.more = true;
        sink.save_pins(101, &empty, Started::now())?;
        assert!(pinned()?);
        empty.more = false;
        sink.save_pins(101, &empty, Started::now())?;
        assert!(!pinned()?);
        Ok(())
    }

    #[test]
    fn old_priority_dialogs_do_not_consume_history_quota() {
        let mut target = Target {
            cid: 101,
            peer: PeerId::user(101).unwrap().to_ambient_ref(),
            chat: json!({"last_msg_at":record::iso(90),"is_muted":true}),
            top: 7,
            priority: Priority::Watched,
        };
        assert!(!target.active(91));
        assert!(target.active(90));
        target.priority = Priority::Ordinary;
        assert!(!target.active(90));
    }
}
