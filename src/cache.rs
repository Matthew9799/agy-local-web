use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::util::lock_unpoison;

const MAX_CACHE_ENTRIES: usize = 512;
const TARGET_EVICT_ENTRIES: usize = 256;

static MEM: OnceLock<Mutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();

fn map() -> &'static Mutex<HashMap<String, (Instant, Value)>> {
    MEM.get_or_init(|| Mutex::new(HashMap::with_capacity(64)))
}

pub fn cache_get(key: &str) -> Option<Value> {
    let now = Instant::now();
    let mut g = lock_unpoison(map());
    if let Some((exp, val)) = g.get(key) {
        if *exp >= now {
            return Some(val.clone());
        }
        g.remove(key);
    }
    None
}

pub fn cache_set(key: &str, value: Value, ttl_seconds: f64) {
    let now = Instant::now();
    let secs = if ttl_seconds.is_finite() {
        ttl_seconds.clamp(0.05, 86_400.0)
    } else {
        1.0
    };
    let ttl = Duration::from_secs_f64(secs);
    let mut g = lock_unpoison(map());
    if g.len() >= MAX_CACHE_ENTRIES && !g.contains_key(key) {
        g.retain(|_, (exp, _)| *exp >= now);
        if g.len() >= MAX_CACHE_ENTRIES {
            let mut order: Vec<(Instant, String)> =
                g.iter().map(|(k, (exp, _))| (*exp, k.clone())).collect();
            order.sort_by_key(|(exp, _)| *exp);
            let drop_n = g.len().saturating_sub(TARGET_EVICT_ENTRIES);
            for (_, k) in order.into_iter().take(drop_n) {
                g.remove(&k);
            }
        }
    }
    g.insert(key.to_string(), (now + ttl, value));
}

pub fn cache_delete(prefix: &str) {
    let mut g = lock_unpoison(map());
    if prefix.is_empty() {
        g.clear();
    } else {
        g.retain(|k, _| !k.starts_with(prefix));
    }
}
