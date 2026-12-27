use super::*;

struct Page {
    messages: Vec<e::Message>,
    users: Vec<e::User>,
    chats: Vec<e::Chat>,
    total: Option<usize>,
}

fn unpack(result: e::messages::Messages, scanned: usize) -> Result<Page> {
    use e::messages::Messages as M;
    let (messages, users, chats, total) = match result {
        M::Messages(p) => (p.messages, p.users, p.chats, None),
        M::Slice(p) => (p.messages, p.users, p.chats, Some(p.count.max(0) as usize)),
        M::ChannelMessages(p) => (p.messages, p.users, p.chats, Some(p.count.max(0) as usize)),
        M::NotModified(p) => {
            ensure!(
                p.count.max(0) as usize <= scanned,
                "DIALOG_STATE_UNAVAILABLE: Telegram omitted a nonempty message page"
            );
            (vec![], vec![], vec![], None)
        }
    };
    Ok(Page {
        messages,
        users,
        chats,
        total,
    })
}

fn filter(kind: &str) -> e::MessagesFilter {
    use e::MessagesFilter::*;
    match kind {
        "calls" => {
            InputMessagesFilterPhoneCalls(t::InputMessagesFilterPhoneCalls { missed: false })
        }
        "pinned" => InputMessagesFilterPinned,
        "photos" => InputMessagesFilterPhotos,
        "files" => InputMessagesFilterDocument,
        "voice" => InputMessagesFilterRoundVoice,
        "links" => InputMessagesFilterUrl,
        _ => InputMessagesFilterEmpty,
    }
}

impl Window {
    fn offsets(self, bound: i32, limit: i32) -> (i32, i32, i32) {
        if self.ascending {
            // Telegram walks backwards. Move one window towards newer messages,
            // then consume the returned page in reverse order.
            let date = self.from.map_or(0, |t| t.saturating_sub(1));
            let offset = if bound == 0 && date != 0 {
                0
            } else {
                bound.saturating_add(1)
            };
            (offset, date, -limit)
        } else {
            (bound, self.to.map_or(0, |t| t.saturating_add(1)), 0)
        }
    }
}

struct Unread {
    read: i32,
    count: i32,
    mark: bool,
}

impl Reader<'_> {
    async fn page(&mut self, w: Window, bound: i32, limit: i32) -> Result<e::messages::Messages> {
        use f::messages as rpc;
        let (offset_id, offset_date, add_offset) = w.offsets(bound, limit);
        let peer = self.peer.map(Into::into).unwrap_or(e::InputPeer::Empty);
        let min_id = w.after.unwrap_or_default();
        let max_id = w.before.unwrap_or_default();
        let top_msg_id = w.topic.filter(|t| *t != 1);
        let kind = self.args["kind"].as_str().unwrap_or("normal");
        let q = self.args["query"].as_str().unwrap_or_default();
        // Telegram ignores from_id for DMs, so we enforce it locally too.
        let from_id = self
            .from
            .filter(|_| self.peer.is_some_and(|p| p.id.kind() != PeerKind::User))
            .map(Into::into);
        let client = &self.account.client;
        if matches!(self.mode, Mode::Scheduled) {
            self.charge("history")?;
            return Ok(client
                .invoke(&rpc::GetScheduledHistory { peer, hash: 0 })
                .await?);
        }
        let (saved_peer_id, saved_reaction) = match &self.mode {
            Mode::Saved { source, tag } => (source.map(Into::into), tag.clone().map(|t| vec![t])),
            _ => (None, None),
        };
        if !q.is_empty() || kind != "normal" || from_id.is_some() || saved_reaction.is_some() {
            self.charge("search")?;
            // Search has min_date but no offset_date, so even a date-only
            // ascending query needs an explicit start-of-history offset.
            let offset_id = if w.ascending {
                offset_id.max(1)
            } else {
                offset_id
            };
            let req = rpc::Search {
                peer: if matches!(self.mode, Mode::Calls) {
                    e::InputPeer::Empty
                } else {
                    peer
                },
                q: q.to_owned(),
                from_id,
                saved_peer_id,
                saved_reaction,
                top_msg_id,
                filter: filter(kind),
                min_date: w.from.map_or(0, |t| t.saturating_sub(1).max(0)),
                max_date: w.to.map_or(0, |t| t.saturating_add(1)),
                offset_id,
                add_offset,
                limit,
                max_id,
                min_id,
                hash: 0,
            };
            return Ok(client.invoke(&req).await?);
        }
        self.charge("history")?;
        if let Some(source) = saved_peer_id {
            return Ok(client
                .invoke(&rpc::GetSavedHistory {
                    parent_peer: None,
                    peer: source,
                    offset_id,
                    offset_date,
                    add_offset,
                    limit,
                    max_id,
                    min_id,
                    hash: 0,
                })
                .await?);
        }
        let thread = match self.mode {
            Mode::Comments(id) => Some(id),
            _ => top_msg_id,
        };
        if let Some(msg_id) = thread {
            return Ok(client
                .invoke(&rpc::GetReplies {
                    peer,
                    msg_id,
                    offset_id,
                    offset_date,
                    add_offset,
                    limit,
                    max_id,
                    min_id,
                    hash: 0,
                })
                .await?);
        }
        Ok(client
            .invoke(&rpc::GetHistory {
                peer,
                offset_id,
                offset_date,
                add_offset,
                limit,
                max_id: 0,
                min_id: 0,
                hash: 0,
            })
            .await?)
    }

    async fn scan(&mut self, w: Window) -> Result<Vec<Value>> {
        let special = self.mode.special();
        let scheduled = matches!(self.mode, Mode::Scheduled);
        let sparse = w.topic == Some(1)
            || self.from.is_some()
            || self
                .peer
                .is_some_and(|p| !self.app.config.allows(cid(p), None))
            || matches!(self.mode, Mode::Calls)
                && (self.peer.is_some() || self.app.config.restricted());
        let cap = if special {
            MAX_SPECIAL_PAGES * PAGE
        } else if w.topic == Some(1) {
            (8 * w.limit).max(2 * PAGE)
        } else {
            (4 * w.limit).max(PAGE)
        };
        let mut bound = if w.ascending { w.after } else { w.before }.unwrap_or_default();
        let mut scanned = 0;
        let mut rows = vec![];
        let mut more = false;
        let mut overflow = false;
        let mut pages = 0;
        while scanned < cap && w.limit > 0 && (rows.len() < w.limit || self.app.config.restricted())
        {
            if w.ascending && bound == i32::MAX {
                more = false;
                break;
            }
            let size = if sparse {
                PAGE
            } else {
                (w.limit - rows.len() + 1).min(PAGE)
            }
            .min(cap - scanned);
            let mut page = unpack(self.page(w, bound, size as i32).await?, scanned)?;
            pages += 1;
            self.entities(page.chats, page.users).await?;
            if page.messages.is_empty() {
                more = false;
                break;
            }
            if scheduled {
                // Scheduled IDs belong to a separate namespace and edited
                // send dates need not be monotone in ID order.
                page.messages.sort_by_key(|m| std::cmp::Reverse(m.id()));
            }
            if w.ascending {
                page.messages.reverse();
            }
            let mut next = bound;
            let mut hit_bound = false;
            for m in &page.messages {
                self.scanned += 1;
                scanned += 1;
                if !matches!(self.mode, Mode::Calls)
                    && record::chat_id(m).is_some_and(|id| Some(id) != self.peer.map(cid))
                {
                    continue;
                }
                let mid = m.id();
                if mid <= 0
                    || (bound != 0
                        && if w.ascending {
                            mid <= bound
                        } else {
                            mid >= bound
                        })
                {
                    continue;
                }
                if w.ascending || next == 0 {
                    next = next.max(mid);
                } else {
                    next = next.min(mid);
                }
                if !scheduled
                    && (if w.ascending {
                        w.before.is_some_and(|v| mid >= v)
                            || sent_at(m).zip(w.to).is_some_and(|(date, end)| date > end)
                    } else {
                        mid <= w.after.unwrap_or_default()
                            || sent_at(m)
                                .zip(w.from)
                                .is_some_and(|(date, start)| date < start)
                    })
                {
                    hit_bound = true;
                    break;
                }
                if let Some(row) = self.serialize(m, w) {
                    if rows.len() == w.limit {
                        overflow = true;
                        break;
                    }
                    rows.push(row);
                }
            }
            more = overflow
                || !scheduled
                    && !hit_bound
                    && next != bound
                    && (w.ascending || next > 1)
                    && page.total.is_some_and(|count| scanned < count);
            bound = next;
            if !more || overflow || scheduled || (special && pages >= MAX_SPECIAL_PAGES) {
                break;
            }
        }
        self.continuation(&rows, more, overflow, bound);
        Ok(rows)
    }

    pub(super) fn continuation(&mut self, rows: &[Value], more: bool, overflow: bool, bound: i32) {
        // A server-side count includes hidden peers and topics. Under a
        // policy only an additional verified row proves another page exists.
        if !more || (self.app.config.restricted() && !overflow) {
            return;
        }
        self.truncated = true;
        if self.mode.special() {
            if let Some(row) = rows.last() {
                self.meta["next_before_id"] = row["id"].clone();
            } else if !self.app.config.restricted() {
                self.meta["next_before_id"] = json!(bound);
            }
        }
    }

    pub(super) async fn ids(&mut self, values: &[Value], w: Window) -> Result<Vec<Value>> {
        let peer = self.peer.context("INVALID_ARGUMENT: chat required")?;
        let ids = values
            .iter()
            .map(|v| id(v, false)?.context("INVALID_ARGUMENT: missing message ID"))
            .collect::<Result<Vec<_>>>()?;
        let mut out = vec![];
        let cap = if self.args["chats"].is_array() || self.args["after_map"].is_object() {
            DEFAULT_LIMIT
        } else {
            MAX_LIMIT
        };
        self.truncated = ids.len() > cap;
        for chunk in ids[..ids.len().min(cap)].chunks(PAGE) {
            self.charge("history")?;
            if matches!(self.mode, Mode::Scheduled) {
                let result = self
                    .account
                    .client
                    .invoke(&f::messages::GetScheduledMessages {
                        peer: peer.into(),
                        id: chunk.to_vec(),
                    })
                    .await?;
                let page = unpack(result, 0)?;
                self.entities(page.chats, page.users).await?;
                self.scanned += page.messages.len();
                let mut messages: HashMap<_, _> = page
                    .messages
                    .iter()
                    .filter(|m| record::chat_id(m) == Some(cid(peer)))
                    .map(|m| (m.id(), m))
                    .collect();
                for wanted in chunk {
                    if let Some(row) = messages.remove(wanted).and_then(|m| self.serialize(m, w)) {
                        out.push(row);
                    }
                }
                continue;
            }
            let messages = self.account.client.get_messages_by_id(peer, chunk).await?;
            for (&wanted, m) in chunk.iter().zip(messages) {
                let Some(m) = m else { continue };
                if m.id() != wanted || record::chat_id(&m.raw) != Some(cid(peer)) {
                    continue;
                }
                self.scanned += 1;
                if let Some(p) = m.peer() {
                    self.remember(p.clone());
                }
                if let Some(p) = m.sender() {
                    self.remember(p.clone());
                }
                if let Some(row) = self.serialize(&m.raw, w) {
                    out.push(row);
                }
            }
        }
        Ok(out)
    }

    pub(super) async fn context(&mut self, center: i32, mut w: Window) -> Result<Vec<Value>> {
        let peer = self.peer.context("INVALID_ARGUMENT: chat required")?;
        w.limit = self.args["context_size"]
            .as_i64()
            .unwrap_or(5)
            .clamp(0, MAX_CONTEXT as i64) as usize;
        if matches!(self.mode, Mode::Scheduled) {
            let page = unpack(self.page(w, 0, PAGE as i32).await?, 0)?;
            self.scanned += page.messages.len();
            self.entities(page.chats, page.users).await?;
            return self.scheduled_context(center, w, &page.messages);
        }
        let m = session::verified(self.app, self.account, peer, center, w.topic).await?;
        self.scanned += 1;
        if let Some(p) = m.peer() {
            self.remember(p.clone());
        }
        if let Some(p) = m.sender() {
            self.remember(p.clone());
        }
        w.topic = record::topic_in(
            &m.raw,
            self.peers
                .get(&cid(peer))
                .is_some_and(|c| c["is_forum"] == true),
        );
        let Some(center_row) = self.serialize(&m.raw, w) else {
            return Ok(vec![]);
        };
        let mut rows = vec![center_row];
        if w.limit > 0 {
            let mut prior = self
                .scan(Window {
                    before: Some(center),
                    ascending: false,
                    ..w
                })
                .await?;
            prior.reverse();
            prior.append(&mut rows);
            prior.append(
                &mut self
                    .scan(Window {
                        after: Some(center),
                        ascending: true,
                        ..w
                    })
                    .await?,
            );
            rows = prior;
        }
        Ok(rows)
    }

    pub(super) fn scheduled_context(
        &self,
        center: i32,
        mut w: Window,
        messages: &[e::Message],
    ) -> Result<Vec<Value>> {
        let target = messages
            .iter()
            .find(|m| m.id() == center && record::chat_id(m) == self.peer.map(cid))
            .context("MESSAGE_NOT_FOUND: scheduled message unavailable")?;
        let Some(center_row) = self.serialize(target, w) else {
            return Ok(vec![]);
        };
        w.topic = center_row["topic_id"].as_i64().map(|n| n as i32);
        let mut rows = messages
            .iter()
            .filter_map(|m| self.serialize(m, w))
            .collect::<Vec<_>>();
        rows.sort_by_key(|row| row["id"].as_i64());
        let index = rows.partition_point(|row| row["id"].as_i64() < Some(i64::from(center)));
        let end = (index + w.limit + 1).min(rows.len());
        Ok(rows.drain(index.saturating_sub(w.limit)..end).collect())
    }

    async fn unread(&mut self, topic: Option<i32>) -> Result<Option<Unread>> {
        let peer = self.peer.context("INVALID_ARGUMENT: chat required")?;
        let target = cid(peer);
        if let Some(tid) = topic {
            self.charge("topics")?;
            let e::messages::ForumTopics::Topics(page) = self
                .account
                .client
                .invoke(&f::messages::GetForumTopicsById {
                    peer: peer.into(),
                    topics: vec![tid],
                })
                .await?;
            self.entities(page.chats, page.users).await?;
            // Never substitute the dialog's read position for a missing topic.
            return Ok(page.topics.into_iter().find_map(|topic| match topic {
                e::ForumTopic::Topic(t)
                    if !t.short && t.id == tid && record::signed(&t.peer) == target =>
                {
                    Some(Unread {
                        read: t.read_inbox_max_id,
                        count: t.unread_count,
                        mark: false,
                    })
                }
                _ => None,
            }));
        }
        if !self.app.config.allows(target, None) {
            return Ok(None);
        }
        self.charge("peer_dialogs")?;
        let e::messages::PeerDialogs::Dialogs(page) = self
            .account
            .client
            .invoke(&f::messages::GetPeerDialogs {
                peers: vec![t::InputDialogPeer { peer: peer.into() }.into()],
            })
            .await?;
        self.entities(page.chats, page.users).await?;
        Ok(page.dialogs.into_iter().find_map(|dialog| match dialog {
            e::Dialog::Dialog(d) if record::signed(&d.peer) == target => Some(Unread {
                read: d.read_inbox_max_id,
                count: d.unread_count,
                mark: d.unread_mark,
            }),
            _ => None,
        }))
    }

    pub(super) async fn history(&mut self, mut w: Window) -> Result<Vec<Value>> {
        let initial = w;
        let mut fallback = false;
        if self.args["unread_only"] == true {
            if let Some(u) = self.unread(w.topic).await? {
                self.meta["read_inbox_max_id"] = json!(u.read);
                if u.mark {
                    self.meta["unread_mark"] = json!(true);
                }
                if u.mark && u.count == 0 {
                    self.meta["unread_mark_fallback"] = json!(true);
                } else if u.count == 0 {
                    w.limit = 0;
                } else if u.read > 0 {
                    w.after = w.after.max(Some(u.read));
                    w.ascending = self.args["reverse"].as_bool().unwrap_or(w.before.is_none());
                    fallback = u.mark && initial.after.is_none();
                } else {
                    w.limit = w.limit.min(u.count.max(0) as usize);
                }
            } else {
                self.meta["unread_state_unavailable"] = json!(true);
                self.truncated = true;
                w.limit = 0;
            }
        }
        let mut rows = self.scan(w).await?;
        if rows.is_empty() && fallback {
            self.meta["unread_mark_fallback"] = json!(true);
            w = initial;
            rows = self.scan(w).await?;
        }
        self.meta["order"] = json!(if w.ascending { "asc" } else { "desc" });
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn omitted_pages_and_search_filters() {
        let omitted =
            |count| e::messages::Messages::NotModified(t::messages::MessagesNotModified { count });
        assert!(unpack(omitted(0), 0).unwrap().messages.is_empty());
        assert!(unpack(omitted(5), 4).is_err());
        assert!(unpack(omitted(5), 5).is_ok());
        assert!(matches!(
            filter("calls"),
            e::MessagesFilter::InputMessagesFilterPhoneCalls(_)
        ));
        assert_eq!(
            filter("voice"),
            e::MessagesFilter::InputMessagesFilterRoundVoice
        );
        assert_eq!(filter("links"), e::MessagesFilter::InputMessagesFilterUrl);
    }

    #[test]
    fn offsets_move_past_last_returned_id() {
        let w = Window::parse(&json!({"after_id":100})).unwrap();
        assert_eq!(w.offsets(100, 31), (101, 0, -31));
        let w = Window::parse(&json!({"before_id":100})).unwrap();
        assert_eq!(w.offsets(100, 31), (100, 0, 0));
    }
}
