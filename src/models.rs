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

pub struct Model {
    pub id: &'static str,
    pub description: &'static str,
    pub bytes: u64,
    files: &'static [Asset],
}

const GIGAAM: &str = "https://huggingface.co/handy-computer/gigaam-v4-e2e-rnnt-gguf/resolve/442d9ac7b0e71f6db48ad8021600a51bf48509c8";
const WHISPER: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1";
#[cfg(feature = "tinyasr")]
const TINYASR: &str = "https://raw.githubusercontent.com/dkaraush/tinyasr/fd0f28d69037f8910ae432377334c790bdc21016/models";

const fn model(id: &'static str, description: &'static str, files: &'static [Asset]) -> Model {
    let mut bytes = 0;
    let mut i = 0;
    while i < files.len() {
        bytes += files[i].bytes;
        i += 1;
    }
    Model {
        id,
        description,
        bytes,
        files,
    }
}

const MODELS: &[Model] = &[
    model(
        "gigaam-v4",
        "GigaAM v4, Russian and English, CPU or Metal, punctuation",
        &[Asset {
            name: "gigaam-v4-e2e-rnnt-Q8_0.gguf",
            bytes: 255_076_352,
            sha256: "debd6179b9948beba5c60c0944285e577f732610dd50dee1233884e4b46e3e29",
        }],
    ),
    model(
        "base.en",
        "Whisper Base English only, light CPU",
        &[Asset {
            name: "ggml-base.en-q5_1.bin",
            bytes: 59_721_011,
            sha256: "4baf70dd0d7c4247ba2b81fafd9c01005ac77c2f9ef064e00dcf195d0e2fdd2f",
        }],
    ),
    model(
        "base",
        "Whisper Base multilingual, low memory, lower accuracy",
        &[Asset {
            name: "ggml-base-q5_1.bin",
            bytes: 59_707_625,
            sha256: "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
        }],
    ),
    model(
        "small",
        "Whisper Small multilingual, balanced CPU and accuracy",
        &[Asset {
            name: "ggml-small-q5_1.bin",
            bytes: 190_085_487,
            sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
        }],
    ),
    model(
        "turbo",
        "Whisper Large v3 Turbo multilingual, higher accuracy, most RAM and CPU",
        &[Asset {
            name: "ggml-large-v3-turbo-q5_0.bin",
            bytes: 574_041_195,
            sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        }],
    ),
    #[cfg(feature = "tinyasr")]
    model(
        "tinyasr",
        "TinyASR + Silero VAD (GPL), en/ru/uk only, switches between phrases, low memory",
        &[
            Asset {
                name: "en-ru-uk.tzf.gz",
                bytes: 33_400_935,
                sha256: "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53",
            },
            Asset {
                name: "silero_vad.onnx.gz",
                bytes: 1_936_861,
                sha256: "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13",
            },
        ],
    ),
];

// Whisper language tokens, in model order. Only v3 and later have yue.
const LANGUAGES: &str = "en zh de es ru ko fr ja pt tr pl ca nl ar sv it id
    hi fi vi he uk el ms cs ro da hu ta no th ur hr bg lt la mi ml cy sk te fa
    lv bn sr az sl kn et mk br eu is hy ne mn bs kk sq sw gl mr pa si km sn yo so
    af oc ka be tg sd gu am yi lo uz fo ht ps tk nn mt sa lb my bo tl mg as tt
    haw ln ha ba jw su yue";

/// A single language fixes the decoder. Multiple codes describe the expected
/// languages for model selection. Whisper then detects the dominant language.
pub fn choices(languages: &str) -> Result<Vec<&'static Model>> {
    let langs: Vec<_> = languages.split(',').map(str::trim).collect();
    if languages != "auto" {
        for (i, code) in langs.iter().enumerate() {
            ensure!(
                !langs[..i].contains(code)
                    && LANGUAGES.split_whitespace().any(|token| token == *code),
                "use auto or distinct Whisper language codes such as ru,en"
            );
        }
    }
    let regional = langs.iter().all(|l| matches!(*l, "en" | "ru" | "uk"));
    let bilingual = langs.iter().all(|l| matches!(*l, "en" | "ru"));
    let small_cpu = std::thread::available_parallelism().is_ok_and(|n| n.get() <= 2);
    let recommended = if langs == ["en"] {
        "base.en"
    } else if cfg!(feature = "tinyasr") && regional && (small_cpu || langs.contains(&"uk")) {
        "tinyasr"
    } else if bilingual {
        "gigaam-v4"
    } else if langs.contains(&"yue")
        || (cfg!(all(target_os = "macos", target_arch = "aarch64"))
            && (languages == "auto" || langs.len() > 1))
    {
        "turbo"
    } else if small_cpu {
        "base"
    } else {
        "small"
    };
    let mut options: Vec<_> = MODELS
        .iter()
        .filter(|model| match model.id {
            "gigaam-v4" => bilingual || languages == "auto",
            "base.en" => langs == ["en"],
            "base" | "small" => !langs.contains(&"yue"),
            "tinyasr" => regional || languages == "auto",
            _ => true,
        })
        .collect();
    options.sort_by_key(|m| m.id != recommended);
    Ok(options)
}

pub(crate) fn selected(cfg: &Config) -> Result<&'static Model> {
    let name = cfg
        .get("TELEGRAM_TRANSCRIBE_LOCAL_MODEL")
        .context("select a local speech model with 'tdotme setup'")?;
    choices(cfg.get("TELEGRAM_TRANSCRIBE_LANGUAGES").unwrap_or("auto"))?
        .into_iter().find(|m| m.id == name)
        .context("local speech model unavailable for this build or language selection, run 'tdotme setup'")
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
    let base = match model.id {
        "gigaam-v4" => GIGAAM,
        #[cfg(feature = "tinyasr")]
        "tinyasr" => TINYASR,
        _ => WHISPER,
    };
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
            .get(format!("{base}/{}", asset.name))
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
        assert_eq!(choices("en")?[0].id, "base.en");
        assert_eq!(choices("yue")?[0].id, "turbo");
        for bad in ["", "en,", "ru,ru", "auto,en", "xx", "english", "RU"] {
            assert!(choices(bad).is_err());
        }
        let mixed = choices("ru, en")?;
        assert!(matches!(mixed[0].id, "gigaam-v4" | "tinyasr"));
        assert!(!mixed.iter().any(|m| m.id == "base.en"));
        assert_eq!(
            mixed.iter().any(|m| m.id == "tinyasr"),
            cfg!(feature = "tinyasr")
        );
        assert!(
            !choices("fr,en")?
                .iter()
                .any(|m| matches!(m.id, "tinyasr" | "gigaam-v4"))
        );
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
