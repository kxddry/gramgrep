# Voice transcription

Run `tdotme setup` in a private terminal, skip any unrelated groups and choose **Voice transcription**. Choose `local` for offline recognition, `external` for an OpenAI-compatible endpoint, `telegram` for Premium recognition while reading, or `off` to stop new transcription. Enter keeps the current mode. You can install a model before signing in.

For a headless server with Russian and English messages, install FFmpeg and run the following command using the same profile and filesystem as the server.

```sh
tdotme setup --env-file "$HOME/.config/tdotme/.env" --local-model gigaam-v4 --languages ru,en
```

This standalone action installs only the selected model, sets local recognition and turns off Telegram recognition on read. Switching providers clears incompatible background rules. A key left in the profile cannot trigger an upload in local mode. Restart your server when ready. The running process keeps its original settings. Check for environment overrides, especially `TG_DATA_DIR`, and inspect `health.data.speech`.

## Choose a model

Enter one language code, multiple comma-separated codes or `auto`. The wizard filters out incompatible models, marks a recommendation and keeps a compatible previous selection as the default. Pick the ID explicitly to override it.

| ID | Download | Use it for |
| --- | ---: | --- |
| `gigaam-v4` | 243.3 MiB | Russian, English or a combination. The usual recommendation for `ru` and `ru,en`. Includes punctuation. |
| `base.en` | 57.0 MiB | English only. Select `en` explicitly. |
| `base` | 56.9 MiB | Multilingual speech on a small CPU server. Expect more errors. |
| `small` | 181.3 MiB | Multilingual speech with a moderate CPU and RAM budget. |
| `turbo` | 547.4 MiB | Whisper Large v3 Turbo for a larger language mix, recommended for auto on Apple silicon. Highest memory demand here. |
| `tinyasr` | 33.7 MiB | Optional build. English, Russian and Ukrainian in one pack with Silero VAD. Useful on a small server or for Ukrainian. |

The default build uses [transcribe.cpp](https://github.com/handy-computer/transcribe.cpp/tree/v0.6.0) via its [Rust bindings](https://docs.rs/transcribe-cpp/0.6.0/transcribe_cpp/). It runs on CPU on Linux and supports Metal on macOS. [GigaAM v4](https://huggingface.co/ai-sage/GigaAM-v4) uses [Q8_0 GGUF](https://huggingface.co/handy-computer/gigaam-v4-e2e-rnnt-gguf). [Whisper](https://github.com/openai/whisper#available-models-and-languages) uses [quantized GGML files](https://huggingface.co/ggerganov/whisper.cpp). Both model families have MIT-licensed weights. No Python runtime, model server or GUI is required.

A single code supplies a language hint. Several codes guide the choice of model. Whisper detects the dominant language and may normalize short foreign phrases into it. GigaAM v4 uses its bilingual mode for `ru,en`. TinyASR evaluates candidate languages per speech fragment in the pinned crate. No model guarantees exact switches within a sentence. Check names, numbers and short code switches against the recording where possible.

Models load lazily. One server holds one model and serializes local jobs. Each job uses up to four CPU threads. The 25 MiB input limit also applies to local requests. Decoding is limited to one hour of mono 16 kHz audio, about 220 MiB of float samples at the limit, plus decoder buffers and model memory. On a small server start with short clips. For longer jobs tune `TELEGRAM_TOOL_TIMEOUT_SECONDS` (default 55) and the MCP client's timeout. Video extraction also needs `ffprobe`.

For scale, the release test below ran on macOS arm64 (Apple M6) with a 78-second synthetic Russian/English Ogg/Opus message. In separate processes, `/usr/bin/time -l` reported peak resident sizes of 153 MiB for GigaAM v4, 234 MiB for Base, 237 MiB for TinyASR, 423 MiB for Small and 798 MiB for Turbo. Each run included opening a disposable mirror, checking the model, recognition and cached reads. These are single-run process measurements. Allow additional memory for GPU allocations, FFmpeg and live accounts. An English-only clip was used to check Base English separately.

### Telegram and TinyASR

[Telegram's Android client](https://github.com/DrKLO/Telegram/blob/master/TMessagesProj/src/main/java/org/telegram/ui/Dictation/DictationAsr.java) and [Desktop client](https://github.com/telegramdesktop/tdesktop/blob/dev/Telegram/SourceFiles/speech/speech_transcriber.cpp) use TinyASR for on-device speech. [Telegram's model card](https://huggingface.co/TelegramMessenger/TinyASR) describes 38 INT4 language packs covering 75 languages and script variants. This build offers the `en-ru-uk.tzf.gz` pack and `silero_vad.onnx.gz`. The Rust loader handles both. TinyLID and paragraph formatting are optional upstream components and are omitted here.

[TinyASR code and models](https://github.com/dkaraush/tinyasr#license) are GPL-3.0-or-later. They are opt-in for source builds. Review the license before distributing a combined binary. The pinned [0.1.0 file API](https://docs.rs/crate/tinyasr/0.1.0/source/src/file.rs) supports per-fragment language selection. The [newer upstream API](https://github.com/dkaraush/tinyasr/blob/39021c5372df3d311c9968583c60331e03ab097b/src/file.rs) uses a single primary language. The bundled catalog pins weights compatible with the crate.

```sh
cargo build --release --locked --features tinyasr
target/release/tdotme setup --local-model tinyasr --languages ru,en
```

Use the same feature-enabled executable to serve that profile. To return to a standard binary, run its setup with a standard model. The wizard can replace a selection from another build. [Telegram's cloud API](https://core.telegram.org/api/transcribe) has separate eligibility and quota rules. tdotme keeps its Premium check and leaves free Telegram trial quotas untouched.

### How this compares with Hex

[Hex](https://anoma.ly/hex/) supports local dictation on desktop and mobile, including Apple Speech on the Mac. Its [3.9.1 recommendation table](https://github.com/anomalyco/hex/blob/v3.9.1/src/transcription/models.rs#L239-L322) includes Parakeet Unified English for English, GigaAM v3 for Russian and Whisper Turbo for general use. Other choices there include [Parakeet TDT v3](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3) (25 languages, CC BY 4.0) and [Qwen3-ASR 0.6B](https://huggingface.co/Qwen/Qwen3-ASR-0.6B) (30 languages, Apache 2.0). Both cover Russian.

The tdotme catalog targets headless Linux and macOS with a single native runtime for standard models. GigaAM v4 covers both English and Russian. The smaller Whisper variants keep the download manageable on a CPU server.

## Installation and recovery

Setup shows download sizes, asks for confirmation interactively, and verifies the exact length and SHA-256 from the [pinned catalog](../src/models.rs). It stages each file beside its destination under `TG_DATA_DIR/models` before an atomic rename. Allow enough space for a replacement alongside any damaged file. Repeat setup after an interruption. Valid files are reused, damaged files are fetched again and incomplete data never becomes the selected model. A failed installation leaves the previous voice settings in place. Use `tdotme doctor --offline` to check the local model and FFmpeg path without connecting to Telegram. Before login, the session check will still fail. The server verifies the files again when loading the model. Inference never downloads models or switches to a cloud endpoint after an error.

## Cloud, history and automation

- **Cloud.** Choose `external`, verify the service URL and enter the key at the hidden prompt. The default endpoint is OpenAI's `/v1/audio/transcriptions` with `whisper-1`. Existing profiles with a key and no provider setting keep this behavior. An explicit `media` transcription or full inspection can upload audio and incur fees. A new endpoint needs a new key. Check any inherited environment credentials.
- **History.** `messages` returns cached text by default. On a miss, follow the server's `transcribe` hint when allowed. Passing `transcript_source` in `include` just labels a result. `TELEGRAM_TRANSCRIBE_ON_READ=true` only invokes Telegram Premium, with a five-request, five-second budget per read. It never uploads audio to the external provider.
- **Background.** Opt in separately for incoming voice and round video notes. Set `TG_MIRROR_AUTO_STT=default:123` and `TG_MIRROR_AUTO_STT_PROVIDER=local` for one chat, or use `default:123:7` for a topic. For cloud processing, use `external` for both media and background. Background jobs require sync, `media` and chat access. Only the Telegram provider supports account-wide selectors in a hand-written profile.
- **Cache.** Reuse the text across calls. A timed request may need another cloud call if the cache lacks segments. After an uncertain upload, wait for the retry guard and check the cache. Use `force` only for an intentional replacement. See the [tool contract](../SPEC.md#inspection-and-speech) and [network policy](../SECURITY.md#telegram-and-speech-providers).

## Test a build

Use a disposable setup profile with the default tools, a synthetic Ogg/Opus clip containing “доброе утро” and, for GigaAM v4, “библиотека” and “meeting”. For `base.en` use English speech containing “meeting”. The opt-in test supplies the document bytes at the Telegram transport boundary, runs transcription, then requests history and timed media again with a disconnected account. It checks that no export permission or cloud credential is needed.

```sh
target/release/tdotme setup --env-file ./fixture/.env --local-model gigaam-v4 --languages ru,en
TDOTME_TEST_PROFILE=./fixture/.env TDOTME_TEST_OGG=./fixture/voice.ogg \
  cargo test --release --locked --lib local_voice_roundtrip -- --ignored --nocapture
```
