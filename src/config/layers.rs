//! Config layer merging (legacy file, env, DB) and the cached loader.
//! Split 1:1 from `config.rs` (v5.23.0).

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::db::Database;
use crate::util::{json_string_map, lock_unpoison};

use super::defaults::default_config;
use super::paths::{in_docker, rewrite_loopback_for_docker};

static CFG_CACHE: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();
const CFG_CACHE_TTL: Duration = Duration::from_secs(2);

fn deep_merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(bv) if bv.is_object() && v.is_object() => deep_merge(bv, v),
                    _ => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (b, o) => *b = o.clone(),
    }
}

fn ensure_config_sections(cfg: &mut Value) {
    let defaults = default_config();
    if !cfg.is_object() {
        *cfg = defaults;
        return;
    }
    if let (Some(root), Some(def_obj)) = (cfg.as_object_mut(), defaults.as_object()) {
        for (k, def_sec) in def_obj {
            if !root.get(k).map(|v| v.is_object()).unwrap_or(false) {
                root.insert(k.clone(), def_sec.clone());
            }
        }
    }
}

pub fn invalidate_config_cache() {
    let lock = CFG_CACHE.get_or_init(|| Mutex::new(None));
    *lock_unpoison(lock) = None;
}

pub fn load_config_cached(db: &Database) -> Value {
    let lock = CFG_CACHE.get_or_init(|| Mutex::new(None));
    {
        let g = lock_unpoison(lock);
        if let Some((ts, ref val)) = *g {
            if ts.elapsed() < CFG_CACHE_TTL {
                return val.clone();
            }
        }
    }
    let cfg = load_config(db);
    *lock_unpoison(lock) = Some((Instant::now(), cfg.clone()));
    cfg
}

fn apply_legacy_file_layer(cfg: &mut Value) -> bool {
    let cfg_path_str = std::env::var("AGY_LOCAL_CONFIG").unwrap_or_default();
    let trimmed = cfg_path_str.trim();
    if trimmed.is_empty() {
        return false;
    }
    let p = Path::new(trimmed);
    if !p.is_file() {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(p) else {
        return false;
    };
    let clean = raw.trim_start_matches('\u{FEFF}');
    let Ok(user_cfg) = serde_json::from_str::<Value>(clean) else {
        return false;
    };
    deep_merge(cfg, &user_cfg);
    ensure_config_sections(cfg);

    let has_prov = user_cfg.get("provider").is_some();
    if !has_prov && (user_cfg.get("strata").is_some() || user_cfg.get("desktop").is_some()) {
        let direct = cfg["proxy"]["direct_url"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let fallback_direct = format!(
            "http://{}:{}/v1",
            cfg["desktop"]["host"]
                .as_str()
                .unwrap_or("host.docker.internal"),
            cfg["desktop"]["port"].as_u64().unwrap_or(1234)
        );
        cfg["provider"]["type"] = json!("strata");
        cfg["provider"]["base_url"] = json!(if direct.is_empty() {
            fallback_direct
        } else {
            direct
        });
        cfg["provider"]["api_key"] = cfg["strata"]["api_key"].clone();
        cfg["provider"]["model"] = cfg["strata"]["model"].clone();
    }
    true
}

fn non_empty_env(var: &str) -> Option<String> {
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn apply_env_layer(cfg: &mut Value, has_legacy_file: bool) {
    if in_docker() {
        for key in ["lms2_proxy_url", "lms_proxy_url", "direct_url"] {
            let cur = cfg["proxy"][key].as_str().unwrap_or("").to_string();
            cfg["proxy"][key] = json!(rewrite_loopback_for_docker(&cur));
        }
    }

    if let Some(lp) = non_empty_env("LLM_PROVIDER") {
        cfg["provider"]["type"] = json!(lp.to_lowercase());
    } else if non_empty_env("STRATA_HOST").is_some() && !has_legacy_file {
        cfg["provider"]["type"] = json!("strata");
    }

    if let Some(u) = non_empty_env("LLM_BASE_URL") {
        cfg["provider"]["base_url"] = json!(rewrite_loopback_for_docker(&u));
    }
    if let Some(k) = non_empty_env("LLM_API_KEY") {
        cfg["provider"]["api_key"] = json!(k);
    }
    if let Some(m) = non_empty_env("LLM_MODEL") {
        cfg["provider"]["model"] = json!(m);
    }
    if let Some(thr) = non_empty_env("LLM_COMPACTION_THRESHOLD").and_then(|s| s.parse::<u64>().ok())
    {
        cfg["provider"]["compaction_token_threshold"] = json!(thr);
        cfg["agent"]["compaction_token_threshold"] = json!(thr);
    }
    if let Ok(hdr_s) = std::env::var("LLM_EXTRA_HEADERS") {
        if let Ok(val) = serde_json::from_str::<Value>(&hdr_s) {
            if val.is_object() {
                cfg["provider"]["extra_headers"] = json!(json_string_map(&val));
            }
        }
    }

    if let Some(h) = non_empty_env("STRATA_HOST") {
        cfg["desktop"]["host"] = json!(h);
    }
    if let Some(p) = non_empty_env("STRATA_PORT")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&p| (1..=65535).contains(&p))
    {
        cfg["desktop"]["port"] = json!(p);
    }
    if let Some(m) = non_empty_env("STRATA_MAC") {
        cfg["desktop"]["mac"] = json!(m);
    }
    if let Some(k) = non_empty_env("STRATA_API_KEY").or_else(|| non_empty_env("UPSTREAM_API_KEY")) {
        cfg["strata"]["api_key"] = json!(k);
    }
    if let Some(m) = non_empty_env("STRATA_MODEL") {
        cfg["strata"]["model"] = json!(m);
    }
    if let Some(u) = non_empty_env("LMS2_PROXY_URL") {
        cfg["proxy"]["lms2_proxy_url"] = json!(rewrite_loopback_for_docker(&u));
    }
    if let Some(u) = non_empty_env("LMS_PROXY_URL") {
        cfg["proxy"]["lms_proxy_url"] = json!(rewrite_loopback_for_docker(&u));
    }
    if let Some(pm) = non_empty_env("AGY_LOCAL_PROXY_MODE") {
        cfg["proxy"]["mode"] = json!(pm);
    }
}

fn apply_db_layer(cfg: &mut Value, db: &Database) {
    let Some(Value::Object(saved)) = db.get_setting("llm_connection") else {
        return;
    };
    if saved.is_empty() {
        return;
    }

    // A typeless saved payload must NOT inherit whatever the env/legacy
    // layers just wrote (strata when STRATA_HOST is set) — that was the
    // "save reverts to Strata" bug. A saved connection without an explicit
    // type is treated as llama.cpp (the default preset); only an explicit
    // saved `type` (or nested `connection.type`) changes it.
    let ptype = saved
        .get("type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            saved
                .get("connection")
                .and_then(|c| c.get("type"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "llama_cpp".to_string());
    cfg["provider"]["type"] = json!(ptype);

    if let Some(u) = saved.get("base_url").and_then(|v| v.as_str()) {
        cfg["provider"]["base_url"] = json!(rewrite_loopback_for_docker(u.trim()));
    }
    if let Some(k) = saved.get("api_key").and_then(|v| v.as_str()) {
        cfg["provider"]["api_key"] = json!(k);
    }
    if let Some(m) = saved.get("model").and_then(|v| v.as_str()) {
        let clean_m = if m.trim().is_empty() {
            "auto"
        } else {
            m.trim()
        };
        cfg["provider"]["model"] = json!(clean_m);
    }
    if let Some(hdrs) = saved.get("extra_headers").filter(|v| v.is_object()) {
        cfg["provider"]["extra_headers"] = json!(json_string_map(hdrs));
    }
    if let Some(thr) = saved
        .get("compaction_token_threshold")
        .and_then(|v| v.as_u64())
    {
        cfg["provider"]["compaction_token_threshold"] = json!(thr);
        cfg["agent"]["compaction_token_threshold"] = json!(thr);
    }
    if let Some(sh) = saved
        .get("strata_host")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        cfg["desktop"]["host"] = json!(sh.trim());
    }
    if let Some(sp) = saved
        .get("strata_port")
        .and_then(|v| v.as_u64())
        .filter(|&p| (1..=65535).contains(&p))
    {
        cfg["desktop"]["port"] = json!(sp);
    }
    if let Some(mac) = saved.get("strata_mac").and_then(|v| v.as_str()) {
        cfg["desktop"]["mac"] = json!(mac.trim());
    }
    if let Some(wol) = saved.get("wol_enabled").and_then(|v| v.as_bool()) {
        cfg["desktop"]["wol_enabled"] = json!(wol);
    }
    if let Some(Value::Array(bcs)) = saved.get("wol_broadcasts") {
        let list: Vec<String> = bcs
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            cfg["desktop"]["wol_broadcasts"] = json!(list);
        }
    }
    if let Some(pm) = saved
        .get("proxy_mode")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        cfg["proxy"]["mode"] = json!(pm.trim());
    }
    if let Some(u2) = saved
        .get("lms2_proxy_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        cfg["proxy"]["lms2_proxy_url"] = json!(rewrite_loopback_for_docker(u2.trim()));
    }
    if let Some(u1) = saved
        .get("lms_proxy_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        cfg["proxy"]["lms_proxy_url"] = json!(rewrite_loopback_for_docker(u1.trim()));
    }
    if ptype == "strata" {
        if let Some(k) = saved.get("api_key").and_then(|v| v.as_str()) {
            cfg["strata"]["api_key"] = json!(k);
        }
        let raw_host = cfg["desktop"]["host"]
            .as_str()
            .unwrap_or("host.docker.internal")
            .trim()
            .trim_matches(['[', ']']);
        let safe_host = !raw_host.is_empty()
            && if raw_host.contains(':') {
                raw_host.parse::<std::net::Ipv6Addr>().is_ok()
            } else {
                raw_host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            };
        if safe_host {
            let formatted_host = if raw_host.contains(':') {
                format!("[{raw_host}]")
            } else {
                raw_host.to_string()
            };
            let direct = format!(
                "http://{}:{}/v1",
                formatted_host,
                cfg["desktop"]["port"].as_u64().unwrap_or(1234)
            );
            cfg["proxy"]["direct_url"] = json!(direct);
        }
    }
}

pub fn load_config(db: &Database) -> Value {
    let mut cfg = default_config();
    let has_legacy_file = apply_legacy_file_layer(&mut cfg);
    apply_env_layer(&mut cfg, has_legacy_file);
    // The DB layer (settings saved via the UI) is the single source of truth and
    // MUST always run last: a saved connection is an explicit operator action and
    // outranks the legacy file / env layers. Before v5.10.6 the env layer could
    // re-assert provider.type=strata (STRATA_HOST in .env + AGY_LOCAL_CONFIG
    // legacy file) whenever the saved payload carried no `type` key (e.g. an
    // activated profile stored only a nested connection), silently flipping a
    // saved llama.cpp connection back to Strata on the very next load.
    apply_db_layer(&mut cfg, db);
    cfg
}

#[cfg(test)]
mod tests {
    use super::super::paths::rewrite_loopback_for_docker;

    #[test]
    fn loopback_rewrite_respects_host_boundaries() {
        std::env::set_var("IN_DOCKER", "1");
        assert_eq!(
            rewrite_loopback_for_docker("http://127.0.0.1:8080/v1"),
            "http://host.docker.internal:8080/v1"
        );
        assert_eq!(
            rewrite_loopback_for_docker("http://localhost/v1"),
            "http://host.docker.internal/v1"
        );
        assert_eq!(
            rewrite_loopback_for_docker("http://localhost.example.com/v1"),
            "http://localhost.example.com/v1"
        );
        std::env::remove_var("IN_DOCKER");
    }
}
