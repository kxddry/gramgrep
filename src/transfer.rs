//! Keep directory handles pinned across lookup, staging and publication.
use crate::Config;
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    path::{Component, Path, PathBuf},
};

#[cfg(any(unix, windows))]
const DENIED: &str = "PATH_OUTSIDE_ROOTS: use a safe path under an allowed directory on the MCP server host. For a remote server, transfer local files there first";

#[cfg(any(unix, windows))]
fn download_base(cfg: &Config) -> &Path {
    match cfg.get("TELEGRAM_DOWNLOAD_SUBDIR") {
        None | Some(".") => Path::new(""),
        Some(base) => Path::new(base),
    }
}

#[cfg(any(unix, windows))]
fn reserved_paths(cfg: &Config) -> impl Iterator<Item = PathBuf> + '_ {
    let files = [
        "TG_ENV_FILE",
        "TG_AUDIT_LOG_PATH",
        "TG_MIRROR_DB_PATH",
        "TG_WATCH_DB_PATH",
        "TG_SESSION_PATH",
        "TELEGRAM_SESSION_PATH",
    ];
    std::iter::once(PathBuf::from(".env")).chain(
        files
            .into_iter()
            .filter_map(|key| cfg.get(key))
            .flat_map(|file| {
                ["", "-wal", "-shm", "-journal"]
                    .map(|suffix| PathBuf::from(format!("{file}{suffix}")))
            }),
    )
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::fs::{
        AtFlags, CWD, Mode, OFlags, fstat, mkdirat, openat, renameat, statat, unlinkat,
    };
    use std::{fs, os::unix::fs::MetadataExt};

    const DIR: OFlags = OFlags::DIRECTORY
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::RDONLY);

    fn roots(cfg: &Config) -> Result<Vec<PathBuf>> {
        let roots = cfg
            .get("TELEGRAM_ALLOWED_ROOTS")
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| fs::canonicalize(s).context(DENIED))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            !roots.is_empty(),
            "PATH_OUTSIDE_ROOTS: no transfer roots configured"
        );
        Ok(roots)
    }
    fn relative(p: &Path) -> Result<()> {
        ensure!(
            p.components().all(|c| matches!(c, Component::Normal(_)))
                && !p.as_os_str().to_string_lossy().contains('\\'),
            "{DENIED}"
        );
        Ok(())
    }
    fn directory(root: &Path, rel: &Path, create: bool) -> Result<File> {
        relative(rel)?;
        let mut dir = File::from(openat(CWD, "/", DIR, Mode::empty())?);
        for part in root.strip_prefix("/")? {
            dir = openat(&dir, part, DIR, Mode::empty())
                .context(DENIED)?
                .into();
        }
        for part in rel {
            let next = match openat(&dir, part, DIR, Mode::empty()) {
                Err(rustix::io::Errno::NOENT) if create => {
                    if let Err(e) = mkdirat(&dir, part, Mode::RWXU)
                        && e != rustix::io::Errno::EXIST
                    {
                        return Err(e).context(DENIED);
                    }
                    openat(&dir, part, DIR, Mode::empty())
                }
                result => result,
            };
            dir = next.context(DENIED)?.into();
        }
        Ok(dir)
    }
    fn same(a: &fs::Metadata, b: &fs::Metadata) -> bool {
        a.dev() == b.dev() && a.ino() == b.ino()
    }

    fn protect(cfg: &Config, p: &Path, file: Option<&fs::Metadata>) -> Result<()> {
        let data = std::path::absolute(&cfg.data_dir)?;
        let data = fs::canonicalize(&data).unwrap_or(data);
        ensure!(!p.starts_with(&data), "{DENIED}");
        if let Ok(state) = fs::metadata(&data) {
            for ancestor in p.ancestors().skip(1) {
                if ancestor.try_exists()? {
                    ensure!(!same(&state, &fs::metadata(ancestor)?), "{DENIED}");
                }
            }
        }
        for path in reserved_paths(cfg) {
            let path = std::path::absolute(path)?;
            ensure!(!p.starts_with(&path), "{DENIED}");
            if let Some(meta) = file {
                match fs::metadata(path) {
                    Ok(m) => ensure!(!same(meta, &m), "{DENIED}"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e).context(DENIED),
                }
            }
        }
        Ok(())
    }
    fn read(dir: &File, name: &std::ffi::OsStr) -> Result<File> {
        let f = File::from(
            openat(
                dir,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .context(DENIED)?,
        );
        let meta = f.metadata()?;
        ensure!(meta.is_file() && meta.nlink() == 1, "{DENIED}");
        Ok(f)
    }
    pub fn upload(cfg: &Config, path: &str) -> Result<File> {
        ensure!(
            cfg.allow_upload,
            "UPLOAD_DISABLED: explicit send grant required"
        );
        let p = Path::new(path);
        ensure!(
            !p.components().any(|c| matches!(c, Component::ParentDir)),
            "{DENIED}"
        );
        let p = std::path::absolute(p)?;
        let roots = roots(cfg)?;
        let aliases = cfg
            .get("TELEGRAM_ALLOWED_ROOTS")
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (root, rel) = roots
            .iter()
            .zip(aliases)
            .find_map(|(root, alias)| {
                let prefix = std::path::absolute(alias).ok()?;
                p.strip_prefix(root)
                    .or_else(|_| p.strip_prefix(prefix))
                    .ok()
                    .map(|rel| (root, rel))
            })
            .context(DENIED)?;
        let canonical = root.join(rel);
        let dir = directory(root, rel.parent().context(DENIED)?, false)?;
        let f = read(&dir, rel.file_name().context(DENIED)?)?;
        protect(cfg, &canonical, Some(&f.metadata()?))?;
        Ok(f)
    }
    pub struct Stage {
        dir: File,
        tmp: String,
        dest: PathBuf,
        pub file: File,
    }
    impl Drop for Stage {
        fn drop(&mut self) {
            // A failed commit may have detected a replaced staging path.
            if let Ok(staged) = fstat(&self.file)
                && let Ok(current) = statat(&self.dir, self.tmp.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                && (staged.st_dev, staged.st_ino) == (current.st_dev, current.st_ino)
            {
                let _ = unlinkat(&self.dir, self.tmp.as_str(), AtFlags::empty());
            }
        }
    }
    impl Stage {
        pub fn new(cfg: &Config, subdir: &str, name: &str) -> Result<Self> {
            ensure!(
                cfg.allow_download,
                "DOWNLOAD_DISABLED: explicit media grant required"
            );
            ensure!(
                Path::new(name).file_name() == Some(name.as_ref()),
                "{DENIED}"
            );
            relative(Path::new(name))?;
            let root = &roots(cfg)?[0];
            let base = download_base(cfg);
            relative(base)?;
            relative(Path::new(subdir))?;
            let rel = base.join(subdir);
            let dest = root.join(&rel).join(name);
            protect(cfg, &dest, None)?;
            let dir = directory(root, &rel, true)?;
            protect(cfg, &dest, None)?;
            let tmp = format!(".{}.tmp", uuid::Uuid::new_v4());
            let file = openat(
                &dir,
                tmp.as_str(),
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            )?
            .into();
            Ok(Self {
                dir,
                tmp,
                dest,
                file,
            })
        }
        pub fn commit(self, cfg: &Config) -> Result<PathBuf> {
            let name = self.dest.file_name().context(DENIED)?;
            let parent = self.dest.parent().context(DENIED)?;
            self.file.sync_all()?;
            ensure!(
                same(
                    &self.dir.metadata()?,
                    &directory(parent, Path::new(""), false)?.metadata()?
                ),
                "{DENIED}"
            );
            ensure!(
                same(
                    &self.file.metadata()?,
                    &read(&self.dir, self.tmp.as_ref())?.metadata()?
                ),
                "{DENIED}"
            );
            let existing = match fs::symlink_metadata(&self.dest) {
                Ok(m) => {
                    ensure!(m.is_file() && m.nlink() == 1, "{DENIED}");
                    Some(m)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).context(DENIED),
            };
            protect(cfg, &self.dest, existing.as_ref())?;
            renameat(&self.dir, self.tmp.as_str(), &self.dir, name)?;
            Ok(self.dest.clone())
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn private_atomic_download_and_state_protection() -> Result<()> {
            use std::io::Write;
            let root = tempfile::tempdir()?;
            let base = root.path().canonicalize()?;
            let profile = base.join("settings");
            fs::write(&profile, "private")?;
            let settings = [
                ("TELEGRAM_ALLOWED_ROOTS".into(), base.display().to_string()),
                ("TELEGRAM_EXPOSED_TOOLS".into(), "all".into()),
            ]
            .into();
            let cfg = Config::from_values(settings, &profile)?;
            assert!(upload(&cfg, profile.to_str().unwrap()).is_err());
            assert!(Stage::new(&cfg, "", "settings").is_err());
            assert!(Stage::new(&cfg, "data/nested", "test").is_err());
            assert!(!base.join("data").exists());
            assert!(Stage::new(&cfg, "../unsafe", "test").is_err());
            assert!(Stage::new(&cfg, "", "../test").is_err());
            let mut stage = Stage::new(&cfg, "folder", "test")?;
            stage.file.write_all(b"hello")?;
            assert!(!stage.dest.exists());
            let path = stage.commit(&cfg)?;
            assert_eq!(fs::read(&path)?, b"hello");
            assert_eq!(
                upload(&cfg, path.to_str().unwrap())?.metadata()?.mode() & 0o777,
                0o600
            );
            let stage = Stage::new(&cfg, "folder", "test")?;
            drop(stage);
            assert_eq!(fs::read_dir(base.join("folder"))?.count(), 1);
            let stage = Stage::new(&cfg, "folder", "test")?;
            fs::remove_file(&path)?;
            std::os::unix::fs::symlink(&profile, &path)?;
            assert!(stage.commit(&cfg).is_err());
            assert_eq!(fs::read(&profile)?, b"private");
            let cfg = Config::from_values(Default::default(), &profile)?;
            assert!(Stage::new(&cfg, "", "test").is_err());
            assert!(upload(&cfg, path.to_str().unwrap()).is_err());
            Ok(())
        }
        #[test]
        fn cleanup_preserves_replaced_paths_and_reserved_parents() -> Result<()> {
            let root = tempfile::tempdir()?;
            let base = root.path().canonicalize()?;
            let profile = base.join("settings");
            let cfg = Config::from_values(
                [
                    ("TELEGRAM_ALLOWED_ROOTS".into(), base.display().to_string()),
                    ("TELEGRAM_EXPOSED_TOOLS".into(), "all".into()),
                ]
                .into(),
                &profile,
            )?;
            assert!(Stage::new(&cfg, "settings/nested", "media.bin").is_err());
            assert!(!profile.exists());
            let stage = Stage::new(&cfg, "", "media.bin")?;
            let temp = base.join(&stage.tmp);
            fs::remove_file(&temp)?;
            fs::write(&temp, "unrelated")?;
            assert!(stage.commit(&cfg).is_err());
            assert_eq!(fs::read(&temp)?, b"unrelated");
            assert!(!base.join("media.bin").exists());
            assert!(directory(&base.join("missing"), Path::new("new"), true).is_err());
            assert!(!base.join("missing").exists());
            Ok(())
        }
        #[test]
        fn rejects_escapes_links_and_nonfiles() -> Result<()> {
            let root = tempfile::tempdir()?;
            let p = root.path().canonicalize()?;
            let dir = directory(&p, Path::new("a/b"), true)?;
            let base = p.join("a/b");
            fs::write(base.join("source"), b"ok")?;
            let original = read(&dir, "source".as_ref())?;
            fs::hard_link(base.join("source"), base.join("hard"))?;
            std::os::unix::fs::symlink("source", base.join("link"))?;
            std::os::unix::fs::symlink("/", p.join("outside"))?;
            assert!(read(&dir, "hard".as_ref()).is_err());
            assert!(read(&dir, "link".as_ref()).is_err());
            assert!(read(&dir, ".".as_ref()).is_err());
            assert!(same(
                &original.metadata()?,
                &fs::metadata(base.join("source"))?
            ));
            for unsafe_path in ["../x", "a/../../b", "/tmp", "outside/tmp", "a\\.."] {
                assert!(directory(&p, Path::new(unsafe_path), false).is_err());
            }
            Ok(())
        }
    }
}
#[cfg(unix)]
pub use platform::{Stage, upload};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Stage, upload};
#[cfg(not(any(unix, windows)))]
pub fn upload(_: &Config, _: &str) -> Result<File> {
    anyhow::bail!("UPLOAD_DISABLED: descriptor sandbox unavailable")
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use std::{fs, io::Write};

    fn config(root: &Path, base: &str) -> Result<Config> {
        Config::from_values(
            [
                ("TELEGRAM_ALLOWED_ROOTS".into(), root.display().to_string()),
                ("TELEGRAM_DOWNLOAD_SUBDIR".into(), base.into()),
                ("TELEGRAM_EXPOSED_TOOLS".into(), "media".into()),
            ]
            .into(),
            &root.join("settings.env"),
        )
    }

    fn check_download(base: &str, subdir: &str, expected: &str) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let cfg = config(root, base)?;
        let mut stage = Stage::new(&cfg, subdir, "media.bin")?;
        stage.file.write_all(b"sample")?;
        let path = stage.commit(&cfg)?;
        assert_eq!(path.canonicalize()?, root.join(expected).canonicalize()?);
        assert_eq!(fs::read(path)?, b"sample");
        Ok(())
    }

    #[test]
    fn dot_downloads_to_root() -> Result<()> {
        check_download(".", "", "media.bin")
    }

    #[test]
    fn dot_preserves_request_subdir() -> Result<()> {
        check_download(".", "chat/audio", "chat/audio/media.bin")
    }

    #[test]
    fn empty_and_nested_download_bases() -> Result<()> {
        check_download("", "chat", "chat/media.bin")?;
        check_download("telegram/files", "chat", "telegram/files/chat/media.bin")
    }

    #[test]
    fn rejects_escapes_in_download_base_and_request() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("root");
        fs::create_dir(&root)?;
        let cfg = config(&root, ".")?;
        for path in ["../outside", r"..\outside", dir.path().to_str().unwrap()] {
            assert!(Stage::new(&cfg, path, "media.bin").is_err(), "{path}");
            let invalid = config(&root, path)?;
            assert!(Stage::new(&invalid, "", "media.bin").is_err(), "{path}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), root.join("link"))?;
            assert!(Stage::new(&cfg, "link/outside", "media.bin").is_err());
        }
        assert!(!dir.path().join("outside").exists());
        Ok(())
    }
}
