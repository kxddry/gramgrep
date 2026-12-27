use anyhow::Result;
use grammers_client::InvocationError;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct Limited {
    pub seconds: u64,
    reason: &'static str,
}

impl std::fmt::Display for Limited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: retry in {} seconds", self.reason, self.seconds)
    }
}
impl std::error::Error for Limited {}

#[derive(Default)]
struct State {
    blocked: BTreeMap<String, Instant>,
    calls: BTreeMap<(String, String, Option<i64>), VecDeque<Instant>>,
}
#[derive(Default)]
pub struct Limits(Mutex<State>);

const MINUTE: Duration = Duration::from_secs(60);
fn capacity(category: &str) -> usize {
    match category {
        "history" => 45,
        "sync_history" => 23,
        "dialogs" => 10,
        "default" | "details" | "peer_dialogs" => 30,
        "sync_dialogs" => 24,
        "search" => 15,
        "public_search" | "sync_pins" | "resolve" => 8,
        "write" => 15,
        "sync_media" => 4,
        _ => 20,
    }
}

impl Limits {
    pub(crate) fn cooling_down(&self, label: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .blocked
            .get(label)
            .is_some_and(|deadline| *deadline > Instant::now())
    }
    pub fn charge(&self, label: &str, category: &str, peer: Option<i64>) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        let now = Instant::now();
        if let Some(deadline) = state.blocked.get(label).filter(|&&d| d > now) {
            return Err(Limited {
                seconds: (*deadline - now).as_secs() + 1,
                reason: "FLOOD_WAIT",
            }
            .into());
        }
        let mut budgets = vec![(category, None, capacity(category), MINUTE)];
        if let Some(shared) = match category {
            "sync_history" => Some("history"),
            "sync_media" => Some("media"),
            _ => None,
        } {
            budgets.push((shared, None, capacity(shared), MINUTE));
        }
        let burst = match category {
            "sync_media" => Some((2, 30)),
            "write" => Some((5, 20)),
            "history" | "details" => Some((12, 30)),
            "draft" => Some((8, 30)),
            "peer_dialogs" | "upload" | "media" => Some((10, 30)),
            _ => None,
        };
        if let (Some(peer), Some((max, seconds))) = (peer, burst) {
            budgets.push((category, Some(peer), max, Duration::from_secs(seconds)));
        }
        state.calls.retain(|_, q| {
            q.back()
                .is_some_and(|last| now.duration_since(*last) < MINUTE)
        });
        for &(name, peer, max, window) in &budgets {
            let q = state
                .calls
                .entry((label.into(), name.into(), peer))
                .or_default();
            while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
                q.pop_front();
            }
            if q.len() >= max {
                return Err(Limited {
                    seconds: (window - now.duration_since(q[0])).as_secs() + 1,
                    reason: "RATE_LIMITED",
                }
                .into());
            }
        }
        for (name, peer, _, _) in budgets {
            state
                .calls
                .entry((label.into(), name.into(), peer))
                .or_default()
                .push_back(now);
        }
        Ok(())
    }

    pub fn observe(&self, label: &str, err: &anyhow::Error) {
        if let Some(InvocationError::Rpc(rpc)) = err.downcast_ref::<InvocationError>()
            && rpc.code == 420
        {
            let until = Instant::now() + Duration::from_secs(u64::from(rpc.value.unwrap_or(60)));
            let mut state = self.0.lock().unwrap();
            let limit = state.blocked.entry(label.to_owned()).or_insert(until);
            *limit = (*limit).max(until);
        }
    }

    pub fn snapshot(&self) -> Value {
        let now = Instant::now();
        let state = self.0.lock().unwrap();
        let mut out = json!({});
        for ((label, category, peer), q) in &state.calls {
            if peer.is_some() {
                continue;
            }
            let used = q
                .iter()
                .filter(|&&t| now.saturating_duration_since(t) < MINUTE)
                .count();
            let max = capacity(category);
            out[label][category] =
                json!({"remaining":max.saturating_sub(used),"max_calls":max,"window_sec":60});
        }
        for (label, &until) in &state.blocked {
            if until > now {
                out[label]["retry_after_sec"] = json!((until - now).as_secs() + 1);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn background_leaves_room_for_interactive_requests() {
        let limits = Limits::default();
        for _ in 0..capacity("sync_history") {
            limits.charge("a", "sync_history", None).unwrap();
        }
        assert!(limits.charge("a", "sync_history", None).is_err());
        for _ in 0..capacity("history") - capacity("sync_history") {
            limits.charge("a", "history", None).unwrap();
        }
        assert!(limits.charge("a", "history", None).is_err());
        limits.charge("b", "history", None).unwrap();
    }
}
