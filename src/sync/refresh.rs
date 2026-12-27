use super::*;
use std::{
    collections::{HashMap, HashSet},
    time::Instant as Started,
};

use crate::dialogs;
use anyhow::{Context, ensure};
use grammers_client::{
    session::types::PeerRef,
    tl::{RemoteCall, functions::messages as rpc},
};
use tokio::time::timeout;

mod forums;
mod history;
mod scan;

const PAGE: i32 = 100;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

struct Pass<'a> {
    app: &'a App,
    account: &'a Account,
    sink: Sink,
    ordinary: usize,
    page_size: i32,
    cutoff: i64,
}

#[derive(Default)]
struct Rotation {
    forums: HashMap<i64, Started>,
    pins: HashMap<i64, Started>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Priority {
    Saved,
    Watched,
    Pinned,
    Forum,
    Ordinary,
}

struct Target {
    cid: i64,
    peer: PeerRef,
    chat: Value,
    top: i32,
    priority: Priority,
}

impl Target {
    fn active(&self, cutoff: i64) -> bool {
        let expired = self.chat["last_msg_at"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|date| date.timestamp() < cutoff);
        !expired
            && (self.priority != Priority::Ordinary
                || (self.chat["is_archived"] != true && self.chat["is_muted"] != true))
    }
}

fn date(raw: &e::Message) -> Option<i32> {
    match raw {
        e::Message::Message(m) => Some(m.date),
        e::Message::Service(m) => Some(m.date),
        _ => None,
    }
}

impl Sink {
    pub(super) fn draft_snapshot(
        &self,
        account: &Account,
        started: Started,
        response: e::Updates,
    ) -> Result<()> {
        let (updates, chats) = match response {
            e::Updates::Updates(u) => (u.updates, u.chats),
            e::Updates::Combined(u) => (u.updates, u.chats),
            _ => return Ok(()),
        };
        let peers = dialogs::entities(account, chats, vec![]);
        self.mirror.snapshot(&self.label, started, |tx, changes| {
            if changes.contains(&Change::Draft)
                || peers.keys().any(|id| changes.contains(&Change::Chat(*id)))
            {
                return Ok(());
            }
            let mut rows = vec![];
            for update in updates {
                if let e::Update::DraftMessage(d) = update
                    && let Some(row) = self.ingest_draft(tx, &d, Some(&peers), None)?
                {
                    rows.push(row);
                }
            }
            crate::compose::cache_drafts(tx, &self.label, &rows, !self.config.restricted())
        })
    }
}

impl Pass<'_> {
    async fn rpc<R: RemoteCall>(&self, category: &str, request: R) -> Result<R::Return> {
        self.app.charge(&self.account.label, category, None)?;
        let result = timeout(RPC_TIMEOUT, self.account.client.invoke(&request))
            .await?
            .map_err(anyhow::Error::from);
        if let Err(error) = &result {
            self.app.rpc_error(self.account, error);
        }
        result
    }

    async fn store<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Sink) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let sink = self.sink.clone();
        tokio::task::spawn_blocking(move || f(&sink)).await?
    }

    async fn drafts(&self) -> Result<()> {
        let started = Started::now();
        let response = self.rpc("draft", rpc::GetAllDrafts {}).await?;
        let account = self.account.clone();
        self.store(move |sink| sink.draft_snapshot(&account, started, response))
            .await
    }

    async fn run(&self, rotation: &mut Rotation) -> Result<()> {
        if self.drafts().await.is_err() {
            tracing::warn!("Draft refresh incomplete");
        }
        if self.ordinary == 0 {
            return Ok(());
        }
        let (targets, coverage) = self.scan().await?;
        let ids: HashSet<_> = targets.iter().map(|t| t.cid).collect();
        rotation.pins.retain(|id, _| ids.contains(id));
        rotation.forums.retain(|id, _| ids.contains(id));
        self.forums(&targets, rotation).await;
        self.app.inbox_changed();
        if self.page_size > 0 {
            self.history(&targets, &coverage).await?;
            self.pins(&targets, rotation).await;
        }
        Ok(())
    }
}

pub async fn refresh(app: App, account: Account) {
    // The listener owns shutdown and the final checkpoint. Its supervisor
    // drops this future when the account disconnects.
    if !app.config.flag("TG_MIRROR_SYNC_ENABLED", true) {
        return;
    }
    let cfg = &app.config;
    let period = Duration::from_secs(cfg.number("TG_MIRROR_REFRESH_SEC", 300).max(30) as u64);
    let days = cfg.number("TG_MIRROR_RETENTION_DAYS", 90).max(1);
    let ordinary = cfg.number("TG_MIRROR_BOOT_CHATS", 40);
    let page_size = cfg.number("TG_MIRROR_BOOT_MSGS", 30).min(PAGE as usize) as i32;
    let mut rotation = Rotation::default();
    let sink = Sink::new(&app, &account);
    loop {
        let cutoff = Utc::now()
            .checked_sub_days(chrono::Days::new(days as u64))
            .map_or(i64::MIN, |d| d.timestamp());
        let pass = Pass {
            app: &app,
            account: &account,
            sink: sink.clone(),
            ordinary,
            page_size,
            cutoff,
        };
        // Only a worker holding this account's live session may expire its rows.
        if pass
            .store(move |sink| sink.mirror.prune(&sink.label, days))
            .await
            .is_err()
        {
            tracing::warn!("Mirror retention pass failed");
        }
        if pass.run(&mut rotation).await.is_err() {
            tracing::warn!("Mirror refresh incomplete");
        }
        sleep(period).await;
    }
}
