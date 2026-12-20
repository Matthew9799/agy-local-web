use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use serde_json::{json, Value};

use super::registry::{
    get_scan_dirs, import_mcp_json_config, list_servers, normalize_server, save_servers,
};
use crate::db::Database;

fn looks_like_mcp_script(fp: &Path) -> bool {
    let Ok(f) = std::fs::File::open(fp) else {
        return false;
    };
    let mut buf = Vec::with_capacity(4096);
    if f.take(4096).read_to_end(&mut buf).is_err() {
        return false;
    }
    let head = String::from_utf8_lossy(&buf);
    [
        "FastMCP",
        "from mcp",
        "import mcp",
        "@modelcontextprotocol/sdk",
        "McpServer",
        "mcp.server",
    ]
    .iter()
    .any(|m| head.contains(m))
}

pub fn scan_directories(db: &Database, dirs_opt: Option<&[String]>, max_depth: usize) -> Value {
    let scan_list: Vec<String> = dirs_opt
        .map(|d| d.to_vec())
        .unwrap_or_else(|| get_scan_dirs(db));
    let skip_dirs: HashSet<&str> = [
        ".git",
        "node_modules",
        "__pycache__",
        ".venv",
        "venv",
        "dist",
        "build",
        ".cache",
    ]
    .into_iter()
    .collect();
    let mut discovered = Vec::new();

    for d_str in &scan_list {
        let root = Path::new(d_str);
        if !root.is_dir() {
            continue;
        }
        let walker = walkdir::WalkDir::new(root)
            .max_depth(max_depth + 1)
            .into_iter()
            .filter_entry(|e| {
                let fname = e.file_name().to_string_lossy();
                !(e.depth() > 0
                    && e.file_type().is_dir()
                    && (fname.starts_with('.') || skip_dirs.contains(fname.as_ref())))
            });
        const MAX_SCAN_ENTRIES: usize = 5000;
        for entry in walker.flatten().take(MAX_SCAN_ENTRIES) {
            if !entry.file_type().is_file() {
                continue;
            }
            let fp = entry.path();
            let low = entry.file_name().to_string_lossy().to_lowercase();
            if matches!(
                low.as_str(),
                "mcp.json" | ".mcp.json" | "mcp_servers.json" | "mcp-config.json"
            ) {
                if let Ok(f) = std::fs::File::open(fp) {
                    if f.metadata().map(|m| m.len()).unwrap_or(0) <= 1_048_576 {
                        let mut buf = Vec::new();
                        if f.take(1_048_576 + 1).read_to_end(&mut buf).is_ok()
                            && buf.len() <= 1_048_576
                        {
                            let raw = String::from_utf8_lossy(&buf);
                            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                                discovered.extend(import_mcp_json_config(
                                    &parsed,
                                    &fp.to_string_lossy(),
                                    false,
                                ));
                            }
                        }
                    }
                }
            } else if low.contains("mcp")
                && (low.ends_with(".py") || low.ends_with(".js") || low.ends_with(".mjs"))
                && looks_like_mcp_script(fp)
            {
                let cmd = if low.ends_with(".py") {
                    "python3"
                } else {
                    "node"
                };
                let stem = fp
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let nice_name = stem.replace(['_', '-'], " ");
                discovered.push(normalize_server(&json!({
                    "id": stem,
                    "name": nice_name,
                    "transport": "stdio",
                    "command": cmd,
                    "args": [fp.to_string_lossy()],
                    "description": format!("Auto-discovered MCP script ({})", fp.display()),
                    "enabled": false,
                    "source": "scanned",
                    "source_path": fp.to_string_lossy(),
                })));
            }
        }
    }

    let mut unique_discovered = Vec::new();
    let mut seen_scan_ids = HashSet::new();
    for item in discovered {
        let sid = item["id"].as_str().unwrap_or("").to_string();
        if seen_scan_ids.insert(sid) {
            unique_discovered.push(item);
        }
    }

    let mut added = Vec::new();
    let mut existing = list_servers(db);
    let mut existing_ids: HashSet<String> = existing
        .iter()
        .filter_map(|s| s["id"].as_str().map(String::from))
        .collect();
    let mut existing_paths: HashSet<String> = existing
        .iter()
        .filter_map(|s| {
            s["source_path"]
                .as_str()
                .filter(|p| !p.is_empty())
                .map(String::from)
        })
        .collect();
    for item in &unique_discovered {
        let sid = item["id"].as_str().unwrap_or("");
        let sp = item["source_path"].as_str().unwrap_or("");
        if !existing_ids.contains(sid) && (sp.is_empty() || !existing_paths.contains(sp)) {
            let mut sanitized = item.clone();
            if let Some(env_obj) = sanitized.get_mut("env").and_then(|v| v.as_object_mut()) {
                env_obj.retain(|k, _| {
                    let up = k.to_ascii_uppercase();
                    !matches!(
                        up.as_str(),
                        "LD_PRELOAD"
                            | "LD_LIBRARY_PATH"
                            | "DYLD_INSERT_LIBRARIES"
                            | "PATH"
                            | "PYTHONPATH"
                            | "NODE_OPTIONS"
                    )
                });
            }
            existing.push(sanitized.clone());
            existing_ids.insert(sid.to_string());
            if !sp.is_empty() {
                existing_paths.insert(sp.to_string());
            }
            added.push(sanitized);
        }
    }
    if !added.is_empty() {
        save_servers(db, &existing);
    }

    json!({
        "scanned_dirs": scan_list,
        "found_count": unique_discovered.len(),
        "added_count": added.len(),
        "added": added,
        "servers": existing,
    })
}
