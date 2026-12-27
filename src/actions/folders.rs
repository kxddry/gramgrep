use super::*;
use TriageAction::{CreateFolder, DeleteFolder, FolderAdd, FolderRemove, RenameFolder};
use rusqlite::params;
use std::collections::BTreeMap;
use tokio::sync::Mutex;

// Telegram replaces the entire filter, so fetching and updating must be serialized.
static EDIT: Mutex<()> = Mutex::const_new(());
const CUSTOM_FOLDER_IDS: std::ops::RangeInclusive<i32> = 2..=255;

fn peer_id(peer: &e::InputPeer, user: i64) -> Option<i64> {
    match peer {
        e::InputPeer::Empty => None,
        e::InputPeer::PeerSelf => Some(user),
        _ => PeerRef::from(peer).id.bot_api_dialog_id(),
    }
}

fn dynamic(folder: &t::DialogFilter) -> bool {
    folder.contacts || folder.non_contacts || folder.bots || folder.groups || folder.broadcasts
}

fn check_scope(folder: &t::DialogFilter, user: i64, allowed: impl Fn(i64) -> bool) -> Result<()> {
    ensure!(
        !dynamic(folder),
        "CHAT_ACCESS_DENIED: dynamic folders require unrestricted access"
    );
    for peer in folder
        .pinned_peers
        .iter()
        .chain(&folder.include_peers)
        .chain(&folder.exclude_peers)
    {
        let mut current = peer;
        loop {
            ensure!(
                peer_id(current, user).is_some_and(&allowed),
                "CHAT_ACCESS_DENIED: folder contains a peer outside the allowlist"
            );
            current = match current {
                e::InputPeer::ChannelFromMessage(p) => &p.peer,
                e::InputPeer::UserFromMessage(p) => &p.peer,
                _ => break,
            };
        }
    }
    Ok(())
}

fn membership(folder: &mut t::DialogFilter, user: i64, chat: Target, add: bool) -> Result<()> {
    let other = |p: &e::InputPeer| peer_id(p, user) != Some(chat.cid);
    if add {
        folder.exclude_peers.retain(other);
        if folder
            .include_peers
            .iter()
            .chain(&folder.pinned_peers)
            .all(other)
        {
            folder.include_peers.push(chat.peer.into());
        }
    } else {
        folder.include_peers.retain(other);
        folder.pinned_peers.retain(other);
        if dynamic(folder) {
            folder.exclude_peers.retain(other);
            folder.exclude_peers.push(chat.peer.into());
        } else {
            ensure!(
                !folder.include_peers.is_empty() || !folder.pinned_peers.is_empty(),
                "FOLDER_EMPTY: use delete_folder to remove the last chat"
            );
        }
    }
    Ok(())
}

fn plain_title(title: Option<String>) -> Result<e::TextWithEntities> {
    Ok(t::TextWithEntities {
        text: title.context("INVALID_ARGUMENT: missing folder title")?,
        entities: vec![],
    }
    .into())
}

fn new_folder(id: i32, title: e::TextWithEntities, peer: e::InputPeer) -> t::DialogFilter {
    t::DialogFilter {
        id,
        title,
        pinned_peers: vec![],
        include_peers: vec![peer],
        exclude_peers: vec![],
        contacts: false,
        non_contacts: false,
        groups: false,
        broadcasts: false,
        bots: false,
        exclude_muted: false,
        exclude_read: false,
        exclude_archived: false,
        title_noanimate: false,
        emoticon: None,
        color: None,
    }
}

type Filters = BTreeMap<i32, e::DialogFilter>;

fn project(op: &Mutation<'_>, filters: &Filters, id: i32) -> Result<()> {
    let mut db = op.app.mirror.lock()?;
    let tx = db.transaction()?;
    let label = &op.account.label;
    let ids = |peers: &[e::InputPeer]| {
        peers
            .iter()
            .filter_map(|p| peer_id(p, op.account.user_id))
            .collect::<Vec<_>>()
    };
    tx.execute("DELETE FROM folders WHERE account=?", [label])?;
    for (fid, filter) in filters {
        let (e::TextWithEntities::Entities(title), fields, shared) = match filter {
            e::DialogFilter::Default => continue,
            e::DialogFilter::Chatlist(f) => (
                &f.title,
                json!({
                    "include_peers":ids(&f.include_peers),"pinned_peers":ids(&f.pinned_peers)
                }),
                true,
            ),
            e::DialogFilter::Filter(f) => (
                &f.title,
                json!({
                    "contacts":f.contacts,"non_contacts":f.non_contacts,"groups":f.groups,
                    "broadcasts":f.broadcasts,"bots":f.bots,"exclude_read":f.exclude_read,
                    "exclude_archived":f.exclude_archived,"exclude_muted":f.exclude_muted,
                    "pinned_peers":ids(&f.pinned_peers),"include_peers":ids(&f.include_peers),
                    "exclude_peers":ids(&f.exclude_peers),"color":f.color,"emoticon":f.emoticon
                }),
                false,
            ),
        };
        crate::mirror::upsert(
            &tx,
            "folders",
            &[
                ("account", label.clone().into()),
                ("folder_id", (*fid).into()),
            ],
            &json!({"title":record::name(&title.text),"is_chatlist":shared,"filter":fields}),
        )?;
    }
    if op.operation != Operation::Triage(RenameFolder) {
        let include = matches!(op.operation, Operation::Triage(CreateFolder | FolderAdd));
        tx.execute("UPDATE chats SET folder_ids_json=(
            SELECT json_group_array(value) FROM (
                SELECT value FROM json_each(CASE WHEN json_valid(folder_ids_json) THEN folder_ids_json ELSE '[]' END)
                WHERE value!=?1 UNION ALL SELECT ?1 WHERE ?2
            )) WHERE account=?3 AND (?4 IS NULL OR chat_id=?4)",params![id,include,label,op.cid])?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) async fn change(
    op: &Mutation<'_>,
    target: Option<Target>,
    folder_id: Option<i32>,
    title: Option<String>,
) -> Result<i32> {
    let _guard = EDIT.lock().await;
    op.app.charge(&op.account.label, "dialogs", op.cid)?;
    let e::messages::DialogFilters::Filters(page) =
        op.account.client.invoke(&rpc::GetDialogFilters {}).await?;
    let mut filters = Filters::new();
    for filter in page.filters {
        let id = match &filter {
            e::DialogFilter::Default => continue,
            e::DialogFilter::Filter(f) => f.id,
            e::DialogFilter::Chatlist(f) => f.id,
        };
        ensure!(
            filters.insert(id, filter).is_none(),
            "DIALOG_STATE_UNAVAILABLE: duplicate folder ID"
        );
    }
    let id = if op.operation == Operation::Triage(CreateFolder) {
        let id = CUSTOM_FOLDER_IDS
            .into_iter()
            .find(|i| !filters.contains_key(i))
            .context("FOLDER_LIMIT: no unused folder ID")?;
        let chat = target.context("INVALID_ARGUMENT: create_folder requires chat")?;
        filters.insert(
            id,
            new_folder(id, plain_title(title)?, chat.peer.into()).into(),
        );
        id
    } else {
        let id = folder_id.context("INVALID_ARGUMENT: folder_id required")?;
        let item = filters
            .get_mut(&id)
            .context("FOLDER_NOT_FOUND: unknown folder")?;
        let e::DialogFilter::Filter(folder) = item else {
            bail!("UNSUPPORTED_FOLDER: shared chat lists cannot be edited")
        };
        if op.app.config.restricted() {
            check_scope(folder, op.account.user_id, |cid| {
                op.app.config.allows(cid, None)
            })?;
        }
        match op.operation {
            Operation::Triage(RenameFolder) => folder.title = plain_title(title)?,
            Operation::Triage(FolderAdd | FolderRemove) => membership(
                folder,
                op.account.user_id,
                target.context("INVALID_ARGUMENT: folder membership requires chat")?,
                op.operation == Operation::Triage(FolderAdd),
            )?,
            Operation::Triage(DeleteFolder) => {
                filters.remove(&id);
            }
            _ => bail!("INVALID_ARGUMENT: unknown folder action"),
        }
        id
    };
    op.toggle(&rpc::UpdateDialogFilter {
        id,
        filter: filters.get(&id).cloned(),
    })
    .await?;
    if !op.app.config.restricted() {
        cache(project(op, &filters, id));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: i64) -> Target {
        Target {
            cid: id,
            peer: PeerId::user(id).unwrap().to_ambient_ref(),
            topic: None,
            topic_top: None,
        }
    }

    #[test]
    fn membership_keeps_unrelated_settings_and_does_not_duplicate() -> Result<()> {
        let mut f = new_folder(2, plain_title(Some("Team".into()))?, user(10).peer.into());
        f.color = Some(3);
        f.emoticon = Some("☀️".into());
        f.exclude_peers.push(user(20).peer.into());
        membership(&mut f, 1, user(20), true)?;
        membership(&mut f, 1, user(20), true)?;
        assert_eq!(f.include_peers.len(), 2);
        assert!(f.exclude_peers.is_empty());
        membership(&mut f, 1, user(20), false)?;
        assert_eq!(f.include_peers.len(), 1);
        assert_eq!(f.color, Some(3));
        assert_eq!(f.emoticon.as_deref(), Some("☀️"));
        assert!(membership(&mut f, 1, user(10), false).is_err());
        Ok(())
    }

    #[test]
    fn full_scope_required_even_for_removed_or_excluded_peers() -> Result<()> {
        let mut f = new_folder(2, plain_title(Some("Team".into()))?, user(10).peer.into());
        f.pinned_peers.push(e::InputPeer::PeerSelf);
        assert!(check_scope(&f, 1, |cid| cid == 10).is_err());
        f.exclude_peers.push(user(20).peer.into());
        assert!(check_scope(&f, 1, |cid| cid != 20).is_err());
        check_scope(&f, 1, |_| true)?;
        f.groups = true;
        assert!(check_scope(&f, 1, |_| true).is_err());
        membership(&mut f, 1, user(10), false)?;
        assert!(f.exclude_peers.iter().any(|p| peer_id(p, 1) == Some(10)));
        Ok(())
    }
}
