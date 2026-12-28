//! Walk local drive paths without sharing deletion or following reparse points.
//! All ancestors remain pinned while resolving and publishing a transfer.
use super::*;
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OsMetadataExt};
use cap_std::fs::{Dir, Metadata, OpenOptions, OpenOptionsExt};
use std::{fs, os::windows::fs::OpenOptionsExt as _, path::Prefix};

const DENIED: &str = "PATH_OUTSIDE_ROOTS: unsafe Windows transfer path";
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const REPARSE_POINT: u32 = 0x400;
const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;
fn component(s: &std::ffi::OsStr) -> Result<()> {
    let s = s.to_str().context(DENIED)?;
    let base = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
    ensure!(
        !s.is_empty()
            && !s.ends_with([' ', '.'])
            && !s.contains([':', '/', '\\', '<', '>', '"', '|', '?', '*'])
            && !s.chars().any(char::is_control),
        "{DENIED}"
    );
    ensure!(
        !matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        ),
        "{DENIED}"
    );
    if let Some(tail) = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
    {
        ensure!(
            tail.chars().count() != 1 || !tail.chars().all(char::is_numeric),
            "{DENIED}"
        );
    }
    Ok(())
}
fn relative(p: &Path) -> Result<()> {
    for part in p.components() {
        let Component::Normal(name) = part else {
            anyhow::bail!("{DENIED}")
        };
        component(name)?;
    }
    Ok(())
}
fn local(p: &Path) -> Result<PathBuf> {
    ensure!(
        !p.components().any(|c| matches!(c, Component::ParentDir)),
        "{DENIED}"
    );
    let p = std::path::absolute(p)?;
    let mut parts = p.components();
    ensure!(
        matches!(parts.next(),Some(Component::Prefix(prefix)) if matches!(prefix.kind(),Prefix::Disk(_)))
            && parts.next() == Some(Component::RootDir),
        "{DENIED}"
    );
    relative(parts.as_path())?;
    Ok(p)
}
fn roots(cfg: &Config) -> Result<Vec<PathBuf>> {
    let paths = cfg
        .get("TELEGRAM_ALLOWED_ROOTS")
        .context(DENIED)?
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| local(Path::new(s)))
        .collect::<Result<Vec<_>>>()?;
    ensure!(!paths.is_empty(), "{DENIED}");
    Ok(paths)
}
fn identity(m: &Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}
fn regular(m: &Metadata) -> Result<()> {
    ensure!(
        m.is_file() && m.file_attributes() & REPARSE_POINT == 0 && m.nlink() == 1,
        "{DENIED}"
    );
    Ok(())
}
fn reserved(cfg: &Config, p: &Path, m: Option<&Metadata>) -> Result<()> {
    let absolute = std::path::absolute(p)?.to_string_lossy().to_uppercase();
    for path in reserved_paths(cfg) {
        let path = std::path::absolute(path)?;
        ensure!(
            !Path::new(&absolute).starts_with(path.to_string_lossy().to_uppercase()),
            "{DENIED}"
        );
        if let Some(m) = m
            && path.try_exists()?
        {
            let file = fs::OpenOptions::new()
                .access_mode(0)
                .open(path)
                .context(DENIED)?;
            ensure!(
                identity(m) != identity(&Metadata::from_file(&file)?),
                "{DENIED}"
            );
        }
    }
    Ok(())
}
struct Pinned(Vec<Dir>);
impl Pinned {
    fn dir(&self) -> &Dir {
        self.0.last().expect("pinned drive root")
    }
    fn open(cfg: &Config, root: &Path, rel: &Path, create: bool) -> Result<Self> {
        relative(rel)?;
        let state = if cfg.data_dir.try_exists()? {
            let f = fs::OpenOptions::new()
                .access_mode(0)
                .custom_flags(BACKUP_SEMANTICS)
                .open(&cfg.data_dir)?;
            Some(identity(&Metadata::from_file(&f)?))
        } else {
            None
        };
        let data = std::path::absolute(&cfg.data_dir)?
            .to_string_lossy()
            .to_uppercase();
        let mut pinned = Self(vec![]);
        let mut current = PathBuf::new();
        for part in root.components().chain(rel.components()) {
            current.push(part);
            if matches!(part, Component::Prefix(_)) {
                continue;
            }
            ensure!(current.to_string_lossy().to_uppercase() != data, "{DENIED}");
            if create && current.starts_with(root) && current != root && !current.try_exists()? {
                pinned.dir().create_dir(part.as_os_str()).context(DENIED)?;
            }
            let f = fs::OpenOptions::new()
                .read(true)
                // Like cap-std, allow rename to open the destination directory
                // for FILE_ADD_FILE, but never share deletion of a pinned directory.
                .share_mode(SHARE_READ | SHARE_WRITE)
                .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
                .open(&current)
                .context(DENIED)?;
            let m = Metadata::from_file(&f)?;
            ensure!(
                m.is_dir()
                    && m.file_attributes() & REPARSE_POINT == 0
                    && Some(identity(&m)) != state,
                "{DENIED}"
            );
            pinned.0.push(Dir::from_std_file(f));
        }
        let canonical = current.canonicalize().context(DENIED)?;
        ensure!(
            matches!(canonical.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_))),
            "{DENIED}"
        );
        Ok(pinned)
    }
    fn read(&self, name: &std::ffi::OsStr) -> Result<File> {
        component(name)?;
        let mut opts = OpenOptions::new();
        opts.read(true)
            .share_mode(SHARE_READ)
            .follow(FollowSymlinks::No);
        let file = self.dir().open_with(name, &opts).context(DENIED)?;
        regular(&file.metadata()?)?;
        Ok(file.into_std())
    }
}
pub fn upload(cfg: &Config, path: &str) -> Result<File> {
    ensure!(
        cfg.allow_upload,
        "UPLOAD_DISABLED: explicit send grant required"
    );
    let p = local(Path::new(path))?;
    let roots = roots(cfg)?;
    let root = roots.iter().find(|r| p.starts_with(r)).context(DENIED)?;
    let rel = p.strip_prefix(root)?;
    let dirs = Pinned::open(cfg, root, rel.parent().context(DENIED)?, false)?;
    let file = dirs.read(rel.file_name().context(DENIED)?)?;
    reserved(cfg, &p, Some(&Metadata::from_file(&file)?))?;
    Ok(file)
}
struct Cleanup {
    dirs: Pinned,
    tmp: String,
    staged: (u64, u64),
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Ok(file) = self.dirs.read(self.tmp.as_ref())
            && let Ok(current) = Metadata::from_file(&file)
            && identity(&current) == self.staged
        {
            drop(file);
            let _ = self.dirs.dir().remove_file(&self.tmp);
        }
    }
}
pub struct Stage {
    pub file: File,
    cleanup: Cleanup,
    dest: PathBuf,
}
impl Stage {
    pub fn new(cfg: &Config, subdir: &str, name: &str) -> Result<Self> {
        ensure!(
            cfg.allow_download,
            "DOWNLOAD_DISABLED: explicit media grant required"
        );
        component(name.as_ref())?;
        let root = &roots(cfg)?[0];
        let base = Path::new(cfg.get("TELEGRAM_DOWNLOAD_SUBDIR").unwrap_or(""));
        relative(base)?;
        relative(Path::new(subdir))?;
        let rel = base.join(subdir);
        let dest = root.join(&rel).join(name);
        reserved(cfg, &dest, None)?;
        let dirs = Pinned::open(cfg, root, &rel, true)?;
        let tmp = format!(".{}.tmp", uuid::Uuid::new_v4());
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .share_mode(0)
            .follow(FollowSymlinks::No);
        let file = dirs.dir().open_with(&tmp, &opts)?.into_std();
        let staged = identity(&Metadata::from_file(&file)?);
        Ok(Self {
            file,
            cleanup: Cleanup { dirs, tmp, staged },
            dest,
        })
    }
    pub fn commit(self, cfg: &Config) -> Result<PathBuf> {
        let name = self.dest.file_name().context(DENIED)?;
        let Cleanup { dirs, tmp, staged } = &self.cleanup;
        match dirs.dir().symlink_metadata(name) {
            Ok(m) => {
                ensure!(m.file_attributes() & REPARSE_POINT == 0, "{DENIED}");
                let old = dirs.read(name)?;
                reserved(cfg, &self.dest, Some(&Metadata::from_file(&old)?))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e).context(DENIED),
        }
        self.file.sync_all()?;
        regular(&Metadata::from_file(&self.file)?)?;
        drop(self.file);
        let current = dirs.read(tmp.as_ref())?;
        ensure!(
            identity(&Metadata::from_file(&current)?) == *staged,
            "{DENIED}"
        );
        drop(current);
        dirs.dir()
            .rename(tmp, dirs.dir(), name)
            .context("publish staged download")?;
        Ok(self.dest)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn config(root: &Path) -> Result<Config> {
        Config::from_values(
            [
                ("TELEGRAM_ALLOWED_ROOTS".into(), root.display().to_string()),
                ("TELEGRAM_EXPOSED_TOOLS".into(), "all".into()),
            ]
            .into(),
            &root.join("settings.env"),
        )
    }

    #[test]
    fn upload_and_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let profile = root.join("settings.env");
        let cfg = config(root)?;
        assert!(Stage::new(&cfg, "settings.env/nested", "file").is_err());
        assert!(!profile.exists());
        fs::write(&profile, "private")?;
        assert!(upload(&cfg, profile.to_str().unwrap()).is_err());
        assert!(Stage::new(&cfg, "data", "unsafe").is_err());
        let mut stage = Stage::new(&cfg, "test", "media.bin")?;
        stage.file.write_all(b"sample")?;
        let path = stage.commit(&cfg)?;
        assert_eq!(upload(&cfg, path.to_str().unwrap())?.metadata()?.len(), 6);
        fs::hard_link(&path, root.join("link"))?;
        assert!(upload(&cfg, path.to_str().unwrap()).is_err());
        Ok(())
    }
    #[test]
    fn replace_while_another_download_pins_the_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let cfg = config(root)?;
        let pending = Stage::new(&cfg, "downloads/nested", "other.bin")?;
        let downloads = root.join("downloads");
        let dest = downloads.join("media.bin");
        fs::write(&dest, b"old")?;
        let mut stage = Stage::new(&cfg, "downloads", "media.bin")?;
        stage.file.write_all(b"new")?;
        assert!(fs::rename(&downloads, root.join("moved")).is_err());
        assert!(File::open(downloads.join(&stage.cleanup.tmp)).is_err());
        assert_eq!(fs::read(&dest)?, b"old");
        assert_eq!(stage.commit(&cfg)?, dest);
        assert_eq!(fs::read(&dest)?, b"new");
        let source = upload(&cfg, dest.to_str().unwrap())?;
        assert!(fs::OpenOptions::new().write(true).open(&dest).is_err());
        assert!(fs::remove_file(&dest).is_err());
        drop(source);
        drop(pending);
        assert_eq!(fs::read_dir(downloads.join("nested"))?.count(), 0);
        Ok(())
    }
    #[test]
    fn rejects_special_names() {
        for name in [
            "..",
            "COM1.jpg",
            "LPT²",
            "NUL",
            "folder.",
            "doc.txt:stream",
            "CON .txt",
            "a/b",
            "a\\b",
        ] {
            assert!(component(name.as_ref()).is_err());
        }
    }
}
