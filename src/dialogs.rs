use crate::catalog::{ChatInfo, ChatType, Chats, Peer as PeerArg, People, Person, Search};
use crate::{Account, App, Output, record, session};
use anyhow::{Context, Result, bail, ensure};
use grammers_client::{
    peer::{Peer, User},
    session::types::{PeerId, PeerInfo, PeerKind, PeerRef},
    tl::{enums as e, functions as f, types as t},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};
mod chats;
mod people;
mod search;
pub(crate) use chats::chats;
pub(crate) use people::{aliases, people};
pub(crate) use search::search;

impl Chats {
    const DEFAULT_LIMIT: u32 = 30;
    const MAX_LIMIT: u32 = 200;

    pub(crate) fn limit(&self) -> usize {
        self.limit
            .unwrap_or(Self::DEFAULT_LIMIT)
            .clamp(1, Self::MAX_LIMIT) as usize
    }

    pub(crate) fn includes(&self, section: ChatInfo) -> bool {
        self.include
            .as_ref()
            .is_some_and(|sections| sections.contains(&section))
    }

    fn cursor_scope(&self, label: &str, user: i64) -> CursorScope {
        let mut query = Self {
            cursor: None,
            limit: None,
            sync_to_db: None,
            include_last_message: None,
            ..self.clone()
        };
        if self.chat.is_some() && self.includes(ChatInfo::SavedDialogs) {
            // Other inspection sections do not alter the Saved Messages source list.
            query.include = Some(vec![ChatInfo::SavedDialogs]);
        }
        CursorScope::Chats(label.to_owned(), user, query)
    }
}

impl Search {
    const DEFAULT_LIMIT: u32 = 20;
    const MAX_LIMIT: u32 = 100;

    pub(crate) fn limit(&self) -> usize {
        self.limit
            .unwrap_or(Self::DEFAULT_LIMIT)
            .clamp(1, Self::MAX_LIMIT) as usize
    }

    fn cursor_scope(&self, label: &str, user: i64) -> CursorScope {
        let query = Self {
            cursor: None,
            limit: None,
            ..self.clone()
        };
        CursorScope::Search(label.to_owned(), user, query)
    }
}

impl People {
    const DEFAULT_LIMIT: u32 = 50;
    const MAX_LIMIT: u32 = 200;
    const MAX_CONTACTS: u32 = 1000;

    pub(crate) fn limit(&self) -> usize {
        let max = if self.action == Some(Person::Contacts) {
            Self::MAX_CONTACTS
        } else {
            Self::MAX_LIMIT
        };
        self.limit.unwrap_or(Self::DEFAULT_LIMIT).clamp(1, max) as usize
    }

    fn query(&self) -> &str {
        self.query.as_deref().unwrap_or_default().trim()
    }
}

#[derive(Clone, Debug, PartialEq)]
enum CursorScope {
    Chats(String, i64, Chats),
    Search(String, i64, Search),
    StoryViewers(String, i64, i32),
}

#[derive(Clone, Debug)]
struct Position {
    peer: e::InputPeer,
    id: i32,
    date: i32,
    rate: i32,
    seen: usize,
    total: Option<usize>,
    after: Option<(i64, i32)>,
    pinned: bool,
    extras: bool,
    folder_seen: HashSet<i64>,
    story_offset: String,
}
impl Default for Position {
    fn default() -> Self {
        Self {
            peer: e::InputPeer::Empty,
            id: 0,
            date: 0,
            rate: 0,
            seen: 0,
            total: None,
            after: None,
            pinned: false,
            extras: false,
            folder_seen: HashSet::new(),
            story_offset: String::new(),
        }
    }
}
struct Entry {
    created: Instant,
    token: String,
    scope: CursorScope,
    pos: Position,
}
#[derive(Default)]
pub(crate) struct Cursors(Mutex<VecDeque<Entry>>);
const MAX_CURSORS: usize = 512;
const CURSOR_LIFETIME: Duration = Duration::from_secs(15 * 60);
impl Cursors {
    fn load(&self, key: &CursorScope, token: Option<&str>) -> Result<Position> {
        let Some(token) = token else {
            return Ok(Position::default());
        };
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|x| x.token == token && x.scope == *key && x.created.elapsed() < CURSOR_LIFETIME)
            .map(|x| x.pos.clone())
            .context("INVALID_CURSOR: expired or mismatched cursor, restart without cursor")
    }
    fn save(&self, key: CursorScope, pos: Position) -> String {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut cache = self.0.lock().unwrap();
        if cache.len() >= MAX_CURSORS {
            cache.pop_front();
        }
        cache.push_back(Entry {
            created: Instant::now(),
            token: token.clone(),
            scope: key,
            pos,
        });
        token
    }

    // Under an allowlist only a second permitted hit can prove another page.
    // The caller keeps the last emitted position while scanning ahead privately.
    fn page_meta(
        &self,
        key: CursorScope,
        returned: usize,
        scanned: usize,
        next: Option<Position>,
        visible: Option<Option<Position>>,
    ) -> Value {
        let (scanned, next) = match visible {
            Some(anchor) => (returned + usize::from(anchor.is_some()), anchor),
            None => (scanned, next),
        };
        let mut meta = json!({"returned":returned,"scanned":scanned,"truncated":next.is_some()});
        if let Some(pos) = next {
            meta["next_cursor"] = json!(self.save(key, pos));
        }
        meta
    }
}
fn kind_matches(actual: &str, wanted: Option<ChatType>, exclude_channels: bool) -> bool {
    if actual == "channel" && exclude_channels {
        return false;
    }
    match wanted {
        None => true,
        Some(ChatType::Private | ChatType::Dm) => matches!(actual, "user" | "bot"),
        Some(ChatType::Groups) => matches!(actual, "group" | "supergroup"),
        Some(k) => k.as_str() == actual,
    }
}
fn pid(peer: &e::Peer) -> i64 {
    PeerId::from(peer.clone()).bot_api_dialog_id_unchecked()
}
fn id(p: PeerRef) -> i64 {
    p.id.bot_api_dialog_id_unchecked()
}
fn parts(m: &e::Message) -> Option<(i64, i32, i32)> {
    match m {
        e::Message::Message(x) => Some((pid(&x.peer_id), x.id, x.date)),
        e::Message::Service(x) => Some((pid(&x.peer_id), x.id, x.date)),
        _ => None,
    }
}
use record::iso;
fn card(ac: &Account, p: &Peer) -> Value {
    let mut c = record::peer(p);
    c["is_saved_messages"] = json!(c["id"] == ac.user_id);
    if let Peer::User(u) = p
        && let e::User::User(x) = &u.raw
    {
        c["is_contact"] = json!(x.contact);
        c["premium"] = json!(x.premium);
    }
    c
}
type Entities = HashMap<i64, (PeerRef, Value)>;
fn reference(info: PeerInfo) -> PeerRef {
    // PeerRef::from(raw) copies even min hashes. PeerInfo::auth only
    // provides credentials that can be reused outside the originating message.
    PeerRef {
        id: info.id(),
        auth: info.auth().unwrap_or_default(),
    }
}
pub(crate) fn entities(ac: &Account, chats: Vec<e::Chat>, users: Vec<e::User>) -> Entities {
    let mut out = HashMap::new();
    for x in chats {
        let r = reference(PeerInfo::from(&x));
        // Channel::from_raw expands a forbidden broadcast into a Channel with
        // left=false. Keep its actual access state before that conversion.
        let forbidden = matches!(
            x,
            e::Chat::ChannelForbidden(_)
                | e::Chat::Forbidden(_)
                | e::Chat::CommunityForbidden(_)
                | e::Chat::Empty(_)
        );
        let mut c = card(ac, &Peer::from_raw(&ac.client, x));
        if forbidden {
            c["left"] = json!(true);
        }
        out.insert(id(r), (r, c));
    }
    for x in users {
        let r = reference(PeerInfo::from(&x));
        out.insert(
            id(r),
            (r, card(ac, &Peer::User(User::from_raw(&ac.client, x)))),
        );
    }
    out
}
async fn live_entities(
    app: &App,
    ac: &Account,
    chats: Vec<e::Chat>,
    users: Vec<e::User>,
) -> Result<Entities> {
    // Raw invoke does not build grammers' peer map. A later numeric lookup
    // needs the access hash even for a peer beyond the first dialog page.
    session::warm(app, ac, &chats, &users).await?;
    let mut peers = entities(ac, chats, users);
    for (peer, _) in peers.values_mut() {
        if peer.id.kind() != PeerKind::Chat
            && peer.auth == Default::default()
            && let Some(cached) = ac
                .session
                .peer_ref(peer.id)
                .await
                .map_err(anyhow::Error::from_boxed)?
        {
            *peer = cached;
        }
    }
    Ok(peers)
}
fn allowed_message(cfg: &crate::Config, c: &Value, m: &e::Message) -> bool {
    let Some((cid, _, _)) = parts(m) else {
        return false;
    };
    if c["id"] != cid {
        return false;
    }
    let topic = record::topic_in(m, c["is_forum"] == true);
    cfg.allows(cid, topic)
}
fn message(ac: &Account, m: &e::Message, c: &Value, peers: &Entities) -> Value {
    let mut row = record::contextual(m, Some(c), Some(ac.user_id));
    if let Some((_, sender)) = row["sender_id"].as_i64().and_then(|n| peers.get(&n)) {
        row["sender"] = sender["title"].clone();
        row["sender_username"] = sender["username"].clone();
    }
    row
}
async fn dialogs(
    ac: &Account,
    peers: impl Iterator<Item = PeerRef>,
) -> Result<t::messages::PeerDialogs> {
    let peers = peers
        .map(|p| t::InputDialogPeer { peer: p.into() }.into())
        .collect();
    let e::messages::PeerDialogs::Dialogs(d) = ac
        .client
        .invoke(&f::messages::GetPeerDialogs { peers })
        .await?;
    Ok(d)
}

pub(crate) enum FilterSource<'a> {
    Chats(&'a Chats),
    Search(&'a Search),
    Refresh,
}

#[derive(Default)]
pub(crate) struct Filters {
    pub(crate) folders: Vec<Value>,
    selected: Option<Value>,
    explicit: std::collections::BTreeMap<i64, e::InputPeer>,
    defaults: HashMap<&'static str, i32>,
    unmuted_only: bool,
}
fn selects_folder(folder: &PeerArg, id: i32, title: &str) -> bool {
    match folder {
        PeerArg::Id(n) => *n == i64::from(id),
        PeerArg::Name(s) => *s == id.to_string() || s.to_lowercase() == title.to_lowercase(),
    }
}
fn input_id(p: &e::InputPeer, owner: i64) -> Option<i64> {
    match p {
        e::InputPeer::Empty => None,
        e::InputPeer::PeerSelf => Some(owner),
        _ => Some(id(p.into())),
    }
}
fn contains(v: &Value, cid: i64) -> bool {
    v.as_array().is_some_and(|v| v.iter().any(|i| i == cid))
}
pub(crate) fn folder_matches(f: &Value, c: &Value) -> bool {
    matches_folder(f, c, true)
}
fn matches_folder(f: &Value, c: &Value, check_read: bool) -> bool {
    let Some(cid) = c["id"].as_i64() else {
        return false;
    };
    if contains(&f["exclude_peer_ids"], cid) {
        return false;
    }
    if contains(&f["include_peer_ids"], cid) || contains(&f["pinned_peer_ids"], cid) {
        return true;
    }
    let key = match c["type"].as_str() {
        Some("bot") => "bots",
        Some("channel") => "broadcasts",
        Some("group" | "supergroup") => "groups",
        _ if c["is_contact"] == true => "contacts",
        _ => "non_contacts",
    };
    f[key] == true
        && !(f["exclude_archived"] == true && c["is_archived"] == true)
        && !(f["exclude_muted"] == true && c["is_muted"] == true)
        && (!check_read || f["exclude_read"] != true || unread(c))
}
fn unread(c: &Value) -> bool {
    c["unread_mark"] == true || c["unread_count"].as_i64().unwrap_or(0) > 0
}
impl Filters {
    pub(crate) async fn new(app: &App, ac: &Account, source: FilterSource<'_>) -> Result<Self> {
        let (folder, include_folders, unmuted_only) = match source {
            FilterSource::Chats(a) => (
                a.folder.as_ref(),
                a.includes(ChatInfo::Folders),
                a.unmuted_only,
            ),
            FilterSource::Search(a) => (a.folder.as_ref(), false, a.unmuted_only),
            FilterSource::Refresh => (None, true, None),
        };
        let mut out = Self {
            unmuted_only: unmuted_only.unwrap_or(false),
            ..Self::default()
        };
        let ids = |v: &[e::InputPeer]| {
            v.iter()
                .filter_map(|p| input_id(p, ac.user_id))
                .collect::<Vec<_>>()
        };
        if folder.is_some() || include_folders {
            let e::messages::DialogFilters::Filters(r) =
                ac.client.invoke(&f::messages::GetDialogFilters {}).await?;
            for f in r.filters {
                let (n, e::TextWithEntities::Entities(title), pins, inc, mut val) = match f {
                    e::DialogFilter::Default => continue,
                    e::DialogFilter::Filter(x) => (
                        x.id,
                        x.title,
                        x.pinned_peers,
                        x.include_peers,
                        json!({"exclude_peer_ids":ids(&x.exclude_peers),"contacts":x.contacts,"non_contacts":x.non_contacts,"bots":x.bots,"groups":x.groups,"broadcasts":x.broadcasts,"exclude_muted":x.exclude_muted,"exclude_archived":x.exclude_archived,"exclude_read":x.exclude_read}),
                    ),
                    e::DialogFilter::Chatlist(x) => (
                        x.id,
                        x.title,
                        x.pinned_peers,
                        x.include_peers,
                        json!({"is_chatlist":true}),
                    ),
                };
                val["id"] = json!(n);
                val["title"] = json!(title.text);
                val["pinned_peer_ids"] = json!(ids(&pins));
                val["include_peer_ids"] = json!(ids(&inc));
                if folder.is_some_and(|f| selects_folder(f, n, &title.text)) {
                    out.explicit = pins
                        .into_iter()
                        .chain(inc)
                        .filter_map(|p| {
                            let n = input_id(&p, ac.user_id)?;
                            (app.config.visible(n) && !contains(&val["exclude_peer_ids"], n))
                                .then_some((n, p))
                        })
                        .collect();
                    out.selected = Some(val.clone());
                }
                if app.config.restricted() {
                    for k in ["pinned_peer_ids", "include_peer_ids", "exclude_peer_ids"] {
                        if let Some(v) = val[k].as_array_mut() {
                            v.retain(|i| i.as_i64().is_some_and(|n| app.config.visible(n)))
                        }
                    }
                }
                out.folders.push(val);
            }
            ensure!(
                folder.is_none() || out.selected.is_some(),
                "FOLDER_NOT_FOUND: unknown folder"
            );
        }
        if !matches!(source, FilterSource::Search(_)) || out.needs_dialog() {
            for (key, peer) in [
                ("user", e::InputNotifyPeer::InputNotifyUsers),
                ("group", e::InputNotifyPeer::InputNotifyChats),
                ("channel", e::InputNotifyPeer::InputNotifyBroadcasts),
            ] {
                let e::PeerNotifySettings::Settings(s) = ac
                    .client
                    .invoke(&f::account::GetNotifySettings { peer })
                    .await?;
                out.defaults.insert(key, s.mute_until.unwrap_or_default());
            }
        }
        Ok(out)
    }
    pub(crate) fn apply(&self, c: &mut Value, d: &t::Dialog) {
        let key = match c["type"].as_str() {
            Some("user" | "bot") => "user",
            Some("channel") => "channel",
            _ => "group",
        };
        let e::PeerNotifySettings::Settings(s) = &d.notify_settings;
        let until = s
            .mute_until
            .or_else(|| self.defaults.get(key).copied())
            .unwrap_or_default();
        c["is_muted"] = json!(i64::from(until) > chrono::Utc::now().timestamp());
        c["is_archived"] = json!(d.folder_id == Some(1));
        c["is_pinned"] = json!(d.pinned);
        c["view_forum_as_messages"] = json!(d.view_forum_as_messages);
        c["unread_mark"] = json!(d.unread_mark);
        c["unread_count"] = json!(d.unread_count);
        c["unread_mentions_count"] = json!(d.unread_mentions_count);
    }
    fn needs_dialog(&self) -> bool {
        self.unmuted_only || self.selected.is_some()
    }

    fn accepts(&self, c: &Value, check_read: bool) -> bool {
        (!self.unmuted_only || c["is_muted"] == false)
            && self
                .selected
                .as_ref()
                .is_none_or(|f| matches_folder(f, c, check_read))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) async fn offline(allowed: &str) -> Result<(tempfile::TempDir, App, Account)> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [("TELEGRAM_ALLOWED_CHAT_IDS".into(), allowed.into())].into(),
            &dir.path().join("test.env"),
        )?;
        let app = App::start(cfg, true).await?;
        Ok((dir, app, Account::offline("default", 10)))
    }

    #[tokio::test]
    async fn alias_reads_are_local_scoped_and_search_values_only() -> Result<()> {
        let (_dir, app, _) = offline("10,21,22").await?;
        app.mirror.set_alias("default", 21, Some("Алиса"))?;
        app.mirror.set_alias("default", 23, Some("Private"))?;
        app.mirror.set_alias("other", 22, Some("Алиса"))?;
        let mut args = People {
            action: Some(Person::Aliases),
            query: Some("алис".into()),
            ..Default::default()
        };
        let a = aliases(&app, "default", &args)?;
        assert_eq!(a.data["aliases"][0]["user_id"], 21);
        assert_eq!(a.meta["returned"], 1);
        assert_eq!(a.meta["scanned"], 1);
        args.query = Some("user_id".into());
        assert_eq!(aliases(&app, "default", &args)?.meta["returned"], 0);
        args.query = None;
        args.cursor = Some("abc".into());
        assert!(aliases(&app, "default", &args).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn alias_limits_apply_after_visibility_and_query_filters() -> Result<()> {
        let (_dir, app, _) = offline("10,21,22").await?;
        for (id, name) in [(23, "A-hidden"), (21, "A-one"), (22, "A-two")] {
            app.mirror.set_alias("default", id, Some(name))?;
        }
        let page = app
            .call(
                "people",
                json!({"action":"aliases","query":"  a- ","limit":0}),
            )
            .await?;
        assert_eq!(page.meta["account"], "default");
        assert_eq!(page.data["aliases"][0]["user_id"], 21);
        assert_eq!(page.meta["scanned"], 2);
        assert_eq!(page.meta["returned"], 1);
        assert_eq!(page.meta["truncated"], true);
        let exact = app
            .call("people", json!({"action":"aliases","query":"22"}))
            .await?;
        assert_eq!(exact.meta["scanned"], 1);
        assert_eq!(exact.data["aliases"][0]["user_id"], 22);
        assert_eq!(exact.meta["truncated"], false);
        Ok(())
    }

    #[test]
    fn limits_are_clamped_before_replay_refills_a_page() {
        for (limit, chats, search, people) in [
            (None, 30, 20, 50),
            (Some(0), 1, 1, 1),
            (Some(47), 47, 47, 47),
            (Some(u32::MAX), 200, 100, 200),
        ] {
            let dialogs = Chats {
                limit,
                ..Default::default()
            };
            let query = Search {
                query: "test".into(),
                limit,
                ..Default::default()
            };
            let aliases = People {
                action: Some(Person::Aliases),
                limit,
                ..Default::default()
            };
            assert_eq!(crate::accounts::page_size(dialogs.limit(), 1), chats + 1);
            assert_eq!(crate::accounts::page_size(query.limit(), 1), search + 1);
            assert_eq!(aliases.limit(), people);
        }
    }

    #[tokio::test]
    async fn forbidden_broadcast_never_becomes_a_dialog_member() {
        let ac = Account::offline("default", 10);
        let forbidden = t::ChannelForbidden {
            broadcast: true,
            megagroup: false,
            monoforum: false,
            id: 81,
            title: "Unavailable".into(),
            access_hash: 37,
            until_date: None,
        };
        let peers = entities(&ac, vec![forbidden.into()], vec![]);
        let card = &peers[&-1000000000081].1;
        assert_eq!(card["type"], "channel");
        assert_eq!(card["left"], true);
    }

    #[tokio::test]
    async fn raw_pages_cache_only_permitted_reusable_access_hashes() -> Result<()> {
        use grammers_client::tl::{Deserializable, Serializable};
        let (_dir, app, ac) = offline("10,21").await?;
        let user = |id: i64, min, hash| {
            let bytes = [0u32.to_bytes(), 0u32.to_bytes(), id.to_bytes()].concat();
            let mut u = t::User::from_bytes(&bytes).unwrap();
            u.min = min;
            u.access_hash = Some(hash);
            e::User::User(u)
        };
        let initial = live_entities(
            &app,
            &ac,
            vec![],
            vec![user(21, false, 777), user(22, false, 555)],
        )
        .await?;
        assert_eq!(initial[&21].0.auth.hash(), 777);
        let next = live_entities(
            &app,
            &ac,
            vec![],
            vec![user(21, true, 666), user(22, true, 444)],
        )
        .await?;
        assert_eq!(next[&21].0.auth.hash(), 777);
        assert_eq!(next[&22].0.auth, Default::default());
        assert!(!next[&21].1.to_string().contains("777"));
        Ok(())
    }
    #[test]
    fn restricted_pages_hide_raw_counts_and_continuations() {
        let cursors = Cursors::default();
        let key = Chats::default().cursor_scope("a", 123);
        let hidden = cursors.page_meta(key.clone(), 0, 100, Some(Position::default()), Some(None));
        assert_eq!(hidden, json!({"returned":0,"scanned":0,"truncated":false}));
        let tail = Position {
            id: 456,
            ..Position::default()
        };
        let permitted = Position {
            id: 123,
            ..Position::default()
        };
        let meta = cursors.page_meta(key.clone(), 3, 99, Some(tail), Some(Some(permitted)));
        assert_eq!(meta["scanned"], 4);
        assert_eq!(
            cursors.load(&key, meta["next_cursor"].as_str()).unwrap().id,
            123
        );
    }
    #[test]
    fn topic_policy_checks_actual_peer_and_forum_identity() -> Result<()> {
        let cfg = crate::Config::from_values(
            [(
                "TELEGRAM_ALLOWED_CHAT_IDS".into(),
                "-1000000000123:1".into(),
            )]
            .into(),
            std::path::Path::new("test.env"),
        )?;
        let mut m = t::MessageService {
            out: false,
            mentioned: false,
            media_unread: false,
            reactions_are_possible: false,
            silent: false,
            post: false,
            legacy: false,
            id: 9,
            from_id: None,
            peer_id: t::PeerChannel { channel_id: 123 }.into(),
            saved_peer_id: None,
            reply_to: None,
            date: 123,
            action: e::MessageAction::Empty,
            reactions: None,
            ttl_period: None,
        };
        let forum = json!({"id":-1000000000123i64,"is_forum":true});
        assert!(allowed_message(&cfg, &forum, &m.clone().into()));
        assert!(!allowed_message(
            &cfg,
            &json!({"id":-1000000000123i64}),
            &m.clone().into()
        ));
        assert!(!allowed_message(
            &cfg,
            &json!({"id":-1000000000124i64,"is_forum":true}),
            &m.clone().into()
        ));
        m.action = t::MessageActionTopicCreate {
            title_missing: false,
            title: "new".into(),
            icon_color: 0,
            icon_emoji_id: None,
        }
        .into();
        assert!(!allowed_message(&cfg, &forum, &m.into()));
        Ok(())
    }
    #[test]
    fn folder_self_maps_to_current_owner() {
        assert_eq!(input_id(&e::InputPeer::PeerSelf, 777), Some(777));
        assert_eq!(input_id(&e::InputPeer::Empty, 777), None);
    }

    #[test]
    fn folder_selection_accepts_exact_ids_and_case_insensitive_titles() {
        for folder in [
            PeerArg::Id(7),
            PeerArg::Name("7".into()),
            PeerArg::Name("РАБОТА".into()),
        ] {
            assert!(selects_folder(&folder, 7, "Работа"));
        }
        assert!(!selects_folder(&PeerArg::Name("07".into()), 7, "Работа"));
        assert!(!selects_folder(&PeerArg::Id(7 + (1i64 << 32)), 7, "Работа"));
    }
    #[test]
    fn saved_dialog_cursor_can_resume_without_repeating_the_tags_lookup() -> Result<()> {
        let first: Chats =
            serde_json::from_value(json!({"chat":"me","include":["saved_tags","saved_dialogs"]}))?;
        let next: Chats = serde_json::from_value(
            json!({"chat":"me","include":["saved_dialogs"],"cursor":"opaque"}),
        )?;
        let key = first.cursor_scope("a", 123);
        assert_eq!(key, next.cursor_scope("a", 123));
        assert_ne!(key, Chats::default().cursor_scope("a", 123));
        assert_ne!(key, next.cursor_scope("a", 124));
        Ok(())
    }

    #[test]
    fn opaque_cursor_binds_account_identity_and_filters() -> Result<()> {
        let args: Search =
            serde_json::from_value(json!({"query":"hello","chat_type":"groups","limit":2}))?;
        let key = args.cursor_scope("a", 123);
        let pos = Position {
            after: Some((-123456789, 42)),
            rate: 813,
            ..Position::default()
        };
        let cursors = Cursors::default();
        let token = cursors.save(key.clone(), pos);
        assert!(!token.contains("-123456789"));
        let next = Search {
            cursor: Some(token),
            limit: Some(8),
            ..args.clone()
        };
        let cursor = next.cursor.as_deref();
        assert!(Cursors::default().load(&key, cursor).is_err());
        let restored = cursors.load(&next.cursor_scope("a", 123), cursor)?;
        assert_eq!(restored.after, Some((-123456789, 42)));
        assert_eq!(restored.rate, 813);
        for other in [
            args.cursor_scope("b", 123),
            args.cursor_scope("a", 124),
            Chats::default().cursor_scope("a", 123),
            Search {
                query: "bye".into(),
                ..args
            }
            .cursor_scope("a", 123),
        ] {
            assert!(cursors.load(&other, cursor).is_err());
        }
        Ok(())
    }
    #[test]
    fn folder_exclusions_and_explicit_membership() {
        let mut f = json!({"groups":true,"exclude_muted":true,"exclude_read":true});
        let mut c =
            json!({"id":-3,"type":"supergroup","unread_count":null,"unread_unverified":true});
        assert!(matches_folder(&f, &c, false));
        assert!(!folder_matches(&f, &c));
        c["unread_mark"] = json!(true);
        assert!(folder_matches(&f, &c));
        c["is_muted"] = json!(true);
        assert!(!folder_matches(&f, &c));
        f["pinned_peer_ids"] = json!([-3]);
        assert!(folder_matches(&f, &c));
        f["exclude_peer_ids"] = json!([-3]);
        assert!(!folder_matches(&f, &c));
    }
    #[test]
    fn type_aliases_and_exclusions() {
        for k in [ChatType::Private, ChatType::Dm] {
            assert!(kind_matches("bot", Some(k), false));
            assert!(kind_matches("user", Some(k), false));
            assert!(!kind_matches("group", Some(k), false));
        }
        assert!(kind_matches("supergroup", Some(ChatType::Groups), false));
        assert!(!kind_matches("channel", None, true));
    }
}
