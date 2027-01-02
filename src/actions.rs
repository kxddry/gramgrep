//! Mutations on existing Telegram messages, dialogs and folders.
use crate::{
    Account, App, Output,
    catalog::{Action, MessageAction, Triage, TriageAction, What},
    mirror::{Change, Mirror},
    record, session,
};
use anyhow::{Context, Result, bail, ensure};
use grammers_client::{
    InvocationError,
    session::types::{PeerId, PeerKind, PeerRef},
    tl::{
        RemoteCall, enums as e,
        functions::{channels, messages as rpc},
        types as t,
    },
};
use serde_json::{Value, json};

// Destructure every field so adding a new argument requires deciding which
// actions accept it. Explicit false and empty lists still count as supplied.
macro_rules! check_fields {
    ($args:expr, $request:ident { $($common:ident),* ; $($field:ident => $allowed:pat,)+ }) => {
        let $request { action, $($common: _,)* $($field,)+ } = $args;
        $(ensure!(
            $field.is_none() || matches!(action, $allowed),
            "INVALID_ARGUMENT: unexpected field for this action"
        );)+
    };
}

mod buttons;
pub(crate) mod delivery;
mod folders;
mod membership;
mod messages;
mod receipts;
mod scheduled;
mod triage;

pub(crate) use messages::{forward, message_action};
pub(crate) use triage::triage;

#[derive(Debug)]
pub(crate) struct Detail(pub Value, String);

impl std::fmt::Display for Detail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

pub(crate) fn with_detail(error: anyhow::Error, detail: Value) -> anyhow::Error {
    let message = error.to_string();
    error.context(Detail(detail, message))
}

const INVALID_ID: &str = "INVALID_ARGUMENT: expected a positive 32-bit ID";

fn id(value: i32) -> Result<i32> {
    ensure!(value > 0, "{INVALID_ID}");
    Ok(value)
}

pub(crate) fn optional_id(value: Option<i32>) -> Result<Option<i32>> {
    value.map(id).transpose()
}

fn grant(app: &App, tool: &str) -> Result<()> {
    ensure!(app.enabled(tool), "TOOL_DISABLED: {tool} is disabled");
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Target {
    pub(crate) peer: PeerRef,
    pub(crate) cid: i64,
    pub(crate) topic: Option<i32>,
    topic_top: Option<i32>,
}

impl Target {
    #[cfg(test)]
    pub(crate) fn offline(id: PeerId, topic: Option<i32>) -> Self {
        Self {
            peer: id.to_ambient_ref(),
            cid: id.bot_api_dialog_id_unchecked(),
            topic,
            topic_top: None,
        }
    }

    /// Honor the thread of an already verified message even when the caller
    /// supplied only its ID. A reply can outlive the message it references.
    pub(crate) fn message_topic(self, msg: &grammers_client::message::Message) -> Option<i32> {
        self.topic.or_else(|| {
            let forum = msg
                .peer()
                .is_some_and(|p| record::peer(p)["is_forum"] == true);
            record::topic_in(&msg.raw, forum)
        })
    }

    pub(crate) async fn resolve(
        app: &App,
        account: &Account,
        chat: &crate::catalog::Peer,
        topic: Option<i32>,
    ) -> Result<Self> {
        let peer = session::resolve(app, account, chat).await?;
        let cid = peer
            .id
            .bot_api_dialog_id()
            .context("PEER_MISMATCH: missing chat identity")?;
        app.config.require(cid, topic)?;
        // A topic allowlist entry alone does not establish that the target is a forum.
        // This is especially important for General, sent without a top_msg_id.
        let topic_top = if let Some(tid) = topic {
            app.charge(&account.label, "history", Some(cid))?;
            let e::messages::ForumTopics::Topics(page) = account
                .client
                .invoke(&rpc::GetForumTopicsById {
                    peer: peer.into(),
                    topics: vec![tid],
                })
                .await?;
            let top = page
                .topics
                .iter()
                .find_map(|topic| match topic {
                    e::ForumTopic::Topic(t) if t.id == tid && PeerId::from(&t.peer) == peer.id => {
                        Some(t.top_message)
                    }
                    _ => None,
                })
                .context("TOPIC_ACCESS_DENIED: cannot verify topic in this chat")?;
            Some(top)
        } else {
            None
        };
        Ok(Self {
            peer,
            cid,
            topic,
            topic_top,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Forward,
    Message(Action),
    Triage(TriageAction),
    Receipt(What),
}

impl Operation {
    fn tool(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Message(_) => "message_action",
            Self::Triage(_) | Self::Receipt(_) => "triage",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Message(action) => action.as_str(),
            Self::Triage(action) => action.as_str(),
            Self::Receipt(What::History) => "mark_read_history",
            Self::Receipt(What::Mentions) => "mark_read_mentions",
            Self::Receipt(What::Reactions) => "mark_read_reactions",
        }
    }
}

/// A missing chat is used only for invite hashes and folder-only edits.
/// Audit records never contain the arguments, message text, callback data or invite hash.
struct Mutation<'a> {
    app: &'a App,
    account: &'a Account,
    operation: Operation,
    cid: Option<i64>,
}

impl Mutation<'_> {
    fn begin(&self) -> Result<()> {
        self.app.charge(&self.account.label, "write", self.cid)?;
        self.app.audit(
            self.operation.tool(),
            &self.account.label,
            self.cid.unwrap_or_default(),
            self.operation.name(),
        )
    }

    async fn apply<R: RemoteCall>(&self, request: &R) -> Result<R::Return> {
        self.begin()?;
        self.account
            .client
            .invoke(request)
            .await
            .map_err(|err| match self.operation {
                Operation::Forward | Operation::Message(Action::Forward | Action::ClickButton) => {
                    delivery::send_error(err)
                }
                _ => delivery::write_error(err),
            })
    }

    async fn toggle<R: RemoteCall<Return = bool>>(&self, request: &R) -> Result<()> {
        ensure!(
            self.apply(request).await?,
            "WRITE_REJECTED: Telegram rejected the change"
        );
        Ok(())
    }

    fn inbox_change(&self, result: Result<()>) {
        if result.is_ok() {
            self.app.inbox_changed();
        }
        cache(result);
    }

    fn cache_chat(&self, cid: i64, row: &Value) {
        self.inbox_change(self.app.mirror.update(&self.account.label, |db, changes| {
            changes.push(Change::Chat(cid));
            Mirror::put_chat(db, &self.account.label, row)
        }));
    }

    fn patch_chat(&self, mut patch: Value) {
        if let Some(cid) = self.cid {
            patch["id"] = json!(cid);
            patch["chat_id"] = json!(cid);
            self.cache_chat(cid, &patch);
        }
    }
}

// An error updating a projection must never suggest repeating a confirmed mutation.
fn cache(result: Result<()>) {
    if result.is_err() {
        tracing::warn!("Failed to update local mirror after a confirmed mutation");
    }
}

pub(crate) fn updates(response: &e::Updates) -> &[e::Update] {
    match response {
        e::Updates::Updates(u) => &u.updates,
        e::Updates::Combined(u) => &u.updates,
        e::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => &[],
    }
}

#[cfg(test)]
async fn offline(settings: &str) -> Result<(tempfile::TempDir, App, Account)> {
    let dir = tempfile::tempdir()?;
    let cfg = crate::Config::from_profile_str(settings, &dir.path().join("offline.env"))?;
    let app = App::start(cfg, true).await?;
    Ok((dir, app, Account::offline("default", 7)))
}
