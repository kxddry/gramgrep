//! Cache derived frames only. Access is checked before constructing the key.
use super::*;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
const CAP: usize = 8 * MIB;
const MIN: usize = 128 * 1024;
const TTL: Duration = Duration::from_secs(300);
struct Entry {
    key: Value,
    created: Instant,
    cost: usize,
    data: Value,
    meta: Value,
    images: Vec<Vec<u8>>,
}
#[derive(Default)]
struct Cache(VecDeque<Entry>);
impl Cache {
    fn get(&mut self, key: &Value) -> Option<Output> {
        self.0.retain(|e| e.created.elapsed() < TTL);
        self.0.iter().find(|e| &e.key == key).map(|e| Output {
            data: e.data.clone(),
            meta: e.meta.clone(),
            images: e.images.clone(),
        })
    }
    fn put(&mut self, key: Value, p: &Output) {
        let cost = p.images.iter().map(Vec::len).sum::<usize>().max(MIN);
        if cost > CAP || p.images.is_empty() {
            return;
        }
        self.0.retain(|e| e.key != key && e.created.elapsed() < TTL);
        let mut used = self.0.iter().map(|e| e.cost).sum::<usize>();
        while used + cost > CAP {
            if let Some(old) = self.0.pop_front() {
                used -= old.cost;
            }
        }
        self.0.push_back(Entry {
            key,
            created: Instant::now(),
            cost,
            data: p.data.clone(),
            meta: p.meta.clone(),
            images: p.images.clone(),
        });
    }
}
pub(crate) struct VideoCache {
    cache: Mutex<Cache>,
    // Bound the number of simultaneous downloads and coalesce identical requests.
    locks: [tokio::sync::Mutex<()>; CAP / MIN],
}
impl Default for VideoCache {
    fn default() -> Self {
        Self {
            cache: Mutex::default(),
            locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
        }
    }
}
impl VideoCache {
    pub(crate) fn stats(&self) -> Value {
        let mut cache = self.cache.lock().unwrap();
        cache.0.retain(|e| e.created.elapsed() < TTL);
        json!({"entries":cache.0.len(),"bytes":cache.0.iter().map(|e|e.cost).sum::<usize>(),"max_bytes":CAP,"max_entries":CAP/MIN,"ttl_sec":TTL.as_secs()})
    }
}
pub(super) async fn video(
    app: &App,
    account: &Account,
    s: &Source,
    a: &Value,
    source: i64,
    need_audio: bool,
) -> Result<(Output, Vec<u8>, bool)> {
    let key = json!([
        account.label,
        account.user_id,
        s.chat,
        s.id,
        source,
        a["frames"],
        a["at_sec"],
        a["start_sec"],
        a["end_sec"]
    ]);
    let locks = &app.video.locks;
    let _guard = locks[source as usize % locks.len()].lock().await;
    let hit = if s.temporary() || a["force"] == true {
        None
    } else {
        app.video.cache.lock().unwrap().get(&key)
    };
    if let Some(preview) = hit {
        let buf = if need_audio && preview.data["has_audio"] == true {
            bytes(account, &s.media, 25 * MIB).await?
        } else {
            vec![]
        };
        return Ok((preview, buf, true));
    }
    let buf = bytes(account, &s.media, 25 * MIB).await?;
    let _permit = app.decoder.acquire().await?;
    let preview = crate::preview::video(&buf, a).await?;
    if !s.temporary() {
        app.video.cache.lock().unwrap().put(key, &preview);
    }
    Ok((preview, buf, false))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiles_do_not_share_frames_or_activity() {
        let first = VideoCache::default();
        let second = VideoCache::default();
        let mut output = Output::new(json!({}));
        output.images.push(vec![1]);
        let key = json!(["a", 7, 8, 9]);
        first.cache.lock().unwrap().put(key.clone(), &output);
        assert_eq!(first.stats()["entries"], 1);
        assert_eq!(second.stats()["entries"], 0);
        assert!(second.cache.lock().unwrap().get(&key).is_none());
    }
    #[test]
    fn bounded_and_expiring() {
        let mut c = Cache::default();
        let mut output = Output::new(json!({}));
        output.images.push(vec![1]);
        for i in 0..=CAP / MIN {
            c.put(json!(i), &output)
        }
        assert!(c.get(&json!(0)).is_none());
        assert!(c.get(&json!(1)).is_some());
        c.0.front_mut().unwrap().created -= TTL;
        assert!(c.get(&json!(1)).is_none());
    }
}
