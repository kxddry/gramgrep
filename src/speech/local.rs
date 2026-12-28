use super::*;
use crate::{Config, models};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use transcribe_cpp::{CancelToken, DeviceType, Model, RunOptions, SessionOptions, TimestampKind};

mod hex;

const RATE: usize = 16_000;
const MAX_SAMPLES: usize = RATE * 3600;
#[cfg(feature = "tinyasr")]
const MAX_THREADS: usize = 4;
const INVALID: &str = "NO_AUDIO: could not decode audio";
const UNAVAILABLE: &str =
    "LOCAL_MODEL_UNAVAILABLE: run 'tdotme setup' to verify or reinstall the model";

// Telegram Ogg/Opus passes through anonymous pipes only. Videos needing
// seekable input use the same guarded audio extraction as cloud transcription.
async fn decode(bytes: &[u8]) -> Result<Vec<f32>> {
    let mut child = crate::decoder::command("ffmpeg")?
        .stdin(Stdio::piped())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-max_alloc",
            "33554432",
            "-protocol_whitelist",
            "pipe",
            "-format_whitelist",
            "ogg,mp3,wav,flac,aac,opus,matroska,webm",
            "-max_streams",
            "16",
            "-threads",
            "1",
            "-i",
            "pipe:0",
            "-map",
            "0:a:0",
            "-vn",
            "-ac",
            "1",
            "-ar",
            &RATE.to_string(),
            "-f",
            "s16le",
            "pipe:1",
        ])
        .spawn()
        .context("FFMPEG_UNAVAILABLE: cannot start ffmpeg")?;
    let mut input = child.stdin.take().context(INVALID)?;
    let limit = MAX_SAMPLES * size_of::<i16>();
    let mut output = child.stdout.take().context(INVALID)?.take(limit as u64 + 1);
    let mut pcm = Vec::new();
    let write = async move {
        input.write_all(bytes).await.context(INVALID)?;
        drop(input);
        Ok::<_, anyhow::Error>(())
    };
    let read = async {
        let n = output.read_to_end(&mut pcm).await.context(INVALID)?;
        ensure!(n <= limit, "MEDIA_TOO_LARGE: audio exceeds one hour");
        ensure!(n > 0 && n.is_multiple_of(2), INVALID);
        Ok(())
    };
    tokio::try_join!(write, read)?;
    ensure!(child.wait().await.context(INVALID)?.success(), INVALID);
    Ok(pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| f32::from(i16::from_le_bytes(*p)) / -f32::from(i16::MIN))
        .collect())
}

pub(super) enum Engine {
    Native(Model),
    #[cfg(feature = "tinyasr")]
    Tiny(Box<tinyasr::Models>),
}

#[cfg(feature = "tinyasr")]
fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_THREADS)
}

// GigaAM returns timed SentencePiece tokens without words or segments.
// Keep punctuation with its sentence and start a new segment after a pause.
fn token_segments(tokens: &[transcribe_cpp::Token], offset: f64) -> Vec<Value> {
    const PAUSE_MS: i64 = 600;
    tokens
        .chunk_by(|a, b| !a.text.ends_with(['.', '?', '!']) && b.t0_ms - a.t1_ms < PAUSE_MS)
        .map(|part| {
            let text = part
                .iter()
                .map(|t| t.text.as_str())
                .collect::<String>()
                .replace('▁', " ");
            let start = offset + part[0].t0_ms as f64 / 1000.;
            let end = offset + part.last().unwrap().t1_ms as f64 / 1000.;
            json!({"start":start,"end":end,"text":text.trim()})
        })
        .collect()
}

impl Engine {
    fn load(cfg: &Config, model: &models::Model) -> Result<Self> {
        let files = model.load(cfg)?;
        #[cfg(feature = "tinyasr")]
        if model.id == "tinyasr" {
            use std::io::Read;
            fn unpack(file: &std::path::Path) -> Result<Vec<u8>> {
                let mut data = Vec::new();
                const LIMIT: u64 = 64 << 20;
                flate2::read::GzDecoder::new(std::fs::File::open(file)?)
                    .take(LIMIT + 1)
                    .read_to_end(&mut data)?;
                ensure!(data.len() as u64 <= LIMIT, "oversized TinyASR model");
                Ok(data)
            }
            let mut m = tinyasr::Models::load(tinyasr::Files {
                asr: &unpack(&files[0])?,
                vad: &unpack(&files[1])?,
            })
            .map_err(anyhow::Error::msg)?;
            m.set_threads(threads());
            return Ok(Self::Tiny(Box::new(m)));
        }
        transcribe_cpp::disable_logging();
        Ok(Self::Native(Model::load(&files[0])?))
    }

    fn run(
        &self,
        audio: Vec<f32>,
        definition: &models::Model,
        languages: &str,
        cancel: &CancelToken,
    ) -> Result<Value> {
        match self {
            Self::Native(model) => native(model, definition, audio, languages, cancel),
            #[cfg(feature = "tinyasr")]
            Self::Tiny(m) => {
                let mut segments = Vec::new();
                let langs: Vec<_> = languages
                    .split(',')
                    .map(str::trim)
                    .filter(|s| *s != "auto")
                    .collect();
                for words in tinyasr::Transcription::new(m, &audio, &langs, tinyasr::DEFAULT_BEAM) {
                    ensure!(!cancel.is_cancelled(), "cancelled");
                    if let (Some(first), Some(last)) = (words.first(), words.last()) {
                        let mut text = String::new();
                        for word in &words {
                            if !word.join && !text.is_empty() {
                                text.push(' ');
                            }
                            text.push_str(&word.text);
                        }
                        segments.push(json!({"text":text,"start":first.start,"end":last.end}));
                    }
                }
                let text = segments
                    .iter()
                    .filter_map(|s| s["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                Ok(json!({"text":text,"segments":segments}))
            }
        }
    }
}

fn native(
    model: &Model,
    definition: &models::Model,
    mut audio: Vec<f32>,
    languages: &str,
    cancel: &CancelToken,
) -> Result<Value> {
    let caps = model.capabilities()?;
    // Follow Hex's gguf_session: on GPU the decoder runs on the calling thread.
    let mut options = SessionOptions::default();
    if matches!(
        model.device()?.device_type,
        DeviceType::Gpu | DeviceType::Igpu
    ) {
        options.n_threads = 1;
    }
    let mut session = model.session_with(&options)?;
    session.set_cancel_token(cancel);
    let run = RunOptions {
        language: definition.hint(languages),
        timestamps: match caps.max_timestamp_kind {
            TimestampKind::None => TimestampKind::None,
            _ => TimestampKind::Auto,
        },
        ..Default::default()
    };
    hex::prepare(&mut audio, definition.id == "parakeet_unified_en");
    let mut segments = Vec::new();
    let mut texts = Vec::new();
    for range in hex::timed_ranges(&audio, caps.max_audio_ms) {
        ensure!(!cancel.is_cancelled(), "cancelled");
        let offset = range.start as f64 / RATE as f64;
        let piece = &audio[range];
        if piece.iter().all(|sample| *sample == 0.) {
            continue;
        }
        let result = session.run(piece, &run)?;
        ensure!(
            !session.was_truncated() && !session.was_aborted(),
            "incomplete speech recognition"
        );
        if !result.text.trim().is_empty() {
            texts.push(result.text);
        }
        if result.segments.is_empty() {
            segments.extend(token_segments(&result.tokens, offset));
        }
        for s in result.segments {
            let start = offset + s.t0_ms.max(0) as f64 / 1000.;
            let end = offset + s.t1_ms.max(s.t0_ms).max(0) as f64 / 1000.;
            segments.push(json!({"text":s.text,"start":start,"end":end}));
        }
    }
    let text = texts.iter().map(|s| s.trim()).collect::<Vec<_>>().join(" ");
    Ok(json!({"text":text,"segments":segments}))
}

struct CancelOnDrop(CancelToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) async fn recognize(app: &App, bytes: &[u8], mime: &str, timed: bool) -> Result<Value> {
    let cfg = app.config.clone();
    let model = models::selected(&cfg)?;
    ensure!(
        !timed || model.id != "qwen3_asr_06_b",
        "TIMESTAMPS_UNAVAILABLE: Qwen3-ASR provides text only"
    );
    // Serialize decoding and inference per profile. Moving the guard into the
    // blocking task keeps that bound even if the request times out.
    let mut engine = app.events.speech().engine.clone().lock_owned().await;
    let (audio, offset) = {
        let _permit = app.decoder.acquire().await?;
        let extracted;
        let (input, offset) = if external::video(bytes, mime) {
            extracted = external::extract(bytes).await?;
            (extracted.0.as_slice(), extracted.1)
        } else {
            (bytes, 0.)
        };
        (
            timeout(Duration::from_secs(30), decode(input))
                .await
                .context("TIMEOUT: audio decoding")??,
            offset,
        )
    };
    let cancel = CancelToken::new();
    let _guard = CancelOnDrop(cancel.clone());
    let payload = tokio::task::spawn_blocking(move || {
        if engine.is_none() {
            *engine = Some(Engine::load(&cfg, model).context(UNAVAILABLE)?);
        }
        engine
            .as_ref()
            .unwrap()
            .run(
                audio,
                model,
                cfg.get("TELEGRAM_TRANSCRIBE_LANGUAGES").unwrap_or("auto"),
                &cancel,
            )
            .context("TRANSCRIBE_FAILED: local recognition failed")
    })
    .await
    .context("TRANSCRIBE_FAILED: local recognition stopped")??;
    external::result(&payload, model.id, timed, offset, "local")
}

#[test]
fn joins_timestamped_tokens_at_punctuation_and_pauses() {
    use transcribe_cpp::Token;
    let token = |text: &str, ms| Token {
        text: text.to_owned(),
        t0_ms: ms,
        t1_ms: ms + 40,
        ..Default::default()
    };
    let tokens = [
        token("▁Доб", 0),
        token("рое", 40),
        token("▁утро!", 80),
        token("▁Next", 240),
        token("▁question", 1240),
    ];
    assert_eq!(
        token_segments(&tokens, 0.),
        vec![
            json!({"start":0.0,"end":0.12,"text":"Доброе утро!"}),
            json!({"start":0.24,"end":0.28,"text":"Next"}),
            json!({"start":1.24,"end":1.28,"text":"question"}),
        ]
    );
}
