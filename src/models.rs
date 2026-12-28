//! Setup is the only network path for local models. Both setup and inference
//! authenticate the exact bytes before handing them to a model parser.
use crate::Config;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

struct Asset {
    name: &'static str,
    bytes: u64,
    sha256: &'static str,
}

mod catalog;
use catalog::MODELS;

pub struct Model {
    pub id: &'static str,
    pub description: &'static str,
    languages: &'static [&'static str],
    accepts_hint: bool,
    base: &'static str,
    files: &'static [Asset],
}

impl Model {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|file| file.bytes).sum()
    }

    fn supports(&self, codes: &[&str]) -> bool {
        if codes.is_empty() {
            self.languages.len() > 1
        } else {
            codes.iter().all(|code| self.languages.contains(code))
        }
    }

    // Hex's runtime_language_hint: Parakeet v3/Ultra and GigaAM v3 have no
    // prompt input. Qwen's forced Chinese prompt transliterates English words.
    pub(crate) fn hint(&self, languages: &str) -> Option<String> {
        (self.accepts_hint
            && languages != "auto"
            && !languages.contains(',')
            && !(self.id == "qwen3_asr_06_b" && languages == "zh"))
            .then(|| languages.trim().to_owned())
    }
}

fn language_codes(languages: &str) -> Result<Vec<&str>> {
    if languages == "auto" {
        return Ok(Vec::new());
    }
    let codes: Vec<_> = languages.split(',').map(str::trim).collect();
    for (i, code) in codes.iter().enumerate() {
        ensure!(
            !codes[..i].contains(code) && MODELS.iter().any(|m| m.languages.contains(code)),
            "use auto or distinct language codes supported by a local model, e.g. ru,en"
        );
    }
    Ok(codes)
}

pub fn choices(languages: &str) -> Result<Vec<&'static Model>> {
    let codes = language_codes(languages)?;
    // Hex 3.9.1 choices_for_runtime for explicit languages. VoiceInk's
    // Parakeet Ultra recommendation covers Auto and mixed European speech.
    let preferred = match codes.as_slice() {
        ["en"] => "parakeet_unified_en",
        ["ru"] => "gigaam_v3",
        ["ar" | "el"] => "cohere_transcribe_2",
        ["zh" | "yue" | "ko" | "vi"] => "qwen3_asr_06_b",
        [_] => "parakeet_v3",
        _ => "parakeet_ultra",
    };
    let mut options: Vec<_> = MODELS.iter().filter(|m| m.supports(&codes)).collect();
    ensure!(
        !options.is_empty(),
        "no local model covers all selected languages"
    );
    options.sort_by_key(|m| m.id != preferred);
    Ok(options)
}

pub fn resolve(id: &str, languages: &str) -> Result<&'static Model> {
    let codes = language_codes(languages)?;
    let model = MODELS
        .iter()
        .find(|m| m.id == id)
        .context("unknown local model in this build, run 'tdotme setup'")?;
    ensure!(
        model.supports(&codes),
        "incompatible languages for {id}, supported codes: {}",
        model.languages.join(",")
    );
    Ok(model)
}

pub(crate) fn selected(cfg: &Config) -> Result<&'static Model> {
    let name = cfg
        .get("TELEGRAM_TRANSCRIBE_LOCAL_MODEL")
        .context("select a local speech model with 'tdotme setup'")?;
    let languages = cfg.get("TELEGRAM_TRANSCRIBE_LANGUAGES").unwrap_or("auto");
    if name == catalog::LEGACY_GIGAAM.id
        && catalog::LEGACY_GIGAAM.supports(&language_codes(languages)?)
    {
        return Ok(&catalog::LEGACY_GIGAAM);
    }
    resolve(name, languages)
}

impl Asset {
    fn verified(&self, dir: &Path) -> Result<Option<PathBuf>> {
        let path = dir.join(self.name);
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(meta.is_file(), "expected a regular model file");
        if meta.len() != self.bytes {
            return Ok(None);
        }
        let mut hash = Sha256::new();
        let size = io::copy(&mut fs::File::open(&path)?.take(self.bytes + 1), &mut hash)?;
        Ok((size == self.bytes && hex::encode(hash.finalize()) == self.sha256).then_some(path))
    }

    async fn fetch(&self, dir: &Path, mut response: reqwest::Response) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let mut hash = Sha256::new();
        let mut received = 0;
        while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
            received += chunk.len() as u64;
            ensure!(received <= self.bytes, "oversized model file");
            hash.update(&chunk);
            tmp.write_all(&chunk)?;
        }
        ensure!(
            received == self.bytes && hex::encode(hash.finalize()) == self.sha256,
            "model size or SHA-256 mismatch"
        );
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join(self.name))?;
        Ok(())
    }
}

impl Model {
    pub(crate) fn load(&self, cfg: &Config) -> Result<Vec<PathBuf>> {
        let dir = cfg.data_dir.join("models");
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "expected a real models directory"
        );
        self.files
            .iter()
            .map(|asset| {
                asset
                    .verified(&dir)?
                    .context("missing or corrupt speech model")
            })
            .collect()
    }
}

/// Offline diagnostic. The server still checks the model before first use.
pub fn verify(cfg: &Config) -> Result<&'static str> {
    let model = selected(cfg)?;
    crate::decoder::command("ffmpeg")?;
    model
        .load(cfg)
        .context("missing or corrupt local model, run 'tdotme setup'")?;
    Ok(model.id)
}

pub async fn install(cfg: &Config) -> Result<()> {
    let model = selected(cfg)?;
    crate::decoder::command("ffmpeg")?;
    let dir = cfg.data_dir.join("models");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&cfg.data_dir)?;
    ensure!(
        cfg.data_dir.symlink_metadata()?.is_dir(),
        "expected a real data directory"
    );
    builder.create(&dir)?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "expected a real models directory"
    );
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(30 * 60))
        .build()?;
    for asset in model.files {
        if asset.verified(&dir)?.is_some() {
            eprintln!("Reusing verified {}", asset.name);
            continue;
        }
        eprintln!(
            "Downloading {} ({:.1} MiB) and verifying SHA-256…",
            asset.name,
            asset.bytes as f64 / (1 << 20) as f64
        );
        let response = client
            .get(format!("{}/{}", model.base, asset.name))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.without_url())
            .context("model download failed, retry setup")?;
        asset
            .fetch(&dir, response)
            .await
            .context("model installation failed, retry setup")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recommends_compatible_models_only() -> Result<()> {
        for (langs, recommended) in [
            ("en", "parakeet_unified_en"),
            ("ru", "gigaam_v3"),
            ("ru, en", "parakeet_ultra"),
            ("auto", "parakeet_ultra"),
            ("uk", "parakeet_v3"),
            ("zh", "qwen3_asr_06_b"),
            ("ar", "cohere_transcribe_2"),
        ] {
            assert_eq!(choices(langs)?[0].id, recommended);
        }
        for bad in [
            "", "en,", "ru,ru", "auto,en", "xx", "english", "RU", "uk,zh",
        ] {
            assert!(choices(bad).is_err());
        }
        let mixed = choices("en,ru")?;
        assert!(
            !mixed
                .iter()
                .any(|m| m.id.starts_with("gigaam") || m.id == "parakeet_unified_en")
        );
        assert_eq!(
            mixed.iter().any(|m| m.id == "tinyasr"),
            cfg!(feature = "tinyasr")
        );
        assert!(resolve("parakeet_v3", "ru")?.hint("ru").is_none());
        assert!(resolve("parakeet_ultra", "en")?.hint("en").is_none());
        assert!(resolve("qwen3_asr_06_b", "zh")?.hint("zh").is_none());
        assert!(resolve("gigaam_v3", "en").is_err());
        assert!(resolve("base", "auto").is_err());
        for model in MODELS {
            for file in model.files {
                assert_eq!(hex::decode(file.sha256)?.len(), 32);
                assert!(file.bytes > 0);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn verification_is_atomic_and_recoverable() -> Result<()> {
        use axum::{Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let router = Router::new().route(
            "/{body}",
            get(|axum::extract::Path(body): axum::extract::Path<String>| async move { body }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let asset = Asset {
            name: "model",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = root.join(asset.name);
        assert!(asset.verified(root)?.is_none());
        fs::write(&file, b"old")?;
        assert!(asset.verified(root)?.is_none());
        for body in ["ab", "bad", "abcd"] {
            assert!(
                asset
                    .fetch(root, reqwest::get(format!("{base}/{body}")).await?)
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(&file)?, b"old");
            assert_eq!(fs::read_dir(root)?.count(), 1);
        }
        asset
            .fetch(root, reqwest::get(format!("{base}/abc")).await?)
            .await?;
        task.abort();
        assert_eq!(asset.verified(root)?.as_ref(), Some(&file));
        #[cfg(unix)]
        {
            fs::rename(&file, root.join("other"))?;
            std::os::unix::fs::symlink("other", &file)?;
            assert!(asset.verified(root).is_err());
        }
        Ok(())
    }
}
