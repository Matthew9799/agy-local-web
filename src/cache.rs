use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static MEM: OnceLock<Mutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();

fn map() -> &'static Mutex<HashMap<String, (Instant, Value)>> {
    MEM.get_or_init(|| Mutex::new(HashMap::with_capacity(64)))
}

pub fn cache_get(key: &str) -> Option<Value> {
    let now = Instant::now();
    let mut g = map().lock().unwrap();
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
    let ttl = Duration::from_secs_f64(ttl_seconds.max(0.05));
    let mut g = map().lock().unwrap();
    if g.len() > 512 {
        g.retain(|_, (exp, _)| *exp >= now);
        if g.len() > 512 {
            g.clear();
        }
    }
    g.insert(key.to_string(), (now + ttl, value));
}

pub fn cache_delete(prefix: &str) {
    let mut g = map().lock().unwrap();
    if prefix.is_empty() {
        g.clear();
    } else {
        g.retain(|k, _| !k.starts_with(prefix));
    }
}

