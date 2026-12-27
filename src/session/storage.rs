use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use grammers_session::{
    BoxFuture, Session, SessionData,
    storages::MemorySession,
    types::{DcOption, PeerId, PeerInfo, UpdateState, UpdatesState},
};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::{Mutex, OwnedMutexGuard};

// grammers 0.12 implements serde for the fields, but not for SessionData itself.
#[derive(Serialize, Deserialize)]
#[serde(remote = "SessionData")]
struct SessionFields {
    home_dc: i32,
    dc_options: HashMap<i32, DcOption>,
    peer_infos: HashMap<PeerId, PeerInfo>,
    updates_state: UpdatesState,
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct Stored(#[serde(with = "SessionFields")] SessionData);

fn owner(data: &SessionData) -> Result<Option<PeerId>> {
    ensure!(
        data.dc_options.contains_key(&data.home_dc)
            && data.dc_options.iter().all(|(id, dc)| *id == dc.id)
            && data
                .updates_state
                .channels
                .iter()
                .all(|c| PeerId::channel(c.id).is_some()),
        "SESSION_INVALID: invalid datacenter or channel state"
    );
    let mut me = None;
    for (key, peer) in &data.peer_infos {
        let id = match peer {
            PeerInfo::User { id, .. } => PeerId::user(*id),
            PeerInfo::Chat { id } => PeerId::chat(*id),
            PeerInfo::Channel { id, .. } => PeerId::channel(*id),
        };
        ensure!(
            id == Some(*key),
            "SESSION_INVALID: inconsistent peer identity"
        );
        if matches!(
            peer,
            PeerInfo::User {
                is_self: Some(true),
                ..
            }
        ) {
            ensure!(me.is_none(), "SESSION_INVALID: ambiguous session owner");
            me = id;
        }
    }
    Ok(me)
}

struct Snapshot {
    path: PathBuf,
    file: Option<File>,
    data: Stored,
    me: Option<PeerId>,
    active: bool,
    dirty: bool,
}

fn open_locked(path: &Path) -> Result<Option<File>> {
    let info = match path.symlink_metadata() {
        Ok(info) => info,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        info.is_file(),
        "SESSION_INVALID: expected a regular session file"
    );
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = options.read(true).open(path)?;
    file.try_lock()
        .context("SESSION_BUSY: another process is using this session")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        let info = path.symlink_metadata()?;
        ensure!(
            opened.dev() == info.dev() && opened.ino() == info.ino() && opened.nlink() == 1,
            "SESSION_INVALID: replaced or linked session file"
        );
        ensure!(
            opened.mode() & 0o077 == 0,
            "SESSION_INSECURE: set session permissions to 0600"
        );
    }
    Ok(Some(file))
}

impl Snapshot {
    fn save(&mut self) -> io::Result<()> {
        if !self.active || !self.dirty {
            return Ok(());
        }
        let dir = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        #[cfg(unix)]
        if let Some(file) = &self.file {
            use std::os::unix::fs::MetadataExt;
            let held = file.metadata()?;
            let actual = self.path.symlink_metadata()?;
            if held.dev() != actual.dev() || held.ino() != actual.ino() || actual.nlink() != 1 {
                return Err(io::Error::other("session path changed while locked"));
            }
        }
        let mut tmp = NamedTempFile::new_in(dir)?;
        {
            let mut writer = BufWriter::new(&mut tmp);
            serde_json::to_writer(&mut writer, &self.data)?;
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        // Keep the new inode locked across the rename, then release the old lock.
        tmp.as_file().try_lock().map_err(io::Error::other)?;
        self.file = Some(if self.file.is_some() {
            tmp.persist(&self.path)?
        } else {
            tmp.persist_noclobber(&self.path)?
        });
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        self.dirty = false;
        Ok(())
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if self.save().is_err() {
            tracing::error!("Failed to save final Telegram session state");
        }
    }
}

// MemorySession has no snapshot accessor. Keep a serializable copy of changed
// entries, including the merged peer info, under a single writer lock.
pub(super) struct NativeSession {
    memory: MemorySession,
    writer: Arc<Mutex<Snapshot>>,
}

async fn flush(mut state: OwnedMutexGuard<Snapshot>) -> io::Result<()> {
    if state.active && state.dirty {
        tokio::task::spawn_blocking(move || state.save()).await??;
    }
    Ok(())
}

impl NativeSession {
    pub fn has_auth_key(&self) -> io::Result<bool> {
        Ok(self
            .dc_option(self.home_dc_id()?)?
            .is_some_and(|dc| dc.auth_key.is_some()))
    }

    pub async fn open(path: PathBuf, login: bool) -> Result<Arc<Self>> {
        let parent = path.parent().context("SESSION_INVALID: no directory")?;
        if login {
            let mut dir = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dir.mode(0o700);
            }
            dir.recursive(true).create(parent)?;
        }
        if let Ok(info) = parent.symlink_metadata() {
            ensure!(
                info.is_dir(),
                "SESSION_INVALID: expected a private session directory"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    info.mode() & 0o022 == 0,
                    "SESSION_INSECURE: session directory is writable by other users"
                );
            }
        }
        let file = open_locked(&path)?;
        let data = if let Some(file) = &file {
            serde_json::from_reader::<_, Stored>(BufReader::new(file)).map_err(|_| {
                anyhow::anyhow!("SESSION_INVALID: expected a native Gramforge session")
            })?
        } else {
            ensure!(login, "AUTH_REQUIRED: log in to this account first");
            Stored(SessionData::default())
        };
        Self::from_data(path, file, data).await
    }

    async fn from_data(path: PathBuf, file: Option<File>, data: Stored) -> Result<Arc<Self>> {
        let me = owner(&data.0)?;
        let memory = MemorySession::default();
        data.0.import_to(&memory).await?;
        let writer = Arc::new(Mutex::new(Snapshot {
            path,
            file,
            data,
            me,
            active: false,
            dirty: false,
        }));
        Ok(Arc::new(Self { memory, writer }))
    }

    // Never carry cached access hashes or update positions into a new login.
    pub async fn fresh(&self) -> Result<Arc<Self>> {
        let mut state = self.writer.lock().await;
        Self::from_data(
            state.path.clone(),
            state.file.take(),
            Stored(SessionData::default()),
        )
        .await
    }

    pub async fn activate(&self, user: PeerInfo) -> Result<()> {
        let id = user.id();
        let mut state = self.writer.clone().lock_owned().await;
        ensure!(
            state.me.is_none_or(|old| old == id),
            "IDENTITY_MISMATCH: session belongs to a different user"
        );
        ensure!(
            self.has_auth_key()?,
            "SESSION_INVALID: missing authorization key"
        );
        self.memory.cache_peer(user).await?;
        let info = self
            .memory
            .peer(id)
            .await?
            .context("SESSION_INVALID: missing user")?;
        state.dirty |= state.data.0.peer_infos.get(&id) != Some(&info);
        state.data.0.peer_infos.insert(id, info);
        state.me = Some(id);
        state.active = true;
        if let Err(e) = flush(state).await {
            self.writer.lock().await.active = false;
            return Err(e).context("SESSION_WRITE: cannot persist session");
        }
        Ok(())
    }
}

impl Session for NativeSession {
    type Error = io::Error;

    fn home_dc_id(&self) -> io::Result<i32> {
        self.memory.home_dc_id().map_err(io::Error::other)
    }

    fn set_home_dc_id(&self, id: i32) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let mut state = self.writer.clone().lock_owned().await;
            self.memory
                .set_home_dc_id(id)
                .await
                .map_err(io::Error::other)?;
            state.dirty |= state.data.0.home_dc != id;
            state.data.0.home_dc = id;
            flush(state).await
        })
    }

    fn dc_option(&self, id: i32) -> io::Result<Option<DcOption>> {
        self.memory.dc_option(id).map_err(io::Error::other)
    }

    fn set_dc_option(&self, dc: &DcOption) -> BoxFuture<'_, io::Result<()>> {
        let dc = dc.clone();
        Box::pin(async move {
            let mut state = self.writer.clone().lock_owned().await;
            if state.data.0.dc_options.get(&dc.id) != Some(&dc) {
                self.memory
                    .set_dc_option(&dc)
                    .await
                    .map_err(io::Error::other)?;
                state.data.0.dc_options.insert(dc.id, dc);
                state.dirty = true;
            }
            flush(state).await
        })
    }

    fn peer(&self, id: PeerId) -> BoxFuture<'_, io::Result<Option<PeerInfo>>> {
        Box::pin(async move {
            // MemorySession indexes users by their real ID only.
            let id = if id == PeerId::self_user() {
                let Some(me) = self.writer.lock().await.me else {
                    return Ok(None);
                };
                me
            } else {
                id
            };
            self.memory.peer(id).await.map_err(io::Error::other)
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, io::Result<()>> {
        self.cache_peers(vec![peer])
    }

    fn cache_peers(&self, peers: Vec<PeerInfo>) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let mut state = self.writer.clone().lock_owned().await;
            for mut peer in peers {
                let id = peer.id();
                // Only the verified identity may own the session. A sparse
                // dialog or update must not change this binding.
                if let Some(me) = state.me
                    && let PeerInfo::User { is_self, .. } = &mut peer
                {
                    *is_self = Some(me == id);
                }
                if state.data.0.peer_infos.get(&id) == Some(&peer) {
                    continue;
                }
                self.memory
                    .cache_peer(peer)
                    .await
                    .map_err(io::Error::other)?;
                if let Some(info) = self.memory.peer(id).await.map_err(io::Error::other)? {
                    state.dirty |= state.data.0.peer_infos.get(&id) != Some(&info);
                    state.data.0.peer_infos.insert(id, info);
                }
            }
            flush(state).await
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, io::Result<UpdatesState>> {
        Box::pin(async { self.memory.updates_state().await.map_err(io::Error::other) })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let mut state = self.writer.clone().lock_owned().await;
            let channel = matches!(update, UpdateState::Channel { .. });
            self.memory
                .set_update_state(update)
                .await
                .map_err(io::Error::other)?;
            let updates = self.updates_state().await?;
            state.dirty |= state.data.0.updates_state != updates;
            state.data.0.updates_state = updates;
            // iter_dialogs sets one channel at a time. Fold those counters into
            // the next batch checkpoint or the final save on close.
            if channel { Ok(()) } else { flush(state).await }
        })
    }
}
