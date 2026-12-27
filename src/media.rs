use crate::{Account, App, Output, session};
use anyhow::{Context, Result, bail, ensure};
use grammers_client::{
    media::{Document, Downloadable, Media},
    session::types::PeerId,
    tl,
};
use serde_json::{Value, json};

mod cache;
pub(crate) use cache::VideoCache;
mod images;
mod sources;
const MIB: usize = 1024 * 1024;
const INVALID: &str = "INVALID_ARGUMENT: invalid media selection";
const NO_MEDIA: &str = "NO_MEDIA: no downloadable media";
const TOO_BIG: &str = "MEDIA_TOO_LARGE: preview input exceeds byte limit";
const TEMPORARY: &str = "TEMPORARY_MEDIA: disappearing media only supports local previews";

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
        ensure!(act == "inspect" && single, "{INVALID}");
        crate::preview::validate_video(a)?;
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
    ensure!(a["subdir"].is_null() || act == "download", "{INVALID}");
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
            item["profile_photo_index"]
                .as_u64()
                .and_then(|i| i32::try_from(i).ok())
                .context(INVALID)?;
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
fn document(m: &Media) -> Option<&Document> {
    match m {
        Media::Document(d) => Some(d),
        Media::Sticker(s) => Some(&s.document),
        _ => None,
    }
}
impl Source {
    fn temporary(&self) -> bool {
        !self.info["ttl_period"].is_null() || !self.info["ttl_seconds"].is_null()
    }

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
            info["caption"] = json!(crate::record::text(caption))
        }
        if let Some(d) = document(&media) {
            let Some(tl::enums::Document::Document(raw)) = &d.raw.document else {
                bail!("{NO_MEDIA}")
            };
            ensure!(usize::try_from(raw.size).is_ok(), NO_MEDIA);
            let mime = raw
                .mime_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let mime = if mime.is_empty() {
                "application/octet-stream"
            } else {
                &mime
            };
            let mut kind = if matches!(media, Media::Sticker(_)) {
                "sticker"
            } else if d.is_animated() {
                "animation"
            } else if d.raw.round {
                "video_note"
            } else if d.raw.video || mime.starts_with("video/") {
                "video"
            } else if d.raw.voice {
                "voice"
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
                    tl::enums::DocumentAttribute::Video(_) if kind == "document" => kind = "video",
                    _ => (),
                }
            }
            info["type"] = json!(kind);
            if let Some(ttl) = d.raw.ttl_seconds {
                info["ttl_seconds"] = json!(ttl);
            } else if info["ttl_period"].is_null() && raw.id != 0 {
                info["source_id"] = json!(raw.id);
            }
            info["mime_type"] = json!(crate::record::name(mime));
            if let Some(name) = d.name() {
                info["filename"] = json!(crate::record::name(name))
            }
            if let Some(duration) = d.duration() {
                info["duration"] = json!(duration)
            }
            if let Some((w, h)) = d.resolution() {
                info["width"] = json!(w);
                info["height"] = json!(h)
            }
        } else if let Media::Photo(p) = &media {
            ensure!(
                matches!(p.raw.photo, Some(tl::enums::Photo::Photo(_))),
                "{NO_MEDIA}"
            );
            info["type"] = json!("photo");
            info["mime_type"] = json!("image/jpeg");
            if let Some(ttl) = p.ttl_seconds() {
                info["ttl_seconds"] = json!(ttl);
            } else if info["ttl_period"].is_null() && p.id() != 0 {
                info["source_id"] = json!(p.id());
            }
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
fn complete(size: usize, expected: Option<usize>) -> Result<()> {
    ensure!(
        size > 0 && expected.is_none_or(|n| size == n),
        "DOWNLOAD_FAILED: incomplete transfer"
    );
    Ok(())
}

async fn bytes(account: &Account, media: &impl Downloadable, cap: usize) -> Result<Vec<u8>> {
    let expected = media.size();
    ensure!(expected.is_none_or(|n| n <= cap), "{TOO_BIG}");
    if let Some(data) = media.to_data() {
        ensure!(data.len() <= cap, TOO_BIG);
        complete(data.len(), expected)?;
        return Ok(data);
    }
    ensure!(media.to_raw_input_location().is_some(), NO_MEDIA);
    let mut it = account.client.iter_download(media);
    let mut buf = Vec::with_capacity(expected.unwrap_or_default());
    while let Some(chunk) = it.next().await? {
        ensure!(chunk.len() <= cap - buf.len(), "{TOO_BIG}");
        buf.extend_from_slice(&chunk);
    }
    complete(buf.len(), expected)?;
    Ok(buf)
}

#[cfg(any(unix, windows))]
async fn download(app: &App, account: &Account, s: &Source, a: &Value) -> Result<Output> {
    use tokio::io::AsyncWriteExt;
    ensure!(s.media.to_raw_input_location().is_some(), "{NO_MEDIA}");
    let expected = s
        .media
        .size()
        .filter(|&size| size > 0)
        .context("DOWNLOAD_FAILED: missing media size")?;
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
        size = size
            .checked_add(chunk.len())
            .context("DOWNLOAD_FAILED: size overflow")?;
        ensure!(size <= expected, "DOWNLOAD_FAILED: inconsistent size");
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    complete(size, Some(expected))?;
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
        ensure!(!s.temporary(), TEMPORARY);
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
    if act == "view" || (!speech && mime.starts_with("image/")) {
        ensure!(
            mime.starts_with("image/"),
            "NOT_IMAGE: use inspect for video"
        );
        let buf = bytes(account, &s.media, 20 * MIB).await?;
        let (jpeg, w, h) = images::preview(app, buf).await?;
        out.data["media"] = s.info;
        out.data["width"] = json!(w);
        out.data["height"] = json!(h);
        out.data["bytes"] = json!(jpeg.len());
        out.images.push(jpeg);
        return Ok(out);
    }
    let source = document(&s.media).context(NO_MEDIA)?.id();
    ensure!(source != 0, NO_MEDIA);
    let grid = act == "inspect" && video;
    let temporary = s.temporary();
    ensure!(
        !temporary || !speech || (grid && a["timestamps"] != true),
        TEMPORARY
    );
    let cached = if speech && !temporary && a["force"] != true {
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
    if speech && !grid && cached.is_none() {
        ensure!(
            app.config
                .get("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY")
                .is_some(),
            "TRANSCRIBE_UNCONFIGURED: missing speech key"
        );
    }
    let buf = if grid {
        let need_audio = !temporary
            && !focused(a)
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
                let (jpeg, w, h) = images::preview(app, buf).await?;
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
    } else if temporary {
        out.data["transcribe_skipped"] = json!("temporary_media");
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

fn group_failure(error: anyhow::Error, count: usize) -> Vec<Result<Source>> {
    // Keep the original error for rate-limit accounting and retry_after_sec.
    // Subsequent items only need the public details of a non-rate-limit error.
    let detail = crate::failure(&error)["error"].take();
    let code = detail["code"].as_str().unwrap_or("REQUEST_FAILED");
    let message = detail["message"].as_str().unwrap_or_default();
    std::iter::once(Err(error))
        .chain((1..count).map(|_| Err(anyhow::anyhow!("{code}: {message}"))))
        .collect()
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
        ensure!(
            a["cursor"].is_null()
                && (a["limit"].is_null()
                    || (act == "sheet" && !a["profile_photo_index"].is_null())),
            "{INVALID}"
        );
        let (items, multiple) = targets(a, act)?;
        batch |= multiple;
        if act == "sheet" && !a["profile_photo_index"].is_null() {
            let limit = a["limit"].as_u64().unwrap_or(16);
            ensure!((1..=16).contains(&limit), "{INVALID}");
            let peer = session::resolve(app, account, &a["chat"]).await?;
            app.config
                .require(peer.id.bot_api_dialog_id().context(INVALID)?, None)?;
            for s in sources::profiles(app, account, peer, a, limit as usize).await? {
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
        let selected = if label == account.label {
            Ok(account.clone())
        } else {
            app.account(&label)
        };
        let result = match selected {
            Err(error) => Err(error),
            Ok(ref selected) => async {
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
                                Err(e) => group_failure(e, group.len()),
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
                if act == "sheet" {
                    tiles.push(images::tile(app, selected, &s).await?);
                    let mut out = Output::new(s.info);
                    out.data["tile"] = json!(tiles.len());
                    return Ok(out);
                }
                process(app, selected, s, a, act).await
            }
            .await
            .inspect_err(|error| app.rpc_error(selected, error)),
        };
        if !batch {
            return result;
        }
        match result {
            Ok(mut out) => {
                out.data["account"] = json!(label);
                out.data["index"] = json!(i);
                items.push(out.data);
            }
            Err(err) => {
                t["index"] = json!(i);
                t["error"] = crate::failure(&err)["error"].clone();
                let limited = matches!(err.downcast_ref::<grammers_client::InvocationError>(),
                    Some(grammers_client::InvocationError::Rpc(rpc)) if rpc.code == 420)
                    || t["error"]["retry_after_sec"].is_number()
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
    fn recording(ttl_seconds: Option<i32>, info: Value) -> Result<Source> {
        use tl::types as t;
        let doc = t::Document {
            id: 55,
            access_hash: 9,
            file_reference: vec![],
            date: 0,
            mime_type: "Audio/OGG; codecs=opus".into(),
            size: 512,
            thumbs: None,
            video_thumbs: None,
            dc_id: 2,
            attributes: vec![],
        };
        let media = t::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: false,
            round: false,
            voice: true,
            document: Some(doc.into()),
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds,
        };
        Source::new(
            10,
            42,
            Media::Document(Document::from_raw_media(media)),
            "",
            info,
        )
    }

    #[tokio::test]
    async fn disappearing_media_stays_out_of_transfers_and_transcripts() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [("TELEGRAM_EXPOSED_TOOLS".into(), "all".into())].into(),
            &root.path().join("test.env"),
        )?;
        let app = App::start(cfg, true).await?;
        let account = Account::offline("default", 77);
        let regular = recording(None, json!({}))?;
        assert_eq!(regular.info["source_id"], 55);
        assert_eq!(regular.info["type"], "voice");
        assert_eq!(regular.info["mime_type"], "audio/ogg");
        for action in ["download", "transcribe", "inspect"] {
            for source in [
                recording(Some(15), json!({}))?,
                recording(None, json!({"ttl_period":60}))?,
            ] {
                assert!(source.info.get("source_id").is_none());
                let err = process(&app, &account, source, &json!({}), action)
                    .await
                    .err()
                    .unwrap();
                assert_eq!(err.to_string(), TEMPORARY);
            }
        }
        Ok(())
    }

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
            let a = json!({"msg_id":1,(k):2,"force":true});
            assert!(focused(&a));
            assert!(validate(&a, "inspect").is_ok());
            assert!(validate(&a, "transcribe").is_err());
        }
        for args in [
            json!({"msg_id":1,"at_sec":-1}),
            json!({"msg_id":1,"frames":0}),
            json!({"msg_id":1,"end_sec":0}),
            json!({"msg_id":1,"start_sec":2,"at_sec":3}),
            json!({"msg_id":1,"subdir":"ignored"}),
        ] {
            assert!(validate(&args, "inspect").is_err());
        }
    }

    #[test]
    fn incomplete_downloads_are_not_previewed() {
        assert!(complete(0, None).is_err());
        assert!(complete(7, Some(8)).is_err());
        assert!(complete(9, Some(8)).is_err());
        assert!(complete(8, Some(8)).is_ok());
        assert!(complete(8, None).is_ok());
    }

    #[test]
    fn group_rpc_errors_keep_the_flood_wait() {
        let rpc = tl::types::RpcError {
            error_code: 420,
            error_message: "FLOOD_WAIT_31".into(),
        };
        let errors = group_failure(grammers_client::InvocationError::Rpc(rpc.into()).into(), 2);
        assert_eq!(errors.len(), 2);
        let error = errors[0].as_ref().err().unwrap();
        let limits = crate::rate::Limits::default();
        limits.observe("a", error);
        assert!(limits.charge("a", "media", None).is_err());
        assert_eq!(crate::failure(error)["error"]["retry_after_sec"], 31);
    }
}
