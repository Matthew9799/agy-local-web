use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::util::lock_unpoison;

const MAX_CACHE_ENTRIES: usize = 512;
const TARGET_EVICT_ENTRIES: usize = 256;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SINGLE_ENTRY_BYTES: usize = 2 * 1024 * 1024;

struct CacheEntry {
    expiry: Instant,
    bytes: usize,
    value: Value,
}

type CacheMap = HashMap<String, CacheEntry>;

static MEM: OnceLock<Mutex<CacheMap>> = OnceLock::new();

fn map() -> &'static Mutex<CacheMap> {
    MEM.get_or_init(|| Mutex::new(HashMap::with_capacity(64)))
}

fn estimate_value_bytes(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) => 8,
        Value::Number(n) => n.to_string().len() + 8,
        Value::String(s) => s.len() + 16,
        Value::Array(arr) => 16 + arr.iter().map(estimate_value_bytes).sum::<usize>(),
        Value::Object(obj) => {
            16 + obj
                .iter()
                .map(|(k, val)| k.len() + 16 + estimate_value_bytes(val))
                .sum::<usize>()
        }
    }
}

pub fn cache_get(key: &str) -> Option<Value> {
    let now = Instant::now();
    let mut g = lock_unpoison(map());
    if let Some(entry) = g.get(key) {
        if entry.expiry >= now {
            return Some(entry.value.clone());
        }
    }
    g.remove(key);
    None
}

pub fn cache_set(key: &str, value: Value, ttl_seconds: f64) {
    let size = key.len() + estimate_value_bytes(&value);
    if size > MAX_SINGLE_ENTRY_BYTES {
        return;
    }
    let now = Instant::now();
    let secs = if ttl_seconds.is_finite() {
        ttl_seconds.clamp(0.05, 86_400.0)
    } else {
        1.0
    };
    let ttl = Duration::from_secs_f64(secs);
    let mut g = lock_unpoison(map());
    let total_bytes: usize = g.values().map(|e| e.bytes).sum();
    if (g.len() >= MAX_CACHE_ENTRIES && !g.contains_key(key))
        || total_bytes.saturating_add(size) > MAX_CACHE_BYTES
    {
        g.retain(|_, e| e.expiry >= now);
        let mut cur_bytes: usize = g.values().map(|e| e.bytes).sum();
        if g.len() >= MAX_CACHE_ENTRIES || cur_bytes.saturating_add(size) > MAX_CACHE_BYTES {
            let mut order: Vec<(Instant, String, usize)> = g
                .iter()
                .map(|(k, e)| (e.expiry, k.clone(), e.bytes))
                .collect();
            order.sort_by_key(|(exp, _, _)| *exp);
            let target_len = if g.len() >= MAX_CACHE_ENTRIES {
                TARGET_EVICT_ENTRIES
            } else {
                g.len()
            };
            for (_, k, b) in order {
                if g.len() <= target_len && cur_bytes.saturating_add(size) <= MAX_CACHE_BYTES {
                    break;
                }
                g.remove(&k);
                cur_bytes = cur_bytes.saturating_sub(b);
            }
        }
    }
    g.insert(
        key.to_string(),
        CacheEntry {
            expiry: now + ttl,
            bytes: size,
            value,
        },
    );
}

pub fn cache_delete(prefix: &str) {
    let mut g = lock_unpoison(map());
    if prefix.is_empty() {
        g.clear();
    } else {
        g.retain(|k, _| !k.starts_with(prefix));
    }
}
