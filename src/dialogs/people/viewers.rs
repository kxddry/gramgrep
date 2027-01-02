use super::*;
use f::stories::GetStoryViewsList;
use t::stories::StoryViewsList;

#[cfg(test)]
mod tests;

const PAGE: usize = 100;
const MAX_PAGES: usize = 5;

fn viewer(cfg: &crate::Config, peers: &Entities, view: e::StoryView) -> Option<Value> {
    let (peer, date, mut row) = match view {
        e::StoryView::View(x) => (
            PeerId::user(x.user_id)?.bot_api_dialog_id()?,
            Some(x.date),
            json!({"kind":"view","reaction":story_reaction(x.reaction.as_ref())}),
        ),
        e::StoryView::PublicRepost(x) => {
            let date = match &x.story {
                e::StoryItem::Item(s) => Some(s.date),
                e::StoryItem::Skipped(s) => Some(s.date),
                e::StoryItem::Deleted(_) => None,
            };
            (
                pid(&x.peer_id),
                date,
                json!({"kind":"public_repost","repost_story_id":x.story.id()}),
            )
        }
        e::StoryView::PublicForward(x) => {
            // The public destination identifies the message, not necessarily its author.
            let (chat, id, date) = parts(&x.message)?;
            (
                chat,
                Some(date),
                json!({"kind":"public_forward","message_id":id}),
            )
        }
    };
    if !cfg.allows(peer, None) {
        return None;
    }
    row["peer_id"] = json!(peer);
    row["date_utc"] = json!(date.filter(|d| *d > 0).map(iso));
    if let Some((_, card)) = peers.get(&peer) {
        row["name"] = card["title"].clone();
        row["username"] = card["username"].clone();
    }
    Some(row)
}

pub(super) async fn list<F: Future<Output = Result<StoryViewsList>>>(
    app: &App,
    ac: &Account,
    a: &People,
    mut fetch: impl FnMut(GetStoryViewsList) -> F,
) -> Result<Output> {
    let id = a.story_id.context("INVALID_ARGUMENT: missing story_id")?;
    app.config.require(ac.user_id, None)?;
    let key = CursorScope::StoryViewers(ac.label.clone(), ac.user_id, id);
    let mut pos = app.dialog_cursors.load(&key, a.cursor.as_deref())?;
    let mut data = json!({"owner_id":ac.user_id,"story_id":id});
    let restricted = app.config.restricted();
    let mut partial = restricted;
    let max = a.limit();
    let mut rows = vec![];
    let mut scanned = 0;
    let mut next = None;
    let mut visible = None;
    'pages: for page in 0..MAX_PAGES {
        if page > 0 {
            app.charge(&ac.label, "default", None)?;
        }
        // Telegram only gives us a resume offset at the end of a page.
        // Once full, look ahead privately for the next allowed entry.
        let full = rows.len() == max;
        let limit = if full {
            PAGE
        } else {
            (max - rows.len()).min(PAGE)
        };
        let result = fetch(GetStoryViewsList {
            peer: e::InputPeer::PeerSelf,
            id,
            just_contacts: false,
            reactions_first: false,
            forwards_first: false,
            q: None,
            offset: pos.story_offset.clone(),
            limit: limit as i32,
        })
        .await?;
        ensure!(
            result.views.len() <= limit,
            "INVALID_RESPONSE: oversized story viewer page"
        );
        if !restricted {
            data["count"] = json!(result.count);
            data["views_count"] = json!(result.views_count);
            data["forwards_count"] = json!(result.forwards_count);
            data["reactions_count"] = json!(result.reactions_count);
            partial |= result.count < result.views_count;
        }
        session::warm(app, ac, &result.chats, &result.users).await?;
        let peers = entities(ac, result.chats, result.users);
        let n = result.views.len();
        for view in result.views {
            let Some(row) = viewer(&app.config, &peers, view) else {
                partial = true;
                continue;
            };
            if full {
                visible = Some(pos);
                break 'pages;
            }
            rows.push(row);
        }
        scanned += n;
        pos.seen += n;
        let Some(offset) = result.next_offset.filter(|s| !s.is_empty()) else {
            partial |= pos.seen < result.count.max(0) as usize;
            break;
        };
        ensure!(
            pos.story_offset != offset,
            "INVALID_CURSOR: repeated story viewer page"
        );
        pos.story_offset = offset;
        if !restricted && (rows.len() == max || page + 1 == MAX_PAGES) {
            next = Some(pos);
            break;
        }
    }
    let mut meta = app.dialog_cursors.page_meta(
        key,
        rows.len(),
        scanned,
        next,
        restricted.then_some(visible),
    );
    if partial {
        meta["partial"] = json!(true);
    }
    data["viewers"] = Value::Array(rows);
    Ok(Output::new(data).with_meta(meta))
}
