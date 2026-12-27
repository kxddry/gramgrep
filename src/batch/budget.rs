use super::projection::primary;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::io::{self, Write};

// Count compact JSON bytes, stopping before a large intermediate result is
// copied into a reference or serialized into a second, unbounded buffer.
pub(super) struct Budget(pub(super) usize);

impl Write for Budget {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buf.len())
            .ok_or(io::ErrorKind::WriteZero)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Budget {
    pub(super) fn fits(&mut self, value: &Value) -> bool {
        value.as_str().is_none_or(|s| s.len() <= self.0)
            && serde_json::to_writer(self, value).is_ok()
    }
}

// Space for the enclosing response and timing metadata added by App::call.
const RESERVE: usize = 256;

fn fits(data: &Value, meta: &Value, max: usize) -> bool {
    let mut budget = Budget(max.saturating_sub(RESERVE));
    budget.fits(meta) && budget.fits(data)
}

fn shorten(v: &mut Value, limit: usize) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|v| shorten(v, limit)),
        Value::Object(o) => o.values_mut().for_each(|v| shorten(v, limit)),
        Value::String(s) if s.len() > limit => {
            s.truncate(s.floor_char_boundary(limit));
            s.push_str("…[truncated]");
        }
        _ => (),
    }
}
pub(super) fn trim(data: &mut Value, order: &[&str], meta: &mut Value, max: usize) -> Result<()> {
    let mut limits = [512, 160, 48].into_iter();
    while !fits(data, meta, max) {
        meta["truncated"] = json!(true);
        meta["trimmed_for_max_bytes"] = json!(true);
        let mut changed = false;
        for id in order.iter().rev() {
            let Some(v) = data["results"].get_mut(*id) else {
                continue;
            };
            let rows = if let Some(k) = primary(v) {
                v[k].as_array_mut()
            } else {
                v.as_array_mut()
            };
            if let Some(a) = rows.filter(|a| !a.is_empty()) {
                let nested = a
                    .last_mut()
                    .and_then(|v| v.get_mut(primary(v)?))
                    .and_then(Value::as_array_mut);
                let list = if let Some(inner) = nested.filter(|v| v.len() > 1) {
                    inner
                } else {
                    a
                };
                list.truncate(list.len() - 1.max(list.len() / 4));
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }
        if let Some(limit) = limits.next() {
            shorten(&mut data["results"], limit);
            for error in data["errors"].as_array_mut().unwrap() {
                if let Some(message) = error.get_mut("message") {
                    shorten(message, limit);
                }
            }
            continue;
        }
        if let Some(id) = order
            .iter()
            .rev()
            .find(|id| data["results"].get(**id).is_some())
        {
            data["results"].as_object_mut().unwrap().remove(*id);
        } else if data["errors"].as_array_mut().unwrap().pop().is_none() {
            bail!("BATCH_LIMIT: response too large")
        }
    }
    Ok(())
}
