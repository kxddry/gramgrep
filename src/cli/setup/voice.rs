use anyhow::{Result, bail, ensure};
use tdotme::Config;
#[cfg(feature = "local-asr")]
use tdotme::models;

use super::{Edit, Questions, SYNC};

const PROVIDER: &str = "TELEGRAM_TRANSCRIBE_PROVIDER";
#[cfg(feature = "local-asr")]
const MODEL: &str = "TELEGRAM_TRANSCRIBE_LOCAL_MODEL";
#[cfg(feature = "local-asr")]
const LANGUAGES: &str = "TELEGRAM_TRANSCRIBE_LANGUAGES";
const ON_READ: &str = "TELEGRAM_TRANSCRIBE_ON_READ";
const API_KEY: &str = "TELEGRAM_TRANSCRIBE_OPENAI_API_KEY";
const URL: &str = "TELEGRAM_TRANSCRIBE_OPENAI_URL";
const DEFAULT_URL: &str = "https://api.openai.com/v1";
const RULES: &str = "TG_MIRROR_AUTO_STT";
const BACKGROUND: &str = "TG_MIRROR_AUTO_STT_PROVIDER";

pub(super) fn disable_background(edit: &mut Edit<'_>) -> Result<()> {
    if edit.config()?.get(RULES).is_some() {
        edit.set(RULES, "")?;
        edit.set(BACKGROUND, "")?;
        eprintln!("Saving will remove the previous background transcription rules.");
    }
    Ok(())
}

fn select(edit: &mut Edit<'_>, cfg: &Config, provider: &str) -> Result<()> {
    // Older profiles with selectors and no provider send to the external service.
    // Consent never follows a switch to another provider.
    if cfg.get(BACKGROUND).unwrap_or("external") != provider {
        disable_background(edit)?;
    }
    let premium = provider == "telegram";
    edit.set(PROVIDER, if premium { "off" } else { provider })?;
    if premium != cfg.flag(ON_READ, false) {
        edit.set(ON_READ, if premium { "true" } else { "false" })?;
    }
    Ok(())
}

#[cfg(feature = "local-asr")]
pub(super) fn local(
    edit: &mut Edit<'_>,
    cfg: &Config,
    id: &str,
    languages: Option<&str>,
) -> Result<()> {
    let languages = languages.or_else(|| cfg.get(LANGUAGES)).unwrap_or("auto");
    models::resolve(id, languages)?;
    select(edit, cfg, "local")?;
    edit.set(LANGUAGES, languages)?;
    edit.set(MODEL, id)?;
    Ok(())
}

#[cfg(feature = "local-asr")]
fn choose_model(edit: &mut Edit<'_>, cfg: &Config, q: &mut impl Questions) -> Result<bool> {
    let current = cfg
        .get(LANGUAGES)
        .filter(|s| !s.chars().any(char::is_control) && models::choices(s).is_ok())
        .unwrap_or("auto");
    let reply = q.ask(&format!(
        "Languages (auto or codes such as ru,en) [{current}]: "
    ))?;
    let languages = if reply.is_empty() { current } else { &reply };
    let choices = models::choices(languages)?;
    let recommended = choices[0];
    for model in &choices {
        let label = if model.id == recommended.id {
            " (recommended)"
        } else {
            ""
        };
        eprintln!(
            "  {}{}  {:.1} MiB  {}",
            model.id,
            label,
            model.bytes() as f64 / (1 << 20) as f64,
            model.description
        );
    }
    let default = cfg
        .get(MODEL)
        .filter(|id| choices.iter().any(|m| m.id == *id))
        .unwrap_or(recommended.id);
    let answer = q.ask(&format!("Local model ID [{default}]: "))?;
    let id = if answer.is_empty() { default } else { &answer };
    ensure!(
        choices.iter().any(|m| m.id == id),
        "choose a listed model ID"
    );
    if !q.confirm(&format!("Download if needed and verify '{id}' now?"), false)? {
        eprintln!("Keeping the previous voice settings and any background rules.");
        return Ok(false);
    }
    local(edit, cfg, id, Some(languages))?;
    Ok(true)
}

fn external(edit: &mut Edit<'_>, cfg: &Config, q: &mut impl Questions) -> Result<()> {
    eprintln!("Only use a trusted endpoint. Transcription sends audio and the API key there.");
    let current = cfg.get(URL).unwrap_or(DEFAULT_URL);
    let destination = if current == DEFAULT_URL {
        DEFAULT_URL.to_owned()
    } else {
        format!(
            "custom URL at {}",
            url::Url::parse(current)?.origin().ascii_serialization()
        )
    };
    let url = q.ask(&format!(
        "OpenAI-compatible base URL [keep {destination}]: "
    ))?;
    let changed = !url.is_empty() && url != current;
    if changed {
        edit.set(URL, &url)?;
        edit.config()?;
    }
    let model = q.ask("Speech model [keep or whisper-1]: ")?;
    if !model.is_empty() {
        edit.set("TELEGRAM_TRANSCRIBE_OPENAI_MODEL", &model)?;
    }
    let previous = cfg.get(API_KEY);
    let reuse = !changed && previous.is_some();
    let key = q.secret(if reuse {
        "API key (hidden, Enter keeps the current key): "
    } else {
        "API key for this endpoint (hidden): "
    })?;
    ensure!(reuse || !key.is_empty(), "enter a key for this endpoint");
    ensure!(
        !changed || previous != Some(key.as_str()),
        "use a new key when changing endpoints"
    );
    if !key.is_empty() {
        ensure!(key.bytes().all(|c| c.is_ascii_graphic()), "invalid API key");
        edit.set(API_KEY, &key)?;
    }
    if changed || (!key.is_empty() && previous != Some(key.as_str())) {
        disable_background(edit)?;
    }
    select(edit, cfg, "external")
}

fn background(edit: &mut Edit<'_>, provider: &str, q: &mut impl Questions) -> Result<()> {
    let cfg = edit.config()?;
    if !cfg.tools.contains("media") {
        eprintln!("The media tool is disabled. Your tool permissions are unchanged.");
        return Ok(());
    }
    if !cfg.flag(SYNC, true) || !q.configure("background transcription", false)? {
        return Ok(());
    }
    eprintln!(
        "New incoming voice and video notes in the selected chats will use {provider} automatically."
    );
    eprintln!(
        "Accounts: {}. Enter exact selectors, e.g. {}:123 or {}:-1001234567890:42.",
        cfg.labels.join(", "),
        cfg.default_account,
        cfg.default_account
    );
    let rules = q.ask("Comma-separated account:chat[:topic] selectors or off [keep]: ")?;
    match rules.as_str() {
        "" => Ok(()),
        "off" => disable_background(edit),
        _ => {
            ensure!(
                !rules.contains('*'),
                "enter explicit chat IDs for background transcription"
            );
            edit.set(BACKGROUND, provider)?;
            edit.set(RULES, &rules)?;
            edit.config()?;
            Ok(())
        }
    }
}

pub(super) fn configure(edit: &mut Edit<'_>, q: &mut impl Questions) -> Result<bool> {
    if !q.configure("Voice transcription", false)? {
        return Ok(false);
    }
    let cfg = edit.config()?;
    let auto = if cfg.get(RULES).is_some() {
        cfg.get(BACKGROUND).unwrap_or("external")
    } else {
        "off"
    };
    eprintln!(
        "Current media provider: {}. Telegram on read: {}. Background: {auto}.",
        cfg.speech_provider(),
        cfg.flag(ON_READ, false)
    );
    eprintln!("  external  OpenAI API or a compatible service. Transcription and full inspection may upload audio and incur fees.
  telegram  Request Telegram Premium recognition on read.
  off       Stop new transcription and remove background rules.");
    #[cfg(feature = "local-asr")]
    eprintln!("  local     Choose and download a model for this machine. Requires ffmpeg.");
    eprintln!(
        "History reads never upload audio to an external provider. Background recognition is a separate choice."
    );
    let choice = q
        .ask("Voice transcription mode [keep]: ")?
        .to_ascii_lowercase();
    match choice.as_str() {
        "" | "keep" => return Ok(false),
        #[cfg(not(feature = "local-asr"))]
        "local" => bail!(tdotme::LOCAL_ASR_UNAVAILABLE),
        #[cfg(feature = "local-asr")]
        "local" => {
            if !choose_model(edit, &cfg, q)? {
                return Ok(false);
            }
        }
        "external" => external(edit, &cfg, q)?,
        "telegram" => {
            select(edit, &cfg, "telegram")?;
            if !cfg.flag("TELEGRAM_INCLUDE_TRANSCRIPTS", true) {
                edit.set("TELEGRAM_INCLUDE_TRANSCRIPTS", "true")?;
            }
        }
        "off" => {
            select(edit, &cfg, "off")?;
            return Ok(false);
        }
        _ => bail!("choose a listed voice transcription mode"),
    }
    background(edit, &choice, q)?;
    Ok(choice == "local")
}
