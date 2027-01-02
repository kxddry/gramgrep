//! Queue IDs never enter the live message fetch, delete or mirror paths.
use super::*;
use e::messages::Messages;

#[cfg(test)]
mod tests;

struct Entry<'a> {
    account: &'a Account,
    action: Action,
    target: Target,
    scheduled_id: i32,
}

pub(super) async fn run(app: &App, account: &Account, args: &MessageAction) -> Result<Output> {
    let scheduled_id = id(args
        .scheduled_id
        .context("INVALID_ARGUMENT: scheduled_id required")?)?;
    ensure!(
        args.account.as_deref() == Some(&account.label),
        "INVALID_ARGUMENT: specify the account that owns this queue"
    );
    if args.action == Action::SendScheduledNow {
        grant(app, "send")?;
    }
    let target = Target::resolve(app, account, &args.chat, optional_id(args.topic_id)?).await?;
    let entry = Entry {
        account,
        action: args.action,
        target,
        scheduled_id,
    };
    app.charge(&account.label, "history", Some(target.cid))?;
    let queued = account
        .client
        .invoke(&rpc::GetScheduledMessages {
            peer: target.peer.into(),
            id: vec![scheduled_id],
        })
        .await
        .map_err(|err| entry.unknown(err.into()))?;
    entry
        .change(app, queued, async {
            let peer = target.peer.into();
            let id = vec![scheduled_id];
            match args.action {
                Action::SendScheduledNow => {
                    account
                        .client
                        .invoke(&rpc::SendScheduledMessages { peer, id })
                        .await
                }
                Action::CancelScheduled => {
                    account
                        .client
                        .invoke(&rpc::DeleteScheduledMessages { peer, id })
                        .await
                }
                _ => unreachable!(),
            }
        })
        .await
}

impl Entry<'_> {
    fn identity(&self) -> Value {
        json!({"account":self.account.label,"action":self.action,"chat_id":self.target.cid,
            "topic_id":self.target.topic,"scheduled_id":self.scheduled_id})
    }

    fn unknown(&self, error: anyhow::Error) -> anyhow::Error {
        let mut detail = self.identity();
        detail["delivery"] = json!("unknown");
        detail["delivery_state"] = json!("unknown");
        with_detail(error, detail)
    }

    fn unconfirmed(&self) -> anyhow::Error {
        let code = if self.action == Action::SendScheduledNow {
            "SEND_UNCONFIRMED"
        } else {
            "WRITE_UNCONFIRMED"
        };
        self.unknown(anyhow::anyhow!(
            "{code}: check the scheduled queue and live history. Do not send a new copy"
        ))
    }

    fn verify(&mut self, app: &App, page: Messages) -> Result<()> {
        let (rows, chats) = match page {
            Messages::Messages(p) => (p.messages, p.chats),
            Messages::Slice(p) => (p.messages, p.chats),
            Messages::ChannelMessages(p) => (p.messages, p.chats),
            Messages::NotModified(_) => (vec![], vec![]),
        };
        let [row @ e::Message::Message(m)] = rows.as_slice() else {
            return Err(self.unknown(anyhow::anyhow!(
                "SCHEDULED_MESSAGE_UNAVAILABLE: no unique queue entry. Check live history before taking further action"
            )));
        };
        ensure!(
            m.id == self.scheduled_id && PeerId::from(&m.peer_id) == self.target.peer.id,
            "PEER_MISMATCH: unexpected scheduled message"
        );
        let forum = self.target.topic.is_some() || chats.iter().any(|chat| {
            matches!(chat, e::Chat::Channel(c) if c.forum && PeerId::channel(c.id) == Some(self.target.peer.id))
        });
        let topic = record::topic_in(row, forum);
        ensure!(
            self.target.topic.is_none() || self.target.topic == topic,
            "TOPIC_ACCESS_DENIED: scheduled message belongs to another topic"
        );
        app.config.require(self.target.cid, topic)?;
        self.target.topic = topic;
        Ok(())
    }

    async fn change(
        mut self,
        app: &App,
        queued: Messages,
        invoke: impl Future<Output = std::result::Result<e::Updates, InvocationError>>,
    ) -> Result<Output> {
        self.verify(app, queued)?;
        Mutation {
            app,
            account: self.account,
            operation: Operation::Message(self.action),
            cid: Some(self.target.cid),
        }
        .begin()?;
        crate::audit::on_dispatch_timeout(self.unconfirmed());
        let result = invoke.await.map_err(|err| {
            let error = if self.action == Action::SendScheduledNow {
                delivery::send_error(err)
            } else {
                delivery::write_error(err)
            };
            self.unknown(error)
        })?;
        self.confirm(&result)
    }

    fn publication(&self, result: &e::Updates) -> Result<Option<i32>> {
        // Telegram pairs the scheduled and live IDs by vector index. A new
        // message with the same text or number alone cannot confirm a send.
        let mut matches = updates(result)
            .iter()
            .filter_map(|u| match u {
                e::Update::DeleteScheduledMessages(d)
                    if PeerId::from(&d.peer) == self.target.peer.id =>
                {
                    Some(d)
                }
                _ => None,
            })
            .flat_map(|d| {
                d.messages
                    .iter()
                    .enumerate()
                    .filter(|(_, id)| **id == self.scheduled_id)
                    .map(move |(i, _)| (d, i))
            });
        let (removed, index) = matches.next().ok_or_else(|| self.unconfirmed())?;
        if matches.next().is_some() {
            return Err(self.unconfirmed());
        }
        let Some(sent) = &removed.sent_messages else {
            return Ok(None);
        };
        if sent.len() != removed.messages.len() {
            return Err(self.unconfirmed());
        }
        let mid = sent[index];
        if mid <= 0 || sent.iter().filter(|&&id| id == mid).count() != 1 {
            return Err(self.unconfirmed());
        }
        Ok(Some(mid))
    }

    fn confirm(&self, result: &e::Updates) -> Result<Output> {
        let published = self.publication(result)?;
        for update in updates(result) {
            let raw = match update {
                e::Update::NewMessage(m) => &m.message,
                e::Update::NewChannelMessage(m) => &m.message,
                _ => continue,
            };
            let e::Message::Message(m) = raw else {
                continue;
            };
            let same_peer = PeerId::from(&m.peer_id) == self.target.peer.id;
            // A simultaneous publication without the queue-to-live mapping
            // is not enough evidence for either state.
            if published.is_none() && same_peer && m.from_scheduled {
                return Err(self.unconfirmed());
            }
            if published == Some(m.id)
                && (!same_peer
                    || !m.from_scheduled
                    || self
                        .target
                        .topic
                        .is_some_and(|tid| record::topic_in(raw, true) != Some(tid)))
            {
                return Err(self.unconfirmed());
            }
        }
        let mut data = self.identity();
        if let Some(mid) = published {
            data["message_id"] = json!(mid);
            data["delivery_state"] = json!("sent");
            if self.action == Action::CancelScheduled {
                data["warning"] =
                    json!("Telegram sent this message before cancellation. Do not resend.");
            }
        } else if self.action == Action::CancelScheduled {
            data["delivery_state"] = json!("cancelled");
        } else {
            return Err(self.unconfirmed());
        }
        Ok(Output::new(data))
    }
}
