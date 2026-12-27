use super::*;

const PIN_CHATS: usize = 8;
const RESERVED_ORDINARY: usize = 2;
const OLDER_PAGES: usize = 4;

#[derive(Default, Clone)]
pub(super) struct Coverage {
    newest: Option<i32>,
    pending: Option<i32>,
    complete: bool,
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
            M::NotModified(m) if m.count == 0 => {
                (Vec::new(), Vec::new(), Vec::new(), None, false, None)
            }
            _ => anyhow::bail!("DIALOG_STATE_UNAVAILABLE: missing message page"),
        };
        let senders = dialogs::entities(self.account, chats, users);
        let n = messages.len() as i32;
        let count_gap = count.is_some_and(|total| match (window, offset) {
            (Some(Window::Older(_)), None) => false,
            _ => total.saturating_sub(offset.unwrap_or_default()) > n,
        });
        let mut page = Page {
            rows: Vec::new(),
            more: count_gap || (window.is_some() && n >= limit),
            consistent: !inexact,
            newest: None,
            oldest: None,
            expired: false,
        };
        let mut seen = HashSet::new();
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
            if date(&m).is_some_and(|d| i64::from(d) < self.cutoff) {
                page.expired = true;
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
            .filter(|t| t.active() && t.top > 0)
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
        self.store(move |sink| {
            sink.mirror
                .upsert_snapshot(&sink.label, &page.rows, started)?;
            if page.consistent && !page.more && !page.expired && sink.config.allows(cid, None) {
                let ids: Vec<_> = page.rows.iter().map(|r| &r["id"]).collect();
                sink.mirror.lock()?.execute(
                    "UPDATE messages SET is_pinned=0 WHERE account=? AND chat_id=? AND is_pinned=1
                    AND msg_id NOT IN (SELECT value FROM json_each(?))",
                    params![sink.label, cid, json!(ids)],
                )?;
            }
            Ok(())
        })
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
    fn save_history(
        &self,
        cid: i64,
        top: i32,
        page: &Page,
        next: &Coverage,
        started: Started,
    ) -> Result<()> {
        // A crash between these writes can only cause a page to be re-read.
        // A rejected peer, ambiguous count or topic-only read proves no coverage.
        self.mirror
            .upsert_snapshot(&self.label, &page.rows, started)?;
        let db = self.mirror.lock()?;
        if page.consistent
            && self.config.allows(cid, None)
            && next.newest.is_some_and(|n| n >= top)
            && (!page.more || page.oldest.is_some() || page.expired)
        {
            db.execute(
                "UPDATE chats SET last_backfill_at=?3,backfill_msg_id=?4,backfill_before_id=?5,
                 history_complete=(?6 AND coalesce(last_msg_id,0)<=?4) WHERE account=?1 AND chat_id=?2",
                params![self.label,cid,Utc::now().to_rfc3339(),next.newest,next.pending,next.complete]
            )?;
        } else {
            db.execute(
                "UPDATE chats SET last_backfill_at=?,history_complete=0 WHERE account=? AND chat_id=?",
                params![Utc::now().to_rfc3339(),self.label,cid]
            )?;
        }
        Ok(())
    }

    pub(super) fn coverage(&self, cards: &[Value]) -> Result<HashMap<i64, Coverage>> {
        let ids: Vec<_> = cards.iter().map(|card| &card["id"]).collect();
        let db = self.mirror.lock()?;
        let mut query = db.prepare(
            "SELECT chat_id,backfill_msg_id,backfill_before_id,history_complete,last_backfill_at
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
}
