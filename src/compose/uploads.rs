use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    path::Path,
    pin::Pin,
    sync::{Arc, LazyLock, Mutex},
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    task::JoinHandle,
};

const MAX_ACTIVE: usize = 8;
const IDLE: Duration = Duration::from_secs(300);
const INVALID: &str = "INVALID_UPLOAD: expired, in use, consumed or changed upload";
pub(super) fn paths(a: &Value) -> Result<Vec<&str>> {
    let paths = match (&a["file_path"], &a["file_paths"]) {
        (Value::Null, Value::Null) => vec![],
        (Value::String(p), Value::Null) => vec![p.as_str()],
        (Value::Null, Value::Array(v)) if (2..=10).contains(&v.len()) => v
            .iter()
            .map(|p| p.as_str().context("INVALID_ARGUMENT: invalid album path"))
            .collect::<Result<Vec<_>>>()?,
        _ => bail!("INVALID_ARGUMENT: use file_path or 2-10 file_paths"),
    };
    ensure!(
        paths.iter().all(|p| !p.trim().is_empty()),
        "INVALID_ARGUMENT: empty path"
    );
    let mode = a["file_mode"].as_str().unwrap_or("auto");
    ensure!(
        matches!(mode, "auto" | "video" | "document"),
        "INVALID_ARGUMENT: unknown file_mode"
    );
    ensure!(
        !paths.is_empty() || mode == "auto" && a["upload_id"].is_null(),
        "INVALID_ARGUMENT: attachment required"
    );
    ensure!(
        a["voice_note"] != true
            || paths.len() == 1
                && mode == "auto"
                && matches!(
                    Path::new(paths[0])
                        .extension()
                        .and_then(|v| v.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "ogg" | "opus" | "oga"
                ),
        "INVALID_ARGUMENT: voice_note requires one OGG/Opus file"
    );
    Ok(paths)
}

#[derive(Default)]
pub(super) struct Staged {
    pub media: Vec<e::InputMedia>,
    pub videos: Vec<Value>,
}

#[derive(Default, Clone, Copy)]
struct Progress {
    index: usize,
    bytes: usize,
    total: usize,
}
type Shared = Arc<Mutex<Progress>>;
struct Reader {
    file: tokio::fs::File,
    progress: Shared,
}
impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let old = buf.filled().len();
        let res = Pin::new(&mut self.file).poll_read(cx, buf);
        self.progress.lock().unwrap().bytes += buf.filled().len() - old;
        res
    }
}
type Scope = [u8; 32];
struct Ticket {
    scope: Scope,
    task: JoinHandle<Result<Staged>>,
    progress: Shared,
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.task.abort();
    }
}
struct Slot {
    scope: Scope,
    idle: Option<Ticket>,
    generation: u64,
}
static ACTIVE: LazyLock<Mutex<HashMap<String, Slot>>> = LazyLock::new(Default::default);
// A live call owns the task exclusively. Cancellation removes the reservation and aborts staging.
struct Lease {
    token: String,
    ticket: Option<Ticket>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.ticket.is_some() {
            ACTIVE.lock().unwrap().remove(&self.token);
        }
    }
}
impl Lease {
    fn acquire(token: Option<&str>, scope: Scope, start: impl FnOnce() -> Ticket) -> Result<Self> {
        let mut active = ACTIVE.lock().unwrap();
        if let Some(token) = token {
            let ticket = active
                .get_mut(token)
                .filter(|s| s.scope == scope)
                .and_then(|s| s.idle.take())
                .context(INVALID)?;
            return Ok(Self {
                token: token.to_owned(),
                ticket: Some(ticket),
            });
        }
        ensure!(
            !active.values().any(|s| s.scope == scope),
            "UPLOAD_IN_PROGRESS: use original upload_id"
        );
        ensure!(
            active.len() < MAX_ACTIVE,
            "UPLOAD_BUSY: finish another transfer first"
        );
        let token = uuid::Uuid::new_v4().simple().to_string();
        let ticket = start();
        active.insert(
            token.clone(),
            Slot {
                scope: ticket.scope,
                idle: None,
                generation: 0,
            },
        );
        Ok(Self {
            token,
            ticket: Some(ticket),
        })
    }
    fn pause(mut self) -> Value {
        let token = self.token.clone();
        let ticket = self.ticket.take().unwrap();
        let p = *ticket.progress.lock().unwrap();
        let mut active = ACTIVE.lock().unwrap();
        let slot = active.get_mut(&token).unwrap();
        slot.idle = Some(ticket);
        slot.generation += 1;
        let generation = slot.generation;
        tokio::spawn(async move {
            tokio::time::sleep(IDLE).await;
            let mut active = ACTIVE.lock().unwrap();
            if active
                .get(&token)
                .is_some_and(|s| s.idle.is_some() && s.generation == generation)
            {
                active.remove(&token);
            }
        });
        json!({"sent":false,"status":"uploading","upload_id":self.token,"file_index":p.index,"uploaded_bytes":p.bytes,"file_bytes":p.total,"expires_in_sec":IDLE.as_secs(),"next":"Repeat send with identical arguments and this upload_id."})
    }
}
fn identity(file: &File) -> Result<Scope> {
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.len() > 0,
        "INVALID_ARGUMENT: empty or non-regular file"
    );
    let mut digest = Sha256::new();
    digest.update(m.len().to_le_bytes());
    digest.update(format!("{:?}", m.modified()?));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        digest.update(m.dev().to_le_bytes());
        digest.update(m.ino().to_le_bytes());
        digest.update(m.ctime().to_le_bytes());
        digest.update(m.ctime_nsec().to_le_bytes());
    }
    Ok(digest.finalize().into())
}
struct Source {
    file: File,
    name: String,
    stamp: Scope,
    size: usize,
    video: Option<probe::Video>,
}
pub(super) async fn prepare(
    app: &App,
    account: &Account,
    a: &Value,
    p: PeerRef,
    paths: Vec<&str>,
    started: std::time::Instant,
) -> Result<Result<Staged, Value>> {
    ensure!(
        app.config.allow_upload,
        "FILE_SEND_DISABLED: explicit send capability required"
    );
    let mut args = a.clone();
    args.as_object_mut().context(INVALID)?.remove("upload_id");
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&(
        &account.label,
        account.user_id,
        cid(p),
        args,
    ))?);
    let mut files = vec![];
    for path in paths {
        let file = crate::transfer::upload(&app.config, path)?;
        let name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .context("INVALID_ARGUMENT: invalid filename")?
            .to_owned();
        let stamp = identity(&file)?;
        digest.update(stamp);
        let size = file.metadata()?.len().try_into()?;
        files.push(Source {
            file,
            name,
            stamp,
            size,
            video: None,
        });
    }
    let scope = digest.finalize().into();
    let mode = a["file_mode"].as_str().unwrap_or("auto").to_owned();
    let voice = a["voice_note"] == true;
    let mut lease = Lease::acquire(a["upload_id"].as_str(), scope, || {
        let progress = Arc::new(Mutex::new(Progress {
            index: 1,
            bytes: 0,
            total: files[0].size,
        }));
        let task = tokio::spawn(stage(
            app.clone(),
            account.clone(),
            p,
            files,
            mode,
            voice,
            progress.clone(),
        ));
        Ticket {
            scope,
            task,
            progress,
        }
    })?;
    let secs = app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as f64;
    // Reserve time for confirmation and returning the continuation to the caller.
    let remaining = (secs - started.elapsed().as_secs_f64()).max(0.);
    let wait = Duration::from_secs_f64((remaining * 0.75).min(40.0));
    match tokio::time::timeout(wait, &mut lease.ticket.as_mut().unwrap().task).await {
        Ok(task) => Ok(Ok(task.context("UPLOAD_FAILED: staging stopped")??)),
        Err(_) => Ok(Err(lease.pause())),
    }
}
async fn stage(
    app: App,
    account: Account,
    p: PeerRef,
    mut files: Vec<Source>,
    mode: String,
    voice: bool,
    progress: Shared,
) -> Result<Staged> {
    let mut staged = Staged::default();
    let album = files.len() > 1;
    for src in &mut files {
        let mime = mime_guess::from_path(&src.name).first_or_octet_stream();
        if mode == "video" || mode == "auto" && mime.type_() == "video" {
            let _permit = app.decoder.acquire().await?;
            src.video = Some(probe::video(&mut src.file).await?);
        }
    }
    for (i, src) in files.iter_mut().enumerate() {
        *progress.lock().unwrap() = Progress {
            index: i + 1,
            bytes: 0,
            total: src.size,
        };
        let mut mime_type = mime_guess::from_path(&src.name)
            .first_or_octet_stream()
            .to_string();
        let mut attributes = vec![];
        let mut thumb = None;
        app.charge(&account.label, "upload", Some(cid(p)))?;
        if let Some(v) = src.video.as_mut() {
            mime_type = v.mime.into();
            src.name = Path::new(&src.name)
                .with_extension(if v.mime == "video/mp4" { "mp4" } else { "mov" })
                .to_string_lossy()
                .into_owned();
            attributes.push(v.attr.clone().into());
            if let Some(mut bytes) = v.thumb.as_deref() {
                let size = bytes.len();
                thumb = Some(
                    account
                        .client
                        .upload_stream(&mut bytes, size, "preview.jpg".into())
                        .await?
                        .raw,
                );
            }
            staged.videos.push(v.report(i + 1));
        } else if voice {
            let _permit = app.decoder.acquire().await?;
            attributes.push(probe::voice(&mut src.file).await.into());
            mime_type = "audio/ogg".into();
        }
        src.file.seek(SeekFrom::Start(0))?;
        let mut reader = Reader {
            file: tokio::fs::File::from_std(src.file.try_clone()?),
            progress: progress.clone(),
        };
        let file = account
            .client
            .upload_stream(&mut reader, src.size, src.name.clone())
            .await
            .context("UPLOAD_FAILED: file transfer failed")?
            .raw;
        let mut media =
            if mode == "auto" && matches!(mime_type.as_str(), "image/jpeg" | "image/png") {
                t::InputMediaUploadedPhoto {
                    file,
                    spoiler: false,
                    live_photo: false,
                    stickers: None,
                    ttl_seconds: None,
                    video: None,
                }
                .into()
            } else {
                attributes.push(
                    t::DocumentAttributeFilename {
                        file_name: src.name.clone(),
                    }
                    .into(),
                );
                t::InputMediaUploadedDocument {
                    file,
                    thumb,
                    mime_type,
                    attributes,
                    nosound_video: src.video.is_some(),
                    force_file: mode == "document",
                    spoiler: false,
                    stickers: None,
                    video_cover: None,
                    video_timestamp: None,
                    ttl_seconds: None,
                }
                .into()
            };
        if album {
            let uploaded = account
                .client
                .invoke(&rpc::UploadMedia {
                    business_connection_id: None,
                    peer: p.into(),
                    media,
                })
                .await?;
            if src.video.is_some() {
                let mut report = staged.videos.last().unwrap().clone();
                ensure!(
                    probe::verify(&mut report, &uploaded),
                    "VIDEO_MISMATCH: album not sent"
                );
            }
            media = reference(uploaded)?;
        }
        staged.media.push(media);
    }
    for src in files {
        ensure!(
            src.stamp == identity(&src.file)?,
            "UPLOAD_CHANGED: attachment changed during upload"
        )
    }
    Ok(staged)
}
fn reference(m: e::MessageMedia) -> Result<e::InputMedia> {
    match m {
        e::MessageMedia::Document(t::MessageMediaDocument {
            document: Some(e::Document::Document(d)),
            ..
        }) => Ok(t::InputMediaDocument {
            id: t::InputDocument {
                id: d.id,
                access_hash: d.access_hash,
                file_reference: d.file_reference,
            }
            .into(),
            spoiler: false,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
            query: None,
        }
        .into()),
        e::MessageMedia::Photo(t::MessageMediaPhoto {
            photo: Some(e::Photo::Photo(v)),
            ..
        }) => Ok(t::InputMediaPhoto {
            id: t::InputPhoto {
                id: v.id,
                access_hash: v.access_hash,
                file_reference: v.file_reference,
            }
            .into(),
            spoiler: false,
            live_photo: false,
            video: None,
            ttl_seconds: None,
        }
        .into()),
        _ => bail!("UPLOAD_FAILED: missing album reference"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_album_and_voice() {
        for a in [
            json!({"file_paths":["a"]}),
            json!({"file_paths":["a","b"],"file_path":"x"}),
            json!({"voice_note":true,"file_path":"clip.mp4"}),
            json!({"upload_id":"x"}),
            json!({"file_mode":"video"}),
        ] {
            assert!(paths(&a).is_err())
        }
        assert!(paths(&json!({"voice_note":true,"file_path":"note.ogg"})).is_ok());
        assert_eq!(paths(&json!({"file_paths":["a","b"]})).unwrap(), ["a", "b"]);
    }
    #[tokio::test]
    async fn continuation_is_bound_exclusive_and_consumed() {
        let scope = [7; 32];
        let lease = Lease::acquire(None, scope, || Ticket {
            scope,
            progress: Default::default(),
            task: tokio::spawn(async { Ok(Staged::default()) }),
        })
        .unwrap();
        let data = lease.pause();
        let token = data["upload_id"].as_str();
        assert_eq!(data["sent"], false);
        assert!(Lease::acquire(token, [0; 32], || unreachable!()).is_err());
        assert!(Lease::acquire(None, scope, || unreachable!()).is_err());
        let next = Lease::acquire(token, scope, || unreachable!()).unwrap();
        assert!(Lease::acquire(token, scope, || unreachable!()).is_err());
        drop(next);
        assert!(Lease::acquire(token, scope, || unreachable!()).is_err());
    }
}
