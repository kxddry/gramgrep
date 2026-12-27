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
const FLOOD_WAIT: &str = "FLOOD_WAIT";

pub(crate) fn flood_seconds(error: &anyhow::Error) -> Option<u64> {
    match error.downcast_ref::<InvocationError>()? {
        InvocationError::Rpc(rpc) if rpc.code == 420 => {
            Some(rpc.value.map(u64::from).unwrap_or(MINUTE.as_secs()))
        }
        _ => None,
    }
}

pub(crate) fn is_flood_wait(error: &anyhow::Error) -> bool {
    flood_seconds(error).is_some()
        || error
            .downcast_ref::<Limited>()
            .is_some_and(|limit| limit.reason == FLOOD_WAIT)
}

fn retry_seconds(remaining: Duration) -> u64 {
    remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() != 0))
}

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

impl State {
    fn charge(
        &mut self,
        label: &str,
        category: &str,
        peer: Option<i64>,
        now: Instant,
    ) -> Result<()> {
        if let Some(deadline) = self.blocked.get(label).filter(|&&d| d > now) {
            return Err(Limited {
                seconds: retry_seconds(deadline.saturating_duration_since(now)),
                reason: FLOOD_WAIT,
            }
            .into());
        }
        let shared = match category {
            "sync_history" => Some("history"),
            "sync_media" => Some("media"),
            _ => None,
        };
        let burst = match category {
            "sync_media" => Some((2, 30)),
            "write" => Some((5, 20)),
            "history" | "details" => Some((12, 30)),
            "draft" => Some((8, 30)),
            "peer_dialogs" | "upload" | "media" => Some((10, 30)),
            _ => None,
        };
        let key = |name: &str, peer| (label.to_owned(), name.to_owned(), peer);
        let minute = |name| (key(name, None), capacity(name), MINUTE);
        let budgets = [
            Some(minute(category)),
            shared.map(minute),
            peer.zip(burst).map(|(id, (max, seconds))| {
                (key(category, Some(id)), max, Duration::from_secs(seconds))
            }),
        ];
        self.calls.retain(|_, q| {
            q.back()
                .is_some_and(|last| now.saturating_duration_since(*last) < MINUTE)
        });
        // Check all windows before consuming capacity in any of them.
        let mut retry = Duration::ZERO;
        for (key, max, window) in budgets.iter().flatten() {
            let Some(q) = self.calls.get_mut(key) else {
                continue;
            };
            while q
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= *window)
            {
                q.pop_front();
            }
            if q.len() >= *max {
                retry = retry.max(window.saturating_sub(now.saturating_duration_since(q[0])));
            }
        }
        if !retry.is_zero() {
            return Err(Limited {
                seconds: retry_seconds(retry),
                reason: "RATE_LIMITED",
            }
            .into());
        }
        for (key, _, _) in budgets.into_iter().flatten() {
            self.calls.entry(key).or_default().push_back(now);
        }
        Ok(())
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
        self.0
            .lock()
            .unwrap()
            .charge(label, category, peer, Instant::now())
    }

    pub fn observe(&self, label: &str, err: &anyhow::Error) {
        if let Some(seconds) = flood_seconds(err) {
            let until = Instant::now() + Duration::from_secs(seconds);
            let mut state = self.0.lock().unwrap();
            let limit = state.blocked.entry(label.to_owned()).or_insert(until);
            *limit = (*limit).max(until);
        }
    }

    pub fn snapshot(&self) -> Value {
        let state = self.0.lock().unwrap();
        let now = Instant::now();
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
            out[label][category] = json!({
                "remaining": max.saturating_sub(used),
                "max_calls": max,
                "window_sec": MINUTE.as_secs()
            });
        }
        for (label, &until) in &state.blocked {
            if until > now {
                out[label]["retry_after_sec"] =
                    json!(retry_seconds(until.saturating_duration_since(now)));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    fn rpc(error_code: i32, name: &str) -> anyhow::Error {
        InvocationError::Rpc(
            grammers_client::tl::types::RpcError {
                error_code,
                error_message: name.into(),
            }
            .into(),
        )
        .into()
    }

    #[test]
    fn flood_wait_matches_the_reported_delay_with_or_without_context() {
        for (name, seconds) in [("FLOOD_WAIT", 60), ("SLOWMODE_WAIT_31", 31)] {
            let limits = Limits::default();
            let err = rpc(420, name);
            assert_eq!(crate::failure(&err)["error"]["retry_after_sec"], seconds);
            let err = err.context("fetching messages");
            assert!(is_flood_wait(&err));
            assert_eq!(crate::failure(&err)["error"]["retry_after_sec"], seconds);

            let start = Instant::now();
            limits.observe("a", &err);
            let deadline = limits.0.lock().unwrap().blocked["a"];
            let wait = Duration::from_secs(seconds);
            assert!((start + wait..=Instant::now() + wait).contains(&deadline));
            assert!(limits.cooling_down("a"));
            assert!(!limits.cooling_down("b"));
            assert!(
                (1..=seconds)
                    .contains(&limits.snapshot()["a"]["retry_after_sec"].as_u64().unwrap())
            );
            let local = limits
                .charge("a", "write", None)
                .unwrap_err()
                .context("sending");
            assert!(is_flood_wait(&local));
            assert_eq!(flood_seconds(&local), None);
            limits.charge("b", "write", None).unwrap();

            limits.observe("a", &rpc(420, "FLOOD_WAIT_1"));
            let mut state = limits.0.lock().unwrap();
            assert_eq!(state.blocked["a"], deadline);
            let last = state
                .charge("a", "write", None, deadline - Duration::from_millis(500))
                .unwrap_err();
            assert_eq!(last.downcast_ref::<Limited>().unwrap().seconds, 1);
            state.charge("a", "write", None, deadline).unwrap();
        }
    }

    #[test]
    fn other_errors_do_not_start_a_flood_wait() {
        let limits = Limits::default();
        for err in [
            rpc(401, "SESSION_REVOKED"),
            rpc(400, "FILE_PART_5_MISSING"),
            anyhow::anyhow!("FLOOD_WAIT: unrelated text"),
        ] {
            let err = err.context("FLOOD_WAIT");
            assert!(!is_flood_wait(&err));
            assert!(
                crate::failure(&err)["error"]
                    .get("retry_after_sec")
                    .is_none()
            );
            limits.observe("a", &err);
            assert!(!limits.cooling_down("a"));
        }
        assert_eq!(limits.snapshot(), json!({}));
    }

    #[test]
    fn peer_rejections_preserve_capacity_and_retry_covers_both_windows() {
        let mut state = State::default();
        let start = Instant::now();
        for peer in [1, 2] {
            for _ in 0..5 {
                state.charge("a", "write", Some(peer), start).unwrap();
            }
            let err = state.charge("a", "write", Some(peer), start).unwrap_err();
            assert!(!is_flood_wait(&err));
            assert_eq!(crate::failure(&err)["error"]["code"], "RATE_LIMITED");
            assert_eq!(err.downcast_ref::<Limited>().unwrap().seconds, 20);
        }
        let later = start + Duration::from_secs(55);
        for _ in 0..5 {
            state.charge("a", "write", Some(3), later).unwrap();
        }
        for (peer, seconds) in [(3, 20), (4, 5)] {
            let err = state.charge("a", "write", Some(peer), later).unwrap_err();
            assert_eq!(err.downcast_ref::<Limited>().unwrap().seconds, seconds);
        }
        state.charge("a", "write", Some(4), start + MINUTE).unwrap();
        state
            .charge("a", "write", Some(3), later + Duration::from_secs(20))
            .unwrap();
    }

    #[test]
    fn concurrent_charges_consume_shared_and_peer_capacity_atomically() {
        let limits = Limits::default();
        let workers = 2 * capacity("sync_media");
        let barrier = Barrier::new(workers);
        let mut accepted = [0; 2];
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|i| {
                    let peer = i % accepted.len();
                    let (limits, barrier) = (&limits, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        (peer, limits.charge("a", "sync_media", Some(peer as i64)))
                    })
                })
                .collect();
            for handle in handles {
                let (peer, result) = handle.join().unwrap();
                match result {
                    Ok(()) => accepted[peer] += 1,
                    Err(err) => assert_eq!(
                        err.downcast_ref::<Limited>().unwrap().reason,
                        "RATE_LIMITED"
                    ),
                }
            }
        });
        assert_eq!(accepted, [2, 2]);
        let snapshot = limits.snapshot();
        assert_eq!(snapshot["a"]["sync_media"]["remaining"], 0);
        assert_eq!(
            snapshot["a"]["media"]["remaining"],
            capacity("media") - capacity("sync_media")
        );
    }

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
