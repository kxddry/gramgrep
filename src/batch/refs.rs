use super::budget::Budget;
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const PATH: &str = r"[A-Za-z0-9_]{1,64}(?:\.[A-Za-z0-9_-]+|\[-?[0-9]+\])*";
pub(super) static EXACT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^\$({PATH})$")).unwrap());
static INLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\{{\$({PATH})\}}|\$\{{({PATH})\}}")).unwrap());
static PRICE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\$[0-9]+(?:\.[0-9]+)?$").unwrap());

pub(super) fn is_template(text: &str) -> bool {
    EXACT.is_match(text) || INLINE.is_match(text)
}

// Keep loop variables separate from the step outputs. A fan-out item can be
// much larger than the part of it used by the next request.
pub(super) struct Scope<'a> {
    pub results: &'a Value,
    pub item: Option<&'a Value>,
    pub index: Value,
}

impl Scope<'_> {
    pub(super) fn lookup(&self, path: &str) -> Result<Option<&Value>> {
        let (root, path) = path.split_at(path.find(['.', '[']).unwrap_or(path.len()));
        let mut v = match root {
            "item" => self.item,
            "index" => self.item.map(|_| &self.index),
            step => self.results.get(step),
        }
        .context("BATCH_REF_ERROR: unknown reference")?;
        for segment in path.split(['[', ']']) {
            let mut keys = segment.trim_start_matches('.');
            while !keys.is_empty() {
                // select stores a dotted field under its literal name.
                if let Some(value) = v.get(keys) {
                    v = value;
                    break;
                }
                let (part, rest) = keys.split_once('.').unwrap_or((keys, ""));
                let next = if let Some(a) = v.as_array() {
                    part.parse::<isize>().ok().and_then(|i| {
                        let start = if i < 0 { a.len() } else { 0 };
                        a.get(start.checked_add_signed(i)?)
                    })
                } else {
                    v.get(part)
                };
                let Some(value) = next else { return Ok(None) };
                v = value;
                keys = rest;
            }
        }
        Ok(Some(v))
    }
    pub(super) fn resolve(&self, v: &mut Value, budget: &mut Budget) -> Result<()> {
        match v {
            Value::Array(a) => {
                for x in a {
                    self.resolve(x, budget)?
                }
            }
            Value::Object(o) => {
                for x in o.values_mut() {
                    self.resolve(x, budget)?
                }
            }
            Value::String(s) => {
                if EXACT.is_match(s) {
                    if PRICE.is_match(s)
                        && self
                            .results
                            .get(s[1..].split('.').next().unwrap())
                            .is_none()
                    {
                        return Ok(());
                    }
                    let x = self.lookup(&s[1..])?.unwrap_or(&Value::Null);
                    if !budget.fits(x) {
                        bail!("INVALID_ARGUMENT: oversized reference")
                    }
                    *v = x.clone();
                } else {
                    let mut out = String::new();
                    let mut append = |text: &str| -> Result<()> {
                        budget.0 = budget
                            .0
                            .checked_sub(text.len())
                            .context("INVALID_ARGUMENT: oversized template")?;
                        out.push_str(text);
                        Ok(())
                    };
                    let mut pos = 0;
                    for cap in INLINE.captures_iter(s) {
                        let m = cap.get(0).unwrap();
                        append(&s[pos..m.start()])?;
                        let x = self
                            .lookup(cap.get(1).or(cap.get(2)).unwrap().as_str())?
                            .unwrap_or(&Value::Null);
                        match x {
                            Value::Null => (),
                            Value::String(t) => append(t)?,
                            Value::Number(_) | Value::Bool(_) => append(&x.to_string())?,
                            _ => bail!("BATCH_REF_ERROR: expected scalar"),
                        }
                        pos = m.end();
                    }
                    if pos > 0 {
                        append(&s[pos..])?;
                        *s = out
                    }
                }
            }
            _ => (),
        }
        Ok(())
    }
}
