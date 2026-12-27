use crate::{Account, App, Output, session};
use anyhow::{Context, Result, bail, ensure};
use grammers_client::{
    media::{Document, Downloadable, Media},
    session::types::PeerId,
    tl,
};
use serde_json::{Value, json};

mod cache;
pub(crate) use cache::video_cache;
mod images;
mod sources;
const MIB: usize = 1024 * 1024;
const INVALID: &str = "INVALID_ARGUMENT: invalid media selection";
const NO_MEDIA: &str = "NO_MEDIA: no downloadable media";
const TOO_BIG: &str = "MEDIA_TOO_LARGE: preview input exceeds byte limit";

fn positive(v: &Value) -> Result<i32> {
    v.as_i64()
        .and_then(|i| i32::try_from(i).ok())
        .filter(|i| *i > 0)
        .context(INVALID)
}
fn focused(a: &Value) -> bool {
    ["at_sec", "start_sec", "end_sec", "frames"]
        .iter()
        .any(|k| !a[k].is_null())
}
fn validate(a: &Value, act: &str) -> Result<()> {
    ensure!(
        matches!(
            act,
            "info" | "view" | "sheet" | "inspect" | "download" | "transcribe"
        ),
        "{INVALID}"
    );
    let single = !a["msg_id"].is_null() || !a["story_id"].is_null();
    if focused(a) {
        ensure!(act == "inspect" && single, "{INVALID}")
    }
    if a["timestamps"] == true {
        ensure!(
            single && !focused(a) && matches!(act, "inspect" | "transcribe"),
            "{INVALID}"
        )
    }
    if a["force"] == true {
        ensure!(matches!(act, "inspect" | "transcribe"), "{INVALID}")
    }
    if !a["topic_id"].is_null() {
        positive(&a["topic_id"])?;
    }
    Ok(())
}
fn targets(a: &Value, act: &str) -> Result<(Vec<Value>, bool)> {
    let keys = [
        "msg_id",
        "story_id",
        "profile_photo_index",
        "msg_ids",
        "story_ids",
        "targets",
    ];
    let mut selected = keys.iter().filter(|k| !a[**k].is_null());
    let key = *selected.next().context(INVALID)?;
    ensure!(selected.next().is_none(), "{INVALID}");
    let batch = key.ends_with('s');
    let mut items = if batch {
        let limit = match act {
            "info" => 30,
            "transcribe" => 10,
            "sheet" => 16,
            _ => bail!("{INVALID}"),
        };
        let list = a[key].as_array().context(INVALID)?;
        ensure!((1..=limit).contains(&list.len()), "{INVALID}");
        list.iter()
            .map(|id| match key {
                "targets" => id.clone(),
                "msg_ids" => json!({"msg_id":id}),
                _ => json!({"story_id":id}),
            })
            .collect()
    } else {
        vec![json!({(key):a[key]})]
    };
    for item in &mut items {
        ensure!(
            item.as_object().context(INVALID)?.keys().all(|k| matches!(
                k.as_str(),
                "chat" | "account" | "topic_id" | "msg_id" | "story_id" | "profile_photo_index"
            )),
            "{INVALID}"
        );
        if item["chat"].is_null() {
            item["chat"] = a["chat"].clone()
        }
        ensure!(
            item["chat"].is_i64() || item["chat"].is_string(),
            "{INVALID}"
        );
        ensure!(
            item["account"].is_null()
                || item["account"]
                    .as_str()
                    .is_some_and(|s| !matches!(s, "all" | "*" | "")),
            "{INVALID}"
        );
        ensure!(
            keys[..3].iter().filter(|k| !item[**k].is_null()).count() == 1,
            "{INVALID}"
        );
        for k in ["msg_id", "story_id"] {
            if !item[k].is_null() {
                positive(&item[k])?;
            }
        }
        if !item["profile_photo_index"].is_null() {
            item["profile_photo_index"].as_u64().context(INVALID)?;
        }
        if !a["topic_id"].is_null() {
            ensure!(
                item["topic_id"].is_null() || item["topic_id"] == a["topic_id"],
                "{INVALID}"
            );
            item["topic_id"] = a["topic_id"].clone();
        }
        if !item["topic_id"].is_null() {
            positive(&item["topic_id"])?;
            ensure!(!item["msg_id"].is_null(), "{INVALID}")
        }
    }
    Ok((items, batch))
}

struct Source {
    chat: i64,
    id: i32,
    media: Media,
    info: Value,
}
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .collect()
}
fn document(m: &Media) -> Option<&Document> {
    match m {
        Media::Document(d) => Some(d),
        Media::Sticker(s) => Some(&s.document),
        _ => None,
    }
}
impl Source {
    fn new(chat: i64, id: i32, media: Media, caption: &str, mut info: Value) -> Result<Self> {
        let (target, index) = match id.cmp(&0) {
            std::cmp::Ordering::Less => ("story", json!(-id)),
            std::cmp::Ordering::Greater => ("message", json!(id)),
            _ => ("profile_photo", info["profile_photo_index"].clone()),
        };
        info["target_type"] = json!(target);
        info["target"] = json!(format!("{target}_{index}"));
        info["chat_id"] = json!(chat);
        if !caption.is_empty() {
            info["caption"] = json!(clean(caption))
        }
        if let Some(d) = document(&media) {
            let Some(tl::enums::Document::Document(raw)) = &d.raw.document else {
                bail!("{NO_MEDIA}")
            };
            let mime = d.mime_type().unwrap_or("application/octet-stream");
            let mut kind = if matches!(media, Media::Sticker(_)) {
                "sticker"
            } else if d.is_animated() {
                "animation"
            } else if mime.starts_with("video/") {
                "video"
            } else if mime.starts_with("audio/") {
                "audio"
            } else {
                "document"
            };
            for attr in &raw.attributes {
                match attr {
                    tl::enums::DocumentAttribute::Audio(a) => {
                        kind = if a.voice { "voice" } else { "audio" }
                    }
                    tl::enums::DocumentAttribute::Video(v) if v.round_message => {
                        kind = "video_note"
                    }
                    _ => (),
                }
            }
            info["type"] = json!(kind);
            info["source_id"] = json!(raw.id);
            info["mime_type"] = json!(clean(mime));
            if let Some(name) = d.name() {
                info["filename"] = json!(clean(name))
            }
            if let Some(duration) = d.duration() {
                info["duration"] = json!(duration)
            }
            if let Some((w, h)) = d.resolution() {
                info["width"] = json!(w);
                info["height"] = json!(h)
            }
        } else if let Media::Photo(p) = &media {
            ensure!(p.raw.photo.is_some(), "{NO_MEDIA}");
            info["type"] = json!("photo");
            info["mime_type"] = json!("image/jpeg");
            info["source_id"] = json!(p.id());
        } else {
            info["type"] = json!(match &media {
                Media::Poll(_) => "poll",
                Media::Contact(_) => "contact",
                Media::WebPage(_) => "webpage",
                Media::Dice(_) => "dice",
                Media::Venue(_) => "venue",
                _ => "geo",
            });
        }
        if let Some(size) = media.size() {
            info["size"] = json!(size)
        }
        Ok(Self {
            chat,
            id,
            media,
            info,
        })
    }
}
async fn bytes(account: &Account, media: &impl Downloadable, cap: usize) -> Result<Vec<u8>> {
    ensure!(media.size().is_none_or(|n| n <= cap), "{TOO_BIG}");
    ensure!(
        media.to_raw_input_location().is_some() || media.to_data().is_some(),
        "{NO_MEDIA}"
    );
    let mut it = account.client.iter_download(media);
    let mut buf = Vec::new();
    while let Some(chunk) = it.next().await? {
        ensure!(chunk.len() <= cap - buf.len(), "{TOO_BIG}");
        buf.extend_from_slice(&chunk);
    }
    ensure!(!buf.is_empty(), "DOWNLOAD_FAILED: empty media");
    Ok(buf)
}

#[cfg(any(unix, windows))]
async fn download(app: &App, account: &Account, s: &Source, a: &Value) -> Result<Output> {
    use tokio::io::AsyncWriteExt;
    ensure!(s.media.to_raw_input_location().is_some(), "{NO_MEDIA}");
    let ext = mime_guess::get_mime_extensions_str(s.info["mime_type"].as_str().unwrap_or(""))
        .and_then(|xs| xs.first())
        .copied()
        .unwrap_or("bin");
    let fallback = format!("media.{ext}");
    let name: String = s.info["filename"]
        .as_str()
        .unwrap_or(&fallback)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || ".-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(140)
        .collect();
    let name = format!(
        "{}_{}_{}",
        s.chat,
        s.info["target"].as_str().context(INVALID)?,
        name
    );
    app.audit("media", &account.label, s.chat, "download")?;
    let stage =
        crate::transfer::Stage::new(&app.config, a["subdir"].as_str().unwrap_or(""), &name)?;
    let mut file = tokio::fs::File::from_std(stage.file.try_clone()?);
    let mut it = account.client.iter_download(&s.media);
    let mut size = 0usize;
    while let Some(chunk) = it.next().await? {
        size += chunk.len();
        ensure!(
            s.media.size().is_none_or(|n| size <= n),
            "DOWNLOAD_FAILED: inconsistent size"
        );
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    ensure!(
        size > 0 && s.media.size().is_none_or(|n| size == n),
        "DOWNLOAD_FAILED: incomplete transfer"
    );
    let cfg = app.config.clone();
    let path = tokio::task::spawn_blocking(move || stage.commit(&cfg)).await??;
    Ok(Output::new(json!({"path":path,"size":size,"media":s.info})))
}
fn merge(to: &mut Value, from: Value) {
    if let Value::Object(fields) = from {
        to.as_object_mut().unwrap().extend(fields);
    }
}
async fn process(app: &App, account: &Account, s: Source, a: &Value, act: &str) -> Result<Output> {
    if act == "info" {
        return Ok(Output::new(s.info));
    }
    if act == "download" {
        #[cfg(any(unix, windows))]
        return download(app, account, &s, a).await;
        #[cfg(not(any(unix, windows)))]
        bail!("DOWNLOAD_DISABLED: descriptor sandbox unavailable");
    }
    let kind = s.info["type"].as_str().context(NO_MEDIA)?;
    let mime = s.info["mime_type"].as_str().context(NO_MEDIA)?.to_owned();
    let video = mime.starts_with("video/")
        || mime == "image/gif"
        || matches!(kind, "video" | "video_note" | "animation");
    let speech = video || matches!(kind, "audio" | "voice");
    ensure!(!focused(a) || video, "{INVALID}");
    ensure!(
        speech || !(act == "transcribe" || a["timestamps"] == true),
        "{INVALID}"
    );
    let mut out = Output::new(s.info.clone());
    if act == "sheet" || act == "view" || (!video && mime.starts_with("image/")) {
        let edge = if act == "sheet" { images::TILE } else { 1280 };
        let buf = if act == "sheet" && !mime.starts_with("image/") {
            let thumb = document(&s.media)
                .context(NO_MEDIA)?
                .thumbs()
                .into_iter()
                .max_by_key(|t| t.size())
                .context(NO_MEDIA)?;
            bytes(account, &thumb, 15 * MIB).await?
        } else {
            ensure!(
                mime.starts_with("image/"),
                "NOT_IMAGE: use inspect for video"
            );
            bytes(
                account,
                &s.media,
                if act == "sheet" { 15 * MIB } else { 20 * MIB },
            )
            .await?
        };
        let (jpeg, w, h) = images::preview(app, buf, edge).await?;
        if act != "sheet" {
            out.data["media"] = s.info;
            out.data["width"] = json!(w);
            out.data["height"] = json!(h);
            out.data["bytes"] = json!(jpeg.len());
        }
        out.images.push(jpeg);
        return Ok(out);
    }
    let source = s.info["source_id"].as_i64().context(NO_MEDIA)?;
    let cached = if speech && a["force"] != true {
        app.mirror
            .transcript(&account.label, s.chat, s.id, source)?
            .filter(|t| {
                t["text"].as_str().is_some_and(|s| !s.trim().is_empty())
                    && (a["timestamps"] != true
                        || t["segments"].as_array().is_some_and(|x| !x.is_empty()))
            })
    } else {
        None
    };
    let grid = act == "inspect" && video;
    if speech && !grid && cached.is_none() {
        ensure!(
            app.config
                .get("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY")
                .is_some(),
            "TRANSCRIBE_UNCONFIGURED: missing speech key"
        );
    }
    let buf = if grid {
        let need_audio = !focused(a)
            && cached.is_none()
            && app
                .config
                .get("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY")
                .is_some();
        let (preview, buf, hit) = match cache::video(app, account, &s, a, source, need_audio).await
        {
            Ok(value) => value,
            Err(error) if !focused(a) && a["timestamps"] != true => {
                let detail = crate::failure(&error)["error"].clone();
                if !matches!(
                    detail["code"].as_str(),
                    Some(
                        "FFMPEG_UNAVAILABLE"
                            | "VIDEO_UNSUPPORTED"
                            | "VIDEO_DECODE_FAILED"
                            | "VIDEO_FRAME_UNAVAILABLE"
                    )
                ) {
                    return Err(error);
                }
                let Some(thumb) = document(&s.media)
                    .and_then(|d| d.thumbs().into_iter().max_by_key(|t| t.size()))
                else {
                    return Err(error);
                };
                let buf = bytes(account, &thumb, 15 * MIB).await?;
                let (jpeg, w, h) = images::preview(app, buf, 1280).await?;
                out.images.push(jpeg);
                out.data["video_frames_skipped"] = detail;
                out.data["thumbnail"] = json!({"width":w,"height":h});
                out.meta["truncated"] = json!(true);
                return Ok(out);
            }
            Err(e) => return Err(e),
        };
        merge(&mut out.data, preview.data);
        out.data["video_cached"] = json!(hit);
        out.images = preview.images;
        out.meta = preview.meta;
        buf
    } else if cached.is_none() {
        bytes(account, &s.media, 25 * MIB).await?
    } else {
        vec![]
    };
    if !speech {
        let name = s.info["filename"].as_str().unwrap_or("").to_owned();
        let permit = app.decoder.clone().acquire_owned().await?;
        let mut doc = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            crate::preview::document(&buf, &name, &mime)
        })
        .await??;
        if let Some(truncated) = doc.as_object_mut().and_then(|o| o.remove("truncated")) {
            out.meta["truncated"] = truncated;
        }
        merge(&mut out.data, doc);
    } else if grid && out.data["has_audio"] == false {
        out.data["transcribe_skipped"] = json!("no_audio");
    } else if focused(a) {
        out.data["transcribe_skipped"] = json!("visual_only");
        if let Some(t) = cached
            && let Some(segments) = t["segments"].as_array()
        {
            let at = a["at_sec"].as_f64();
            let start = at.or_else(|| a["start_sec"].as_f64()).unwrap_or_default();
            let end = a["end_sec"].as_f64().unwrap_or(f64::INFINITY);
            let selected: Vec<_> = segments
                .iter()
                .filter(|v| {
                    v["end"].as_f64().is_some_and(|e| e > start)
                        && v["start"]
                            .as_f64()
                            .is_some_and(|b| if at.is_some() { b <= start } else { b < end })
                })
                .collect();
            if !selected.is_empty() {
                out.data["segments"] = json!(selected);
                out.data["cached"] = json!(true);
            }
        }
    } else if let Some(t) = cached {
        out.data["cached"] = json!(true);
        let telegram = a["timestamps"] != true
            && app.config.get("TELEGRAM_TRANSCRIBE_PRIORITY") == Some("telegram")
            && t["telegram_text"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty());
        out.data["transcript"] = if telegram {
            t["telegram_text"].clone()
        } else {
            t["text"].clone()
        };
        out.data["model"] = if telegram {
            json!("telegram")
        } else {
            t["model"].clone()
        };
        if a["timestamps"] == true {
            out.data["segments"] = t["segments"].clone();
        }
    } else {
        match crate::speech::transcribe(app, account, s.chat, s.id, source, &buf, &mime, a).await {
            Ok(t) => merge(&mut out.data, t),
            Err(e) if grid => out.data["transcribe_error"] = crate::failure(&e)["error"].clone(),
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

pub async fn run(app: &App, account: &Account, a: &Value) -> Result<Output> {
    let act = a["action"].as_str().unwrap_or("info");
    validate(a, act)?;
    ensure!(
        act != "download" || app.config.allow_download,
        "DOWNLOAD_DISABLED: explicit media grant required"
    );
    let feed = matches!(a["chat"].as_str(), Some("feed" | "stories_feed"));
    let dates = !a["from_date"].is_null() || !a["to_date"].is_null();
    let mut cursor = None;
    let mut work = Vec::new();
    let mut batch = act == "sheet";
    let source = if feed || dates {
        ensure!(
            [
                "msg_id",
                "story_id",
                "profile_photo_index",
                "msg_ids",
                "story_ids",
                "targets"
            ]
            .iter()
            .all(|k| a[k].is_null()),
            "{INVALID}"
        );
        let limit = a["limit"].as_u64().unwrap_or(16);
        ensure!(
            (1..=if act == "info" { 50 } else { 16 }).contains(&limit),
            "{INVALID}"
        );
        let sources = if feed {
            ensure!(
                !dates && a["topic_id"].is_null() && matches!(act, "sheet" | "info"),
                "{INVALID}"
            );
            let (items, next) = sources::feed(app, account, limit as usize, &a["cursor"]).await?;
            cursor = next;
            items
        } else {
            ensure!(act == "sheet" && !a["chat"].is_null(), "{INVALID}");
            let (items, next) = sources::photos(app, account, a, limit as usize).await?;
            cursor = next;
            items
        };
        batch = true;
        for s in sources {
            work.push((s.info.clone(), Some(Ok(s))))
        }
        if feed { "stories_feed" } else { "chat_photos" }
    } else {
        ensure!(a["cursor"].is_null(), "{INVALID}");
        let (items, multiple) = targets(a, act)?;
        batch |= multiple;
        if act == "sheet" && !a["profile_photo_index"].is_null() {
            let limit = a["limit"].as_u64().unwrap_or(16);
            ensure!((1..=16).contains(&limit), "{INVALID}");
            let peer = session::resolve(app, account, &a["chat"]).await?;
            app.config
                .require(peer.id.bot_api_dialog_id().context(INVALID)?, None)?;
            for s in sources::profiles(account, peer, a, limit as usize).await? {
                work.push((s.info.clone(), Some(Ok(s))));
            }
            "profile_photos"
        } else {
            for t in items {
                work.push((t, None))
            }
            "targets"
        }
    };
    let mut items = Vec::new();
    let mut errors = Vec::new();
    let mut tiles = Vec::new();
    let mut charged = std::collections::HashSet::from([account.label.clone()]);
    let total = work.len();
    let mut remaining = 0;
    for i in 0..total {
        let (mut t, ready) = std::mem::take(&mut work[i]);
        let label = t["account"].as_str().unwrap_or(&account.label).to_owned();
        t["account"] = json!(label);
        let result = async {
            let selected = if label == account.label {
                account
            } else {
                app.account(&label)?
            };
            if !charged.contains(&label) {
                app.charge(&label, "media", None)?;
                charged.insert(label.clone());
            }
            let s = match ready {
                Some(s) => s?,
                None => {
                    let mut group = vec![t.clone()];
                    let mut indices = vec![];
                    if t["profile_photo_index"].is_null() {
                        for (j, (other, _)) in work.iter().enumerate().skip(i + 1) {
                            if other["account"].as_str().unwrap_or(&account.label) == label
                                && other["chat"] == t["chat"]
                                && other["profile_photo_index"].is_null()
                                && other["msg_id"].is_null() == t["msg_id"].is_null()
                            {
                                group.push(other.clone());
                                indices.push(j);
                            }
                        }
                    }
                    if group.len() == 1 {
                        sources::fetch(app, selected, &t).await?
                    } else {
                        let results = match sources::group(app, selected, &group).await {
                            Ok(results) => results,
                            Err(e) => group
                                .iter()
                                .map(|_| Err(anyhow::anyhow!("{}", e)))
                                .collect(),
                        };
                        let mut results = results.into_iter();
                        let first = results.next().context(NO_MEDIA)?;
                        for (j, value) in indices.into_iter().zip(results) {
                            work[j].1 = Some(value)
                        }
                        first?
                    }
                }
            };
            process(app, selected, s, a, act).await
        }
        .await;
        if !batch {
            return result;
        }
        match result {
            Ok(mut out) => {
                out.data["account"] = json!(label);
                out.data["index"] = json!(i);
                if let Some(tile) = out.images.pop() {
                    tiles.push(tile);
                    out.data["tile"] = json!(tiles.len());
                }
                items.push(out.data);
            }
            Err(err) => {
                app.limits.observe(&label, &err);
                t["index"] = json!(i);
                t["error"] = crate::failure(&err)["error"].clone();
                let limited = t["error"]["retry_after_sec"].is_number()
                    || matches!(
                        t["error"]["code"].as_str(),
                        Some("FLOOD_WAIT" | "RATE_LIMITED")
                    );
                errors.push(t);
                if limited {
                    remaining = total - i - 1;
                    break;
                }
            }
        }
    }
    let mut out=Output::new(json!({"action":act,"source":source,"count":items.len(),"items":items,"errors":errors,"rate_limited_remaining":remaining}))
        .with_meta(json!({"returned":items.len(),"scanned":total-remaining,"truncated":cursor.is_some()||remaining>0}));
    if let Some(next) = cursor {
        out.meta["next_cursor"] = json!(next)
    }
    if !tiles.is_empty() {
        images::sheet(app, &mut out, tiles).await?
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_targets() {
        let a = json!({"topic_id":5,"chat":-7,"msg_ids":[1,2]});
        let (items, batch) = targets(&a, "info").unwrap();
        assert!(batch);
        assert_eq!(items[1], json!({"chat":-7,"msg_id":2,"topic_id":5}));
        for invalid in [
            json!({"story_id":1}),
            json!({"msg_id":1,"topic_id":6}),
            json!({"msg_id":0}),
            json!({"msg_id":2147483648i64}),
            json!({"msg_id":1,"force":true}),
            json!({"msg_id":1,"story_id":2}),
        ] {
            assert!(
                targets(
                    &json!({"topic_id":5,"chat":-7,"targets":[invalid]}),
                    "sheet"
                )
                .is_err()
            )
        }
    }
    #[test]
    fn batch_limits_and_focus() {
        for (act, max) in [("info", 30), ("sheet", 16), ("transcribe", 10)] {
            assert!(targets(&json!({"chat":42,"story_ids":vec![1;max]}), act).is_ok());
            assert!(targets(&json!({"chat":42,"story_ids":vec![1;max+1]}), act).is_err());
        }
        for k in ["at_sec", "start_sec", "end_sec", "frames"] {
            let a = json!({"msg_id":1,(k):0,"force":true});
            assert!(focused(&a));
            assert!(validate(&a, "inspect").is_ok());
            assert!(validate(&a, "transcribe").is_err());
        }
    }
}
