//! Mutations on existing Telegram messages, dialogs and folders.
use crate::{Account, App, Output, record, session};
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

mod buttons;
mod folders;
mod membership;
mod messages;
mod receipts;
mod triage;

pub use triage::triage;

#[derive(Debug)]
pub(crate) struct Detail(pub Value, String);

impl std::fmt::Display for Detail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

fn with_detail(error: anyhow::Error, detail: Value) -> anyhow::Error {
    let message = error.to_string();
    error.context(Detail(detail, message))
}

pub async fn forward(app: &App, account: &Account, args: &Value) -> Result<Output> {
    messages::run(app, account, args, "forward", "forward").await
}

pub async fn message_action(app: &App, account: &Account, args: &Value) -> Result<Output> {
    messages::run(app, account, args, "message_action", action(args)?).await
}

fn action(args: &Value) -> Result<&str> {
    args["action"]
        .as_str()
        .context("INVALID_ARGUMENT: action required")
}

fn fields(args: &Value, allowed: &[&str]) -> Result<()> {
    for (key, value) in args
        .as_object()
        .context("INVALID_ARGUMENT: expected arguments")?
    {
        ensure!(
            value.is_null()
                || matches!(key.as_str(), "account" | "chat" | "action")
                || allowed.contains(&key.as_str()),
            "INVALID_ARGUMENT: unexpected field for this action"
        );
    }
    Ok(())
}

fn id(value: &Value) -> Result<i32> {
    value
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n > 0)
        .context("INVALID_ARGUMENT: expected a positive 32-bit ID")
}

fn optional_id(value: &Value) -> Result<Option<i32>> {
    (!value.is_null()).then(|| id(value)).transpose()
}

fn grant(app: &App, tool: &str) -> Result<()> {
    ensure!(app.enabled(tool), "TOOL_DISABLED: {tool} is disabled");
    Ok(())
}

#[derive(Clone, Copy)]
struct Target {
    peer: PeerRef,
    cid: i64,
    topic: Option<i32>,
    topic_top: Option<i32>,
}

impl Target {
    async fn resolve(
        app: &App,
        account: &Account,
        chat: &Value,
        topic: Option<i32>,
    ) -> Result<Self> {
        ensure!(!chat.is_null(), "INVALID_ARGUMENT: chat required");
        let peer = session::resolve(app, account, chat).await?;
        let cid = peer.id.bot_api_dialog_id().unwrap_or(account.user_id);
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

/// A missing chat is used only for invite hashes and folder-only edits.
/// Audit records never contain the arguments, message text, callback data or invite hash.
struct Mutation<'a> {
    app: &'a App,
    account: &'a Account,
    tool: &'static str,
    action: &'a str,
    cid: Option<i64>,
}

impl Mutation<'_> {
    fn begin(&self) -> Result<()> {
        self.app.charge(&self.account.label, "write", self.cid)?;
        self.app.audit(
            self.tool,
            &self.account.label,
            self.cid.unwrap_or_default(),
            self.action,
        )
    }

    async fn apply<R: RemoteCall>(&self, request: &R) -> Result<R::Return> {
        self.begin()?;
        Ok(self.account.client.invoke(request).await?)
    }

    async fn toggle<R: RemoteCall<Return = bool>>(&self, request: &R) -> Result<()> {
        ensure!(
            self.apply(request).await?,
            "WRITE_REJECTED: Telegram rejected the change"
        );
        Ok(())
    }

    fn patch_chat(&self, mut patch: Value) {
        if let Some(cid) = self.cid {
            patch["id"] = json!(cid);
            patch["chat_id"] = json!(cid);
            cache(self.app.mirror.upsert_chat(&self.account.label, &patch));
        }
    }
}

// An error updating a projection must never suggest repeating a confirmed mutation.
fn cache(result: Result<()>) {
    if result.is_err() {
        tracing::warn!("Failed to update local mirror after a confirmed mutation");
    }
}

fn updates(response: &e::Updates) -> &[e::Update] {
    match response {
        e::Updates::Updates(u) => &u.updates,
        e::Updates::Combined(u) => &u.updates,
        e::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => &[],
    }
}
