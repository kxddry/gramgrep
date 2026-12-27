//! Local previews of untrusted attachments. The caller owns the decoder permit.

mod archive;
mod grid;
mod motion;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
pub use motion::video;
use regex::Regex;
use scraper::{ElementRef, Html};
use serde_json::{Value, json};
use std::sync::LazyLock;

const INPUT_LIMIT: usize = 25 * 1024 * 1024;
const TEXT_LIMIT: usize = 24 * 1024;
const MAX_HTML_TAGS: usize = 32_768;
const MAX_HTML_DEPTH: usize = 128;
const MAX_PDF_PAGES: u32 = 512;
const MAX_PDF_STREAMS: usize = 4096;
const MAX_PDF_DEPTH: usize = 96;
const INVALID: &str = "INVALID_DOCUMENT: Invalid or unsafe document.";

fn check_size(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() <= INPUT_LIMIT,
        "MEDIA_TOO_LARGE: Preview input exceeds 25 MiB."
    );
    Ok(())
}

#[derive(Default)]
struct Excerpt {
    text: String,
    truncated: bool,
}

fn visible(c: char) -> bool {
    !matches!(c, '\0'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

impl Excerpt {
    fn push(&mut self, s: &str) {
        if self.truncated {
            return;
        }
        for ch in s.chars().filter(|&c| visible(c)) {
            if self.text.len() + ch.len_utf8() > TEXT_LIMIT {
                self.truncated = true;
                break;
            }
            self.text.push(ch);
        }
    }

    fn result(self, kind: &str) -> Value {
        json!({"kind": kind, "text": self.text, "truncated": self.truncated})
    }
}

fn is_text(ext: &str, mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/x-sh"
                | "application/sql"
        )
        || matches!(
            ext,
            "txt"
                | "md"
                | "markdown"
                | "mdx"
                | "rst"
                | "jsonl"
                | "json"
                | "csv"
                | "tsv"
                | "py"
                | "js"
                | "ts"
                | "tsx"
                | "jsx"
                | "yaml"
                | "yml"
                | "toml"
                | "xml"
                | "css"
                | "sql"
                | "sh"
                | "log"
                | "ini"
                | "cfg"
                | "env"
                | "rs"
                | "go"
                | "java"
                | "c"
                | "cpp"
                | "h"
        )
        || (ext.is_empty() && matches!(mime, "" | "application/octet-stream"))
}

/// Returns preview fields, including `truncated` for the caller's response metadata.
pub fn document(bytes: &[u8], name: &str, mime: &str) -> Result<Value> {
    check_size(bytes)?;
    let ext = name
        .rsplit_once('.')
        .map_or("", |(_, e)| e)
        .to_ascii_lowercase();
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let kind = match (ext.as_str(), mime.as_str()) {
        ("pdf", _) | (_, "application/pdf") => {
            return std::panic::catch_unwind(|| pdf(bytes))
                .unwrap_or_else(|_| Err(anyhow::anyhow!(INVALID)));
        }
        ("docx", _)
        | (_, "application/vnd.openxmlformats-officedocument.wordprocessingml.document") => "docx",
        ("xlsx", _) | (_, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet") => {
            "xlsx"
        }
        ("zip", _) | (_, "application/zip" | "application/x-zip-compressed") => "zip",
        ("html" | "htm" | "xhtml", _) | (_, "text/html" | "application/xhtml+xml") => "html",
        (ext, mime) if is_text(ext, mime) => "text",
        _ => return Ok(json!({"kind": "binary"})),
    };
    if matches!(kind, "docx" | "xlsx" | "zip") {
        return archive::inspect(bytes, kind);
    }
    let limit = if kind == "html" {
        2 * 1024 * 1024
    } else {
        64 * 1024
    };
    let raw = &bytes[..bytes.len().min(limit)];
    let text = if raw.starts_with(b"\xff\xfe") || raw.starts_with(b"\xfe\xff") {
        let read = if raw[0] == 0xff {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        let units = raw[2..].as_chunks::<2>().0.iter().copied().map(read);
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    } else {
        String::from_utf8_lossy(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)).into_owned()
    };
    let invalid = text
        .chars()
        .filter(|c| matches!(c, '\0'..='\x08' | '\x0e'..='\x1f' | '\u{fffd}'))
        .count();
    ensure!(
        !text.contains('\0') && invalid <= 2.max(text.chars().count() / 100),
        "NOT_TEXT: Binary content or unsupported text encoding."
    );
    let mut out = Excerpt::default();
    if kind == "html" {
        // Bound tree construction as well as the size of the source string.
        let cut = text.match_indices('<').nth(MAX_HTML_TAGS).map(|(i, _)| i);
        let doc = Html::parse_document(&text[..cut.unwrap_or(text.len())]);
        html(doc.root_element(), 0, &mut out)?;
        out.truncated |= cut.is_some();
        out.text = out
            .text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    } else {
        out.push(&text);
    }
    out.truncated |= raw.len() < bytes.len();
    Ok(out.result(kind))
}

static DATA_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)data:image(?:/[^\s,;<>]+)?(?:;[^\s,;<>]+)*;base64,[a-z0-9+/]+(?:\r?\n[a-z0-9+/]+)*={0,2}").unwrap()
});

fn html(element: ElementRef<'_>, depth: usize, out: &mut Excerpt) -> Result<()> {
    ensure!(depth <= MAX_HTML_DEPTH, INVALID);
    let tag = element.value().name();
    if matches!(
        tag,
        "head"
            | "style"
            | "script"
            | "template"
            | "noscript"
            | "svg"
            | "canvas"
            | "iframe"
            | "object"
    ) || element.attr("hidden").is_some()
        || element
            .attr("aria-hidden")
            .is_some_and(|s| s.eq_ignore_ascii_case("true"))
        || element.attr("style").is_some_and(|s| {
            let style = s
                .split_whitespace()
                .collect::<String>()
                .to_ascii_lowercase();
            style.contains("display:none") || style.contains("visibility:hidden")
        })
    {
        return Ok(());
    }
    let block = matches!(
        tag,
        "p" | "div"
            | "article"
            | "section"
            | "blockquote"
            | "br"
            | "li"
            | "tr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "pre"
            | "hr"
    );
    if block {
        out.push("\n");
    } else if matches!(tag, "td" | "th") {
        out.push("\t");
    } else if tag == "img"
        && let Some(alt) = element.attr("alt")
    {
        out.push(&DATA_IMAGE.replace_all(alt, ""));
    }
    for child in element.children() {
        if out.truncated {
            break;
        }
        if let Some(text) = child.value().as_text() {
            out.push(&DATA_IMAGE.replace_all(text, ""));
        } else if let Some(el) = ElementRef::wrap(child) {
            html(el, depth + 1, out)?;
        }
    }
    if block {
        out.push("\n");
    }
    Ok(())
}

fn pdf(bytes: &[u8]) -> Result<Value> {
    // Use the page reader directly, avoiding recursive form rendering and
    // extraction of every page into one unbounded string.
    let doc = pdf_extract::Document::load_mem(bytes).context(INVALID)?;
    ensure!(!doc.is_encrypted(), INVALID);
    let pages = doc.get_pages();
    ensure!(!pages.is_empty(), INVALID);
    let mut out = Excerpt::default();
    for (&number, &id) in &pages {
        if out.truncated || number > MAX_PDF_PAGES {
            out.truncated = true;
            break;
        }
        // The font reader recursively follows Parent links, which need not
        // agree with the downward page tree in a malformed document.
        let mut node = doc.get_dictionary(id).context(INVALID)?;
        let mut depth = 0;
        while let Ok(parent) = node.get(b"Parent") {
            depth += 1;
            ensure!(depth <= MAX_PDF_DEPTH, INVALID);
            node = doc
                .get_dictionary(parent.as_reference().context(INVALID)?)
                .context(INVALID)?;
        }
        let streams = doc.get_page_contents(id);
        ensure!(streams.len() <= MAX_PDF_STREAMS, INVALID);
        let mut size = 0;
        for stream in streams {
            let stream = doc
                .get_object(stream)
                .and_then(|o| o.as_stream())
                .context(INVALID)?;
            if let Ok(filters) = stream.filters() {
                ensure!(
                    filters
                        .iter()
                        .filter(|&&name| matches!(name, b"FlateDecode" | b"LZWDecode"))
                        .count()
                        <= 1,
                    INVALID
                );
            }
            size += stream.content.len();
            ensure!(size <= INPUT_LIMIT, INVALID);
        }
        let text = doc.extract_text(&[number]).context(INVALID)?;
        let text = text.trim();
        if !text.is_empty() {
            out.push(&format!("--- Page {number} ---\n"));
            out.push(text);
            out.push("\n");
        }
    }
    Ok(
        json!({"kind":"pdf", "pages":pages.len(), "text":out.text.trim(), "truncated":out.truncated}),
    )
}
