use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const MAX_ACTIVE: usize = 8;
const MAX_ALBUM_SIZE: usize = 10;
const MAX_STORY_BYTES: usize = 30 * 1024 * 1024;
const PORTRAIT: &str = "INVALID_ARGUMENT: publish a vertical photo or video";
const IDLE: Duration = Duration::from_secs(300);
const INVALID: &str = "INVALID_UPLOAD: expired, in use, consumed or changed upload";

// grammers wraps saveFilePart RPC failures in io::Error. Recover Telegram's
// flood-wait value so the account cooldown applies to subsequent calls.
fn upload_error(err: std::io::Error) -> anyhow::Error {
    if let Some(inner) = err.into_inner()
        && let Ok(rpc) = inner.downcast::<grammers_client::InvocationError>()
        && matches!(*rpc, grammers_client::InvocationError::Rpc(_))
    {
        return (*rpc).into();
    }
    anyhow::anyhow!("UPLOAD_FAILED: file transfer failed")
}
pub(super) fn paths(a: &Send) -> Result<&[String]> {
    let paths: &[String] = match (a.file_path.as_ref(), a.file_paths.as_deref()) {
        (None, None) => &[],
        (Some(path), None) => std::slice::from_ref(path),
        (None, Some(paths)) if (2..=MAX_ALBUM_SIZE).contains(&paths.len()) => paths,
        _ => bail!("INVALID_ARGUMENT: use file_path or 2-{MAX_ALBUM_SIZE} file_paths"),
    };
    ensure!(
        paths.iter().all(|p| !p.trim().is_empty()),
        "INVALID_ARGUMENT: empty path"
    );
    let auto = matches!(a.file_mode, None | Some(FileMode::Auto));
    ensure!(
        !paths.is_empty() || auto && a.upload_id.is_none(),
        "INVALID_ARGUMENT: attachment required"
    );
    if a.voice_note == Some(true) {
        let extension = a
            .file_path
            .as_deref()
            .and_then(|path| Path::new(path).extension())
            .and_then(|ext| ext.to_str());
        ensure!(
            auto && extension.is_some_and(|ext| ["ogg", "opus", "oga"]
                .iter()
                .any(|e| ext.eq_ignore_ascii_case(e))),
            "INVALID_ARGUMENT: voice_note requires one OGG/Opus file"
        );
    }
    Ok(paths)
}

pub(super) fn story_media(args: &Send) -> Result<()> {
    let [path] = paths(args)? else {
        bail!("INVALID_ARGUMENT: stories require one file_path");
    };
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    ensure!(
        match args.file_mode.unwrap_or(FileMode::Auto) {
            FileMode::Auto =>
                args.voice_note == Some(true)
                    || matches!(
                        mime.as_ref(),
                        "image/jpeg" | "image/png" | "video/mp4" | "video/quicktime"
                    ),
            FileMode::Video => true,
            FileMode::Document => false,
        },
        "INVALID_ARGUMENT: use a JPEG, PNG or MP4/MOV video for stories, or voice_note for a reply"
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum StoryMedia {
    Reply,
    Publish,
}

fn story_photo(file: &mut File, intent: StoryMedia) -> Result<()> {
    use image::{ImageDecoder, ImageFormat, ImageReader, metadata::Orientation};
    use std::io::BufReader;
    let reader = ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    const INVALID_PHOTO: &str = "INVALID_ARGUMENT: expected a JPEG or PNG photo";
    ensure!(
        matches!(reader.format(), Some(ImageFormat::Jpeg | ImageFormat::Png)),
        INVALID_PHOTO
    );
    let mut decoder = reader.into_decoder().context(INVALID_PHOTO)?;
    if intent == StoryMedia::Publish {
        let (w, h) = decoder.dimensions();
        let rotated = matches!(
            decoder.orientation().context(INVALID_PHOTO)?,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        );
        ensure!(if rotated { w > h } else { h > w }, PORTRAIT);
    }
    Ok(())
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
#[derive(Default)]
pub(crate) struct Uploads {
    active: Mutex<HashMap<String, Slot>>,
}

// A live call owns the task exclusively. Cancellation removes the reservation and aborts staging.
pub(super) struct Lease {
    uploads: Arc<Uploads>,
    token: String,
    ticket: Option<Ticket>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.ticket.is_some() {
            self.uploads.active.lock().unwrap().remove(&self.token);
        }
    }
}
impl Uploads {
    fn acquire(
        self: &Arc<Self>,
        token: Option<&str>,
        scope: Scope,
        start: impl FnOnce() -> Ticket,
    ) -> Result<Lease> {
        let mut active = self.active.lock().unwrap();
        if let Some(token) = token {
            let ticket = active
                .get_mut(token)
                .filter(|s| s.scope == scope)
                .and_then(|s| s.idle.take())
                .context(INVALID)?;
            return Ok(Lease {
                uploads: self.clone(),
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
                scope,
                idle: None,
                generation: 0,
            },
        );
        Ok(Lease {
            uploads: self.clone(),
            token,
            ticket: Some(ticket),
        })
    }
}
impl Lease {
    fn pause(mut self, stop: CancellationToken) -> Value {
        let token = self.token.clone();
        let ticket = self.ticket.take().unwrap();
        let p = *ticket.progress.lock().unwrap();
        let mut active = self.uploads.active.lock().unwrap();
        let slot = active.get_mut(&token).unwrap();
        slot.idle = Some(ticket);
        slot.generation += 1;
        let generation = slot.generation;
        let uploads = Arc::downgrade(&self.uploads);
        tokio::spawn(async move {
            stop.run_until_cancelled(tokio::time::sleep(IDLE)).await;
            let Some(uploads) = uploads.upgrade() else {
                return;
            };
            let mut active = uploads.active.lock().unwrap();
            if active
                .get(&token)
                .is_some_and(|s| s.idle.is_some() && s.generation == generation)
            {
                active.remove(&token);
            }
        });
        json!({"sent":false,"status":"uploading","upload_id":self.token,"file_index":p.index,"uploaded_bytes":p.bytes,"file_bytes":p.total,"expires_in_sec":IDLE.as_secs(),"next":"Repeat send with identical arguments and this upload_id."})
    }

    async fn wait(mut self, wait: Duration, stop: &CancellationToken) -> Result<Preparation> {
        let ticket = self.ticket.as_mut().unwrap();
        let task = stop
            .run_until_cancelled(tokio::time::timeout(wait, &mut ticket.task))
            .await
            .context("CANCELLED: server shutting down")?;
        match task {
            Ok(task) => {
                let staged = task
                    .context("UPLOAD_FAILED: staging stopped")?
                    .map_err(|err| {
                        let index = ticket.progress.lock().unwrap().index;
                        crate::actions::with_detail(err, json!({"sent":false,"file_index":index}))
                    })?;
                // A fresh call without an upload_id must not start another send
                // while this one is still waiting for its Telegram receipt.
                Ok(Preparation::Ready(staged, self))
            }
            Err(_) => Ok(Preparation::Uploading(self.pause(stop.clone()))),
        }
    }
}

pub(super) enum Preparation {
    Ready(Staged, Lease),
    Uploading(Value),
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
fn request_digest(account: &Account, target: Target, args: &Send) -> Result<Sha256> {
    // Bind every argument except the continuation itself, including future options.
    let mut request = args.clone();
    request.upload_id = None;
    let mut digest = Sha256::new();
    serde_json::to_writer(
        &mut digest,
        &(
            &account.label,
            account.user_id,
            target.cid,
            target.topic,
            request,
        ),
    )?;
    Ok(digest)
}
pub(super) async fn prepare(
    app: &App,
    account: &Account,
    a: &Send,
    target: Target,
    paths: &[String],
    started: std::time::Instant,
) -> Result<Preparation> {
    ensure!(
        app.config.allow_upload,
        "FILE_SEND_DISABLED: explicit send capability required"
    );
    let mut digest = request_digest(account, target, a)?;
    let story = if a.story_audience.is_some() {
        Some(StoryMedia::Publish)
    } else {
        a.reply_story_id.map(|_| StoryMedia::Reply)
    };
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
        ensure!(
            story != Some(StoryMedia::Publish) || size <= MAX_STORY_BYTES,
            "INVALID_ARGUMENT: story exceeds 30 MB"
        );
        files.push(Source {
            file,
            name,
            stamp,
            size,
            video: None,
        });
    }
    let scope = digest.finalize().into();
    let lease = app.uploads.acquire(a.upload_id.as_deref(), scope, || {
        let progress = Arc::new(Mutex::new(Progress {
            index: 1,
            bytes: 0,
            total: files[0].size,
        }));
        let worker = Worker::new(app, account);
        let mode = a.file_mode.unwrap_or(FileMode::Auto);
        let voice = a.voice_note.unwrap_or_default();
        let shared = progress.clone();
        let task = tokio::spawn(async move {
            stage(&worker, target.peer, files, mode, voice, story, shared)
                .await
                .map_err(|error| worker.observe(error))
        });
        Ticket { task, progress }
    })?;
    let secs = app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as f64;
    // Reserve time for confirmation and returning the continuation to the caller.
    let remaining = (secs - started.elapsed().as_secs_f64()).max(0.);
    let wait = Duration::from_secs_f64((remaining * 0.75).min(40.0));
    lease.wait(wait, &app.stop).await
}
// An idle ticket owns its worker. Capturing App here would keep that
// same ticket and its open files alive after the last server handle drops.
struct Worker {
    account: Account,
    accounts: Arc<crate::runtime::Pool>,
    decoder: Arc<tokio::sync::Semaphore>,
    limits: Arc<crate::rate::Limits>,
}

#[derive(Debug)]
pub(crate) struct ObservedUploadRpc;

impl std::fmt::Display for ObservedUploadRpc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UPLOAD_FAILED: Telegram RPC failed")
    }
}

impl Worker {
    fn new(app: &App, account: &Account) -> Self {
        Self {
            account: account.clone(),
            accounts: app.accounts.clone(),
            decoder: app.decoder.clone(),
            limits: app.limits.clone(),
        }
    }

    // The ticket may never be resumed, or may be resumed by another session.
    fn observe(&self, error: anyhow::Error) -> anyhow::Error {
        if matches!(
            error.downcast_ref::<grammers_client::InvocationError>(),
            Some(grammers_client::InvocationError::Rpc(_))
        ) {
            self.accounts.rpc_error(&self.limits, &self.account, &error);
            error.context(ObservedUploadRpc)
        } else {
            error
        }
    }
}

async fn stage(
    worker: &Worker,
    p: PeerRef,
    mut files: Vec<Source>,
    mode: FileMode,
    voice: bool,
    story: Option<StoryMedia>,
    progress: Shared,
) -> Result<Staged> {
    let account = &worker.account;
    let mut staged = Staged::default();
    let album = files.len() > 1;
    for (i, src) in files.iter_mut().enumerate() {
        let mime = mime_guess::from_path(&src.name).first_or_octet_stream();
        if mode == FileMode::Video || mode == FileMode::Auto && mime.type_() == "video" {
            *progress.lock().unwrap() = Progress {
                index: i + 1,
                bytes: 0,
                total: src.size,
            };
            let _permit = worker.decoder.acquire().await?;
            let video = probe::video(&mut src.file).await?;
            ensure!(
                story != Some(StoryMedia::Publish) || video.attr.h > video.attr.w,
                PORTRAIT
            );
            src.video = Some(video);
        } else if let Some(intent) = story
            && !voice
        {
            story_photo(&mut src.file, intent)?;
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
        worker
            .limits
            .charge(&account.label, "upload", Some(cid(p)))?;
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
                        .await
                        .map_err(upload_error)?
                        .raw,
                );
            }
            staged.videos.push(v.report(i + 1));
        } else if voice {
            let _permit = worker.decoder.acquire().await?;
            attributes.push(probe::voice(&mut src.file, story.is_some()).await?.into());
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
            .map_err(upload_error)?
            .raw;
        let mut media =
            if mode == FileMode::Auto && matches!(mime_type.as_str(), "image/jpeg" | "image/png") {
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
                    force_file: mode == FileMode::Document,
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
    for (i, src) in files.into_iter().enumerate() {
        if identity(&src.file).ok() != Some(src.stamp) {
            progress.lock().unwrap().index = i + 1;
            bail!("UPLOAD_CHANGED: attachment changed during upload");
        }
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
    #[tokio::test]
    async fn wrapped_upload_flood_wait_retains_retry_after() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(Default::default(), &dir.path().join("offline.env"))?;
        let app = App::start(cfg, true).await?;
        let worker = Worker::new(&app, &Account::offline("default", 7));
        let rpc = grammers_client::InvocationError::Rpc(grammers_client::sender::RpcError {
            code: 420,
            name: "FLOOD_WAIT".into(),
            value: Some(37),
            caused_by: None,
        });
        let (done, finished) = tokio::sync::oneshot::channel();
        let scope = [7; 32];
        let lease = app.uploads.acquire(None, scope, || Ticket {
            progress: Default::default(),
            task: tokio::spawn(async move {
                let err = worker.observe(upload_error(std::io::Error::other(rpc)));
                let _ = done.send(());
                Err(err)
            }),
        })?;
        let progress = lease.pause(app.stop.clone());
        finished.await?;
        assert!(app.limits.cooling_down("default"));
        let resumed =
            app.uploads
                .acquire(progress["upload_id"].as_str(), scope, || unreachable!())?;
        let err = resumed
            .wait(Duration::from_secs(1), &app.stop)
            .await
            .err()
            .unwrap();
        assert!(err.is::<ObservedUploadRpc>());
        let failure = crate::failure(&err);
        assert_eq!(failure["error"]["code"], "FLOOD_WAIT");
        assert_eq!(failure["error"]["retry_after_sec"], 37);
        assert_eq!(failure["error"]["detail"]["sent"], false);
        Ok(())
    }
    #[test]
    fn story_photo_uses_content_and_display_dimensions() -> Result<()> {
        use image::{ImageFormat, RgbImage};
        for (width, height) in [(16, 32), (32, 16), (32, 32)] {
            for format in [ImageFormat::Png, ImageFormat::Jpeg] {
                let mut file = tempfile::tempfile()?;
                RgbImage::new(width, height).write_to(&mut file, format)?;
                file.rewind()?;
                assert_eq!(
                    story_photo(&mut file, StoryMedia::Publish).is_ok(),
                    height > width
                );
                file.rewind()?;
                story_photo(&mut file, StoryMedia::Reply)?;
            }
        }
        let mut file = tempfile::tempfile()?;
        std::io::Write::write_all(&mut file, b"unrelated content")?;
        file.rewind()?;
        assert!(story_photo(&mut file, StoryMedia::Reply).is_err());
        Ok(())
    }

    #[test]
    fn validate_album_and_voice() -> Result<()> {
        for a in [
            json!({"chat":7,"file_paths":["a"]}),
            json!({"chat":7,"file_paths":["a","b"],"file_path":"x"}),
            json!({"chat":7,"file_paths":["a"," "]}),
            json!({"chat":7,"file_paths":vec!["a"; MAX_ALBUM_SIZE + 1]}),
            json!({"chat":7,"voice_note":true,"file_path":"clip.mp4"}),
            json!({"chat":7,"voice_note":true,"file_paths":["a.ogg","b.ogg"]}),
            json!({"chat":7,"voice_note":true,"file_path":"note.ogg","file_mode":"document"}),
            json!({"chat":7,"upload_id":"x"}),
            json!({"chat":7,"file_mode":"video"}),
        ] {
            assert!(paths(&serde_json::from_value(a)?).is_err())
        }
        for path in ["note.ogg", "note.OPUS", "note.Oga"] {
            let args =
                serde_json::from_value(json!({"chat":7,"voice_note":true,"file_path":path}))?;
            assert_eq!(paths(&args)?, [path]);
        }
        let album = serde_json::from_value(json!({"chat":7,"file_paths":["a","b"]}))?;
        assert_eq!(paths(&album)?, ["a", "b"]);
        Ok(())
    }

    #[tokio::test]
    async fn resume_binds_request_and_resolved_destination_except_for_token() -> Result<()> {
        let account = Account::offline("default", 7);
        let target = Target::offline(PeerId::channel(10).unwrap(), Some(20));
        let args: Send = serde_json::from_value(json!({
            "chat":"alias", "file_paths":["a","b"], "text":"caption", "reply_to":3,
            "quote":"exact", "quote_offset":2, "schedule_at":"2030-01-01T04:05Z"
        }))?;
        let key = |ac: &Account, dest: Target, req: &Send| {
            request_digest(ac, dest, req).unwrap().finalize()
        };
        let original = key(&account, target, &args);
        let resumed = Send {
            upload_id: Some("resume".into()),
            ..args
        };
        assert_eq!(original, key(&account, target, &resumed));
        for changed in [
            Send {
                text: Some("edit".into()),
                ..resumed.clone()
            },
            Send {
                file_paths: Some(vec!["b".into(), "a".into()]),
                ..resumed.clone()
            },
            Send {
                file_mode: Some(FileMode::Document),
                ..resumed.clone()
            },
            Send {
                quote_offset: Some(0),
                ..resumed.clone()
            },
            Send {
                schedule_at: None,
                ..resumed.clone()
            },
            Send {
                clear_draft: Some(true),
                ..resumed.clone()
            },
            Send {
                story_audience: Some(crate::catalog::StoryAudience::Everyone),
                ..resumed.clone()
            },
            Send {
                reply_story_id: Some(7),
                ..resumed.clone()
            },
        ] {
            assert_ne!(original, key(&account, target, &changed));
        }
        for other in [Account::offline("work", 7), Account::offline("default", 8)] {
            assert_ne!(original, key(&other, target, &resumed));
        }
        for dest in [
            Target::offline(PeerId::channel(11).unwrap(), Some(20)),
            Target::offline(PeerId::channel(10).unwrap(), Some(25)),
        ] {
            assert_ne!(original, key(&account, dest, &resumed));
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn resume_rechecks_the_file_even_when_staging_has_finished() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [
                ("TELEGRAM_EXPOSED_TOOLS".into(), "send".into()),
                (
                    "TELEGRAM_ALLOWED_ROOTS".into(),
                    dir.path().display().to_string(),
                ),
            ]
            .into(),
            &dir.path().join("offline.env"),
        )?;
        let app = App::start(cfg, true).await?;
        let account = Account::offline("default", 7);
        let target = Target::offline(PeerId::user(7).unwrap(), None);
        let file = dir.path().join("test.txt");
        let mut args: Send = serde_json::from_value(json!({"chat":7,"file_path":file}))?;
        for changed in [false, true] {
            std::fs::write(&file, b"initial")?;
            let mut digest = request_digest(&account, target, &args)?;
            digest.update(identity(&File::open(&file)?)?);
            let ticket = app
                .uploads
                .acquire(None, digest.finalize().into(), || Ticket {
                    progress: Default::default(),
                    task: tokio::spawn(async { Ok(Staged::default()) }),
                })?;
            args.upload_id = Some(
                ticket.pause(app.stop.clone())["upload_id"]
                    .as_str()
                    .unwrap()
                    .into(),
            );
            if changed {
                std::fs::write(&file, b"changed contents")?;
            }
            let result =
                prepare(&app, &account, &args, target, paths(&args)?, Instant::now()).await;
            if changed {
                assert_eq!(
                    crate::failure(&result.err().unwrap())["error"]["code"],
                    "INVALID_UPLOAD"
                );
            } else {
                assert!(matches!(result?, Preparation::Ready(_, _)));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn idle_upload_is_private_to_its_server_and_does_not_keep_it_alive() {
        let scope = [11; 32];
        let uploads = Arc::new(Uploads::default());
        let weak = Arc::downgrade(&uploads);
        let second = Arc::new(Uploads::default());
        let start = || Ticket {
            progress: Default::default(),
            task: tokio::spawn(std::future::pending()),
        };
        let token = uploads
            .acquire(None, scope, start)
            .unwrap()
            .pause(CancellationToken::new());
        assert!(
            second
                .acquire(token["upload_id"].as_str(), scope, || unreachable!())
                .is_err()
        );
        let _independent = second.acquire(None, scope, start).unwrap();
        drop(uploads);
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn shutdown_aborts_pending_staging_and_expires_the_resume_token() {
        let scope = [8; 32];
        let stop = CancellationToken::new();
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let uploads = Arc::new(Uploads::default());
        let lease = uploads
            .acquire(None, scope, || Ticket {
                progress: Default::default(),
                task: tokio::spawn(async move {
                    let _guard = sender;
                    std::future::pending().await
                }),
            })
            .unwrap();
        let data = lease.pause(stop.clone());
        stop.cancel();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), receiver)
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            uploads
                .acquire(data["upload_id"].as_str(), scope, || unreachable!())
                .is_err()
        );
    }

    #[tokio::test]
    async fn preflight_failure_preserves_a_non_delivery_receipt() {
        let uploads = Arc::new(Uploads::default());
        let lease = uploads
            .acquire(None, [9; 32], || Ticket {
                progress: Arc::new(Mutex::new(Progress {
                    index: 2,
                    bytes: 0,
                    total: 5,
                })),
                task: tokio::spawn(async { bail!("VIDEO_MISMATCH: album not sent") }),
            })
            .unwrap();
        let err = lease
            .wait(Duration::from_secs(1), &CancellationToken::new())
            .await
            .err()
            .unwrap();
        let result = crate::failure(&err);
        assert_eq!(result["error"]["code"], "VIDEO_MISMATCH");
        assert_eq!(
            result["error"]["detail"],
            json!({"file_index":2,"sent":false})
        );
    }

    #[tokio::test]
    async fn continuation_is_bound_exclusive_and_consumed() {
        let scope = [7; 32];
        let uploads = Arc::new(Uploads::default());
        let lease = uploads
            .acquire(None, scope, || Ticket {
                progress: Default::default(),
                task: tokio::spawn(async { Ok(Staged::default()) }),
            })
            .unwrap();
        let stop = CancellationToken::new();
        let data = lease.pause(stop.clone());
        let token = data["upload_id"].as_str();
        assert_eq!(data["sent"], false);
        assert!(uploads.acquire(token, [0; 32], || unreachable!()).is_err());
        assert!(uploads.acquire(None, scope, || unreachable!()).is_err());
        let next = uploads.acquire(token, scope, || unreachable!()).unwrap();
        assert!(uploads.acquire(token, scope, || unreachable!()).is_err());
        let Preparation::Ready(_, sending) =
            next.wait(Duration::from_secs(1), &stop).await.unwrap()
        else {
            panic!("staging should have finished")
        };
        assert!(uploads.acquire(None, scope, || unreachable!()).is_err());
        assert!(uploads.acquire(token, scope, || unreachable!()).is_err());
        drop(sending);
        assert!(uploads.acquire(token, scope, || unreachable!()).is_err());
    }
}
