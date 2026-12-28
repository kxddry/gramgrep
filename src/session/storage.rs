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

pub(super) fn peer_id(peer: &PeerInfo) -> Option<PeerId> {
    match *peer {
        PeerInfo::User { id, .. } => PeerId::user(id),
        PeerInfo::Chat { id } if id > 0 => PeerId::chat(id),
        PeerInfo::Chat { .. } => None,
        PeerInfo::Channel { id, .. } => super::channel_id(id),
    }
}

fn owner(data: &SessionData) -> Result<PeerId> {
    // Grammers needs a primary position to request a secondary difference.
    // An entirely empty state is valid immediately after login.
    ensure!(
        data.updates_state.pts != 0 || data.updates_state.qts == 0,
        "SESSION_INVALID: secondary update position without primary position"
    );
    ensure!(
        data.dc_options.contains_key(&data.home_dc)
            && data.dc_options.iter().all(|(id, dc)| *id == dc.id)
            && data
                .updates_state
                .channels
                .iter()
                .all(|c| super::channel_id(c.id).is_some()),
        "SESSION_INVALID: invalid datacenter or channel state"
    );
    let mut me = None;
    for (key, peer) in &data.peer_infos {
        let id = peer_id(peer);
        ensure!(
            id == Some(*key),
            "SESSION_INVALID: inconsistent peer identity"
        );
        if let PeerInfo::User {
            is_self: Some(true),
            bot,
            ..
        } = peer
        {
            ensure!(
                *bot == Some(false),
                "SESSION_INVALID: expected a user session"
            );
            ensure!(me.is_none(), "SESSION_INVALID: ambiguous session owner");
            me = id;
        }
    }
    me.context("SESSION_INVALID: missing session owner")
}

fn decode(file: &File) -> Result<(Stored, PeerId)> {
    let data = serde_json::from_reader::<_, Stored>(BufReader::new(file))
        .map_err(|_| anyhow::anyhow!("SESSION_INVALID: expected a native tdotme session"))?;
    let me = owner(&data.0)?;
    Ok((data, me))
}

/// Validate a freshly opened, locked session file without contacting Telegram.
pub fn validate_file(file: &File) -> Result<()> {
    let (Stored(data), _) = decode(file)?;
    ensure!(
        data.dc_options
            .get(&data.home_dc)
            .is_some_and(|dc| dc.auth_key.is_some()),
        "AUTH_REQUIRED: missing Telegram authorization key"
    );
    Ok(())
}

struct Snapshot {
    path: PathBuf,
    file: Option<File>,
    data: Stored,
    me: Option<PeerId>,
    active: bool,
    dirty: bool,
}

#[cfg(windows)]
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[cfg(any(unix, windows))]
fn same_file(file: &File, path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let (held, current) = (file.metadata()?, path.symlink_metadata()?);
    #[cfg(windows)]
    use cap_fs_ext::MetadataExt;
    #[cfg(windows)]
    let (held, current) = {
        use cap_fs_ext::OsMetadataExt;
        use cap_std::fs::Metadata;
        use std::os::windows::fs::OpenOptionsExt;
        const REPARSE_POINT: u32 = 0x400;
        let current = OpenOptions::new()
            .access_mode(0)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)?;
        let current = Metadata::from_file(&current)?;
        if current.file_attributes() & REPARSE_POINT != 0 {
            return Ok(false);
        }
        (Metadata::from_file(file)?, current)
    };
    Ok(current.is_file()
        && current.nlink() == 1
        && held.dev() == current.dev()
        && held.ino() == current.ino())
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
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            anyhow::bail!("SESSION_BUSY: another process is using this session")
        }
        Err(fs::TryLockError::Error(err)) => {
            return Err(err).context("SESSION_IO: cannot lock session file");
        }
    }
    #[cfg(any(unix, windows))]
    ensure!(
        same_file(&file, path)?,
        "SESSION_INVALID: replaced or linked session file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            file.metadata()?.mode() & 0o077 == 0,
            "SESSION_INSECURE: set session permissions to 0600"
        );
    }
    Ok(Some(file))
}

impl Snapshot {
    fn merge(&mut self, peer: PeerInfo, id: PeerId) {
        use std::collections::hash_map::Entry;
        match self.data.0.peer_infos.entry(id) {
            Entry::Vacant(slot) => {
                slot.insert(peer);
                self.dirty = true;
            }
            Entry::Occupied(mut slot) => {
                let mut merged = slot.get().clone();
                merged.extend_info(&peer);
                if merged != *slot.get() {
                    slot.insert(merged);
                    self.dirty = true;
                }
            }
        }
    }

    fn save(&mut self) -> io::Result<()> {
        if !self.active || !self.dirty {
            return Ok(());
        }
        let dir = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        #[cfg(unix)]
        let directory = {
            use rustix::fs::OFlags;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let file = OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::NOFOLLOW | OFlags::DIRECTORY).bits() as i32)
                .open(dir)?;
            if file.metadata()?.mode() & 0o022 != 0 {
                return Err(io::Error::other(
                    "session directory is writable by other users",
                ));
            }
            file
        };
        let mut tmp = if cfg!(windows) {
            // A direct rename would retain NamedTempFile's FILE_ATTRIBUTE_TEMPORARY.
            tempfile::Builder::new().make_in(dir, |path| File::create_new(path))?
        } else {
            NamedTempFile::new_in(dir)?
        };
        {
            let mut writer = BufWriter::new(&mut tmp);
            serde_json::to_writer(&mut writer, &self.data)?;
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        // Keep the new inode locked across the rename, then release the old lock.
        tmp.as_file().try_lock().map_err(io::Error::other)?;
        #[cfg(any(unix, windows))]
        if !same_file(tmp.as_file(), tmp.path())? {
            return Err(io::Error::other("staged session file was replaced"));
        }
        #[cfg(any(unix, windows))]
        if let Some(file) = &self.file
            && !same_file(file, &self.path)?
        {
            return Err(io::Error::other("session path changed while locked"));
        }
        self.file = Some(if self.file.is_some() {
            // On Windows tempfile's MoveFileExW cannot replace our open file.
            // std also tries FileRenameInfoEx, so both locks can stay held.
            fs::rename(tmp.path(), &self.path)?;
            tmp.disable_cleanup(true);
            tmp.into_file()
        } else {
            tmp.persist_noclobber(&self.path)?
        });
        #[cfg(unix)]
        if directory.sync_all().is_err() {
            // The new credentials are already visible. Reporting a failed
            // login here would revoke them and leave an unusable session.
            tracing::warn!("Session saved, but directory sync failed");
        }
        self.dirty = false;
        Ok(())
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if self.save().is_err() {
            tracing::error!("Failed to save final Telegram session state");
        }
        // A duplicate descriptor can otherwise keep the lock past shutdown.
        if let Some(file) = &self.file
            && file.unlock().is_err()
        {
            tracing::warn!("Failed to release Telegram session lock");
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn closing_a_snapshot_releases_the_lock_even_with_a_duplicate_descriptor() -> Result<()> {
    let tmp = NamedTempFile::new()?;
    let path = tmp.path().to_owned();
    let file = open_locked(&path)?.unwrap();
    let duplicate = file.try_clone()?;
    let session = NativeSession::from_data(
        path.clone(),
        Some(file),
        Stored(SessionData::default()),
        None,
    );
    assert!(open_locked(&path).is_err());
    drop(session);
    let reopened = open_locked(&path)?.unwrap();
    drop(duplicate);
    assert!(open_locked(&path).is_err());
    drop(reopened);
    Ok(())
}

// Keep synchronous DC lookups and update-state handling in grammers. The
// potentially large peer cache lives only in the serializable snapshot.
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
        tokio::task::spawn_blocking(move || Self::load(path, login)).await?
    }

    fn load(path: PathBuf, login: bool) -> Result<Arc<Self>> {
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
        let (data, me) = if let Some(file) = &file {
            let (data, me) = decode(file)?;
            (data, Some(me))
        } else {
            ensure!(login, "AUTH_REQUIRED: log in to this account first");
            (Stored(SessionData::default()), None)
        };
        Ok(Self::from_data(path, file, data, me))
    }

    fn from_data(path: PathBuf, file: Option<File>, data: Stored, me: Option<PeerId>) -> Arc<Self> {
        let mut state = SessionData {
            home_dc: data.0.home_dc,
            updates_state: data.0.updates_state.clone(),
            ..Default::default()
        };
        state.dc_options.extend(data.0.dc_options.clone());
        let memory = MemorySession::from(state);
        let writer = Arc::new(Mutex::new(Snapshot {
            path,
            file,
            data,
            me,
            active: false,
            dirty: false,
        }));
        Arc::new(Self { memory, writer })
    }

    // Keep the owner binding even after expiry, but no old keys, access
    // hashes or update positions may pass into the new login.
    pub async fn fresh(&self) -> Result<Arc<Self>> {
        let mut state = self.writer.lock().await;
        ensure!(
            !state.active,
            "SESSION_BUSY: cannot replace an active session"
        );
        Ok(Self::from_data(
            state.path.clone(),
            state.file.take(),
            Stored(SessionData::default()),
            state.me,
        ))
    }

    pub async fn activate(&self, user: PeerInfo) -> Result<()> {
        ensure!(
            matches!(
                user,
                PeerInfo::User {
                    is_self: Some(true),
                    bot: Some(false),
                    ..
                }
            ),
            "IDENTITY_MISMATCH: expected the signed-in user"
        );
        let id = peer_id(&user).context("SESSION_INVALID: invalid user")?;
        let mut state = self.writer.clone().lock_owned().await;
        ensure!(
            state.me.is_none_or(|old| old == id),
            "IDENTITY_MISMATCH: session belongs to a different user"
        );
        ensure!(
            self.has_auth_key()?,
            "SESSION_INVALID: missing authorization key"
        );
        state.merge(user, id);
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
            let state = self.writer.lock().await;
            let id = if id == PeerId::self_user() {
                let Some(me) = state.me else {
                    return Ok(None);
                };
                me
            } else {
                id
            };
            Ok(state.data.0.peer_infos.get(&id).cloned())
        })
    }

    fn cache_peer(&self, mut peer: PeerInfo) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let id = peer_id(&peer).ok_or(io::ErrorKind::InvalidData)?;
            let mut state = self.writer.lock().await;
            if let PeerInfo::User { is_self, bot, .. } = &mut peer {
                // Only activate can establish ownership, including on login.
                *is_self = Some(state.me == Some(id));
                if state.me == Some(id) {
                    *bot = Some(false);
                }
            }
            // ErasedSession in 0.12 calls cache_peer once per peer even for
            // batches. Fold these into the next checkpoint or final save.
            state.merge(peer, id);
            Ok(())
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
