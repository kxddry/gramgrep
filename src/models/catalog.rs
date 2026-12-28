//! Adapted from anomalyco/hex v3.9.1, src/transcription/{artifacts,definitions,models}.rs.
//! See HEX-LICENSE. IDs, GGUF revisions, byte counts and hashes match Hex.
use super::{Asset, Model};

const PARAKEET_V3_LANGUAGES: &[&str] = &[
    "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt",
    "pl", "pt", "ro", "ru", "sk", "sl", "es", "sv", "uk",
];
const QWEN_LANGUAGES: &[&str] = &[
    "zh", "en", "yue", "ar", "de", "fr", "es", "pt", "id", "it", "ko", "ru", "th", "vi", "ja",
    "tr", "hi", "ms", "nl", "sv", "da", "fi", "pl", "cs", "fil", "fa", "el", "ro", "hu", "mk",
];
const COHERE_LANGUAGES: &[&str] = &[
    "en", "fr", "de", "es", "it", "pt", "nl", "pl", "el", "ar", "ja", "zh", "vi", "ko",
];

pub(super) const MODELS: &[Model] = &[
    Model {
        id: "parakeet_ultra",
        description: "Parakeet Ultra, 25 European languages, automatic with pause detection",
        languages: PARAKEET_V3_LANGUAGES,
        accepts_hint: false,
        base: "https://huggingface.co/handy-computer/parakeet-ultra-gguf/resolve/a1539be1b849ea7463b88343e5277b373d0c4ea9",
        files: &[Asset {
            name: "parakeet-ultra-Q8_0.gguf",
            bytes: 740_363_168,
            sha256: "007a59761e9258779f189df396b50d12b83bb5b79e66df4b955c230d2f2a0a59",
        }],
    },
    Model {
        id: "parakeet_v3",
        description: "NVIDIA Parakeet TDT v3, 25 European languages, automatic",
        languages: PARAKEET_V3_LANGUAGES,
        accepts_hint: false,
        base: "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf/resolve/85ac09ea12fc4b1112fa76810059364bc6adc9de",
        files: &[Asset {
            name: "parakeet-tdt-0.6b-v3-Q8_0.gguf",
            bytes: 739_508_576,
            sha256: "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7",
        }],
    },
    Model {
        id: "parakeet_unified_en",
        description: "NVIDIA Parakeet Unified English",
        languages: &["en"],
        accepts_hint: true,
        base: "https://huggingface.co/handy-computer/parakeet-unified-en-0.6b-gguf/resolve/7e948f21b7bdbac698d3318db9d350f1096f3b6c",
        files: &[Asset {
            name: "parakeet-unified-en-0.6b-Q8_0.gguf",
            bytes: 731_357_568,
            sha256: "4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795",
        }],
    },
    Model {
        id: "gigaam_v3",
        description: "GigaAM v3, Russian only",
        languages: &["ru"],
        accepts_hint: false,
        base: "https://huggingface.co/handy-computer/gigaam-v3-e2e-rnnt-gguf/resolve/3efd5b39882ceadca5570a8fb9fa1a2c801d6d6d",
        files: &[Asset {
            name: "gigaam-v3-e2e-rnnt-Q8_0.gguf",
            bytes: 273_724_832,
            sha256: "78d63b47723b7f8d78c6113a6ef983b5a86e2a86f6c273e1f5cb6967b1c4467a",
        }],
    },
    Model {
        id: "cohere_transcribe_2_nano",
        description: "Cohere Transcribe 2 Nano, 14 languages, smaller download",
        languages: COHERE_LANGUAGES,
        accepts_hint: true,
        base: "https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/resolve/e964315c3683c5c767418452ccce0819f455ac11",
        files: &[Asset {
            name: "cohere-transcribe-2.0-nano-Q8_0.gguf",
            bytes: 527_797_280,
            sha256: "2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89",
        }],
    },
    Model {
        id: "cohere_transcribe_2",
        description: "Cohere Transcribe 2, 14 languages, larger model",
        languages: COHERE_LANGUAGES,
        accepts_hint: true,
        base: "https://huggingface.co/handy-computer/cohere-transcribe-2.0-gguf/resolve/c5ee570b152bafdede71a08da15a10526d889209",
        files: &[Asset {
            name: "cohere-transcribe-2.0-Q8_0.gguf",
            bytes: 2_352_361_856,
            sha256: "5541edf296d1c2eac72aa299d653ad750dc1161c8986e1a3df560c3f1507d9ca",
        }],
    },
    Model {
        id: "qwen3_asr_06_b",
        description: "Qwen3-ASR 0.6B, 30 languages, text only",
        languages: QWEN_LANGUAGES,
        accepts_hint: true,
        base: "https://huggingface.co/handy-computer/Qwen3-ASR-0.6B-gguf/resolve/e4e16599b900eb0cb36e524514756bb92eb092b7",
        files: &[Asset {
            name: "Qwen3-ASR-0.6B-Q8_0.gguf",
            bytes: 850_423_456,
            sha256: "f081b2d5e23bd669d92cc331d722a8a0681943b8e6f34b48996fd5c319b5acd8",
        }],
    },
    #[cfg(feature = "tinyasr")]
    Model {
        id: "tinyasr",
        description: "TinyASR + Silero VAD (GPL), English, Russian and Ukrainian",
        languages: &["en", "ru", "uk"],
        accepts_hint: false,
        base: "https://raw.githubusercontent.com/dkaraush/tinyasr/fd0f28d69037f8910ae432377334c790bdc21016/models",
        files: &[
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
    },
];

// Keep already configured v4 profiles working without offering v4 to new users.
pub(super) const LEGACY_GIGAAM: Model = Model {
    id: "gigaam-v4",
    description: "GigaAM v4",
    languages: &["ru", "en"],
    accepts_hint: true,
    base: "https://huggingface.co/handy-computer/gigaam-v4-e2e-rnnt-gguf/resolve/442d9ac7b0e71f6db48ad8021600a51bf48509c8",
    files: &[Asset {
        name: "gigaam-v4-e2e-rnnt-Q8_0.gguf",
        bytes: 255_076_352,
        sha256: "debd6179b9948beba5c60c0944285e577f732610dd50dee1233884e4b46e3e29",
    }],
};
