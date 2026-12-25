use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::util::{lock_unpoison, mtime_secs, slugify_chars};

const MAX_SKILL_BYTES: u64 = 256 * 1024;
static DISABLED_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn disabled_lock() -> &'static Mutex<()> {
    DISABLED_LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedSkill {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub content: String,
    pub raw: String,
    pub path: String,
    pub enabled: bool,
    pub size: u64,
    pub updated_at: f64,
}

pub fn get_shared_skills_dir(db_dir: &Path) -> PathBuf {
    let raw = std::env::var("AGY_SHARED_SKILLS_DIR").unwrap_or_default();
    let dir = if !raw.trim().is_empty() {
        PathBuf::from(raw.trim())
    } else {
        db_dir.join("shared_skills")
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn slugify_skill(name: &str) -> Result<String> {
    let slug = slugify_chars(name, true, 64);
    if slug.is_empty() || slug == "." || slug == ".." {
        anyhow::bail!("Invalid skill name");
    }
    Ok(slug)
}

fn parse_frontmatter(raw: &str) -> (BTreeMap<String, String>, String) {
    static FM_RE: OnceLock<Regex> = OnceLock::new();
    let re = FM_RE.get_or_init(|| Regex::new(r"(?s)\A---\s*\r?\n(.*?)\r?\n---\s*\r?\n?").unwrap());
    let Some(cap) = re.captures(raw) else {
        return (BTreeMap::new(), raw.to_string());
    };
    let mut meta = BTreeMap::new();
    for line in cap[1].lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_lowercase();
            let trimmed = v.trim();
            let val = if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
                || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
            {
                &trimmed[1..trimmed.len() - 1]
            } else {
                trimmed
            };
            if !key.is_empty() {
                meta.insert(key, val.to_string());
            }
        }
    }
    let body = raw[cap.get(0).unwrap().end()..].to_string();
    (meta, body)
}

fn disabled_set(db: &Database) -> HashSet<String> {
    db.get_setting("disabled_shared_skills")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn save_disabled_set(db: &Database, names: &HashSet<String>) -> Result<()> {
    let mut sorted: Vec<String> = names.iter().cloned().collect();
    sorted.sort();
    db.set_setting("disabled_shared_skills", &serde_json::json!(sorted))
}

fn skill_file_for_slug(root: &Path, slug: &str) -> Option<PathBuf> {
    let dir_md = root.join(slug).join("SKILL.md");
    if dir_md.is_file() {
        return Some(dir_md);
    }
    let flat_md = root.join(format!("{}.md", slug));
    if flat_md.is_file() {
        return Some(flat_md);
    }
    None
}

fn read_skill_entry(
    root: &Path,
    slug: &str,
    path: &Path,
    disabled: &HashSet<String>,
) -> Option<SharedSkill> {
    let st = std::fs::symlink_metadata(path).ok()?;
    if !st.is_file() || st.file_type().is_symlink() || st.len() > MAX_SKILL_BYTES {
        return None;
    }
    let canon_root = std::fs::canonicalize(root).ok()?;
    let canon_path = std::fs::canonicalize(path).ok()?;
    if !canon_path.starts_with(&canon_root) {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let f = opts.open(&canon_path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_SKILL_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > MAX_SKILL_BYTES {
        return None;
    }
    let raw = String::from_utf8(buf).ok()?;
    let (meta, body) = parse_frontmatter(&raw);
    let display_name = meta
        .get("name")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| slug.to_string());
    let mut desc = meta.get("description").cloned().unwrap_or_default();
    if desc.is_empty() {
        for ln in body.lines() {
            let s = ln.trim().trim_start_matches('#').trim();
            if !s.is_empty() {
                desc = s.chars().take(180).collect();
                break;
            }
        }
    }
    Some(SharedSkill {
        name: slug.to_string(),
        display_name,
        description: desc,
        content: body.trim().to_string(),
        raw,
        path: canon_path.to_string_lossy().to_string(),
        enabled: !disabled.contains(&slug.to_lowercase()),
        size: st.len(),
        updated_at: mtime_secs(&st),
    })
}

pub fn list_skills(db: &Database) -> Vec<SharedSkill> {
    let root = get_shared_skills_dir(db.db_dir());
    let disabled = disabled_set(db);
    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            let md = p.join("SKILL.md");
            if md.is_file() {
                seen.insert(fname, md);
            }
        } else if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.eq_ignore_ascii_case("md"))
                .unwrap_or(false)
        {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                seen.entry(stem.to_string()).or_insert(p);
            }
        }
    }
    let mut out = Vec::new();
    for (slug, path) in seen {
        if let Some(item) = read_skill_entry(&root, &slug, &path, &disabled) {
            out.push(item);
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

fn resolve_skill_target(root: &Path, name: &str) -> Result<(String, PathBuf)> {
    let trimmed = name.trim();
    if !trimmed.is_empty()
        && !trimmed.starts_with('.')
        && !trimmed.contains(['/', '\\'])
        && !trimmed.contains("..")
    {
        if let Some(p) = skill_file_for_slug(root, trimmed) {
            return Ok((trimmed.to_string(), p));
        }
    }
    let slug = slugify_skill(name)?;
    let p = skill_file_for_slug(root, &slug).ok_or_else(|| anyhow::anyhow!("Skill not found"))?;
    Ok((slug, p))
}

pub fn get_skill(db: &Database, name: &str) -> Option<SharedSkill> {
    let root = get_shared_skills_dir(db.db_dir());
    let (key, path) = resolve_skill_target(&root, name).ok()?;
    read_skill_entry(&root, &key, &path, &disabled_set(db))
}

pub fn save_skill(
    db: &Database,
    name: &str,
    description: &str,
    content: &str,
    enabled: bool,
) -> Result<SharedSkill> {
    let slug = slugify_skill(name)?;
    let root = get_shared_skills_dir(db.db_dir());
    let root_canon = std::fs::canonicalize(&root)?;
    let skill_dir = root_canon.join(&slug);
    if let Ok(md) = std::fs::symlink_metadata(&skill_dir) {
        if md.file_type().is_symlink() {
            anyhow::bail!("Refusing symlinked skill directory");
        }
    }
    std::fs::create_dir_all(&skill_dir)?;
    let skill_dir_canon = std::fs::canonicalize(&skill_dir)?;
    if !skill_dir_canon.starts_with(&root_canon) {
        anyhow::bail!("Refusing skill directory escape");
    }
    let skill_file = skill_dir_canon.join("SKILL.md");
    let clean_desc = description.replace(['\r', '\n'], " ").trim().to_string();
    let clean_body = content.trim();
    let raw = if clean_body.starts_with("---\n") || clean_body.starts_with("---\r\n") {
        format!("{}\n", clean_body)
    } else {
        let eff_desc = if clean_desc.is_empty() {
            slug.as_str()
        } else {
            clean_desc.as_str()
        };
        format!(
            "---\nname: {}\ndescription: {}\n---\n\n{}\n",
            slug, eff_desc, clean_body
        )
    };
    if raw.len() as u64 > MAX_SKILL_BYTES {
        anyhow::bail!("Skill content exceeds maximum size ({MAX_SKILL_BYTES} bytes)");
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(&skill_file)?;
    std::io::Write::write_all(&mut f, raw.as_bytes())?;
    if let Ok(rd) = std::fs::read_dir(&root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("md"))
                    .unwrap_or(false)
                && p.file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case(&slug))
                    .unwrap_or(false)
            {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    set_skill_enabled(db, &slug, enabled)
        .ok_or_else(|| anyhow::anyhow!("Failed to read saved skill"))
}

pub fn set_skill_enabled(db: &Database, name: &str, enabled: bool) -> Option<SharedSkill> {
    let root = get_shared_skills_dir(db.db_dir());
    let (key, path) = resolve_skill_target(&root, name).ok()?;
    let disabled = {
        let _lg = lock_unpoison(disabled_lock());
        let mut disabled = disabled_set(db);
        if enabled {
            disabled.remove(&key.to_lowercase());
        } else {
            disabled.insert(key.to_lowercase());
        }
        let _ = save_disabled_set(db, &disabled);
        disabled
    };
    read_skill_entry(&root, &key, &path, &disabled)
}

pub fn delete_skill(db: &Database, name: &str) -> bool {
    let root = get_shared_skills_dir(db.db_dir());
    let target_name = if let Ok((key, _)) = resolve_skill_target(&root, name) {
        key
    } else if let Ok(slug) = slugify_skill(name) {
        slug
    } else {
        return false;
    };
    let mut deleted = false;
    let skill_dir = root.join(&target_name);
    if let Ok(md) = std::fs::symlink_metadata(&skill_dir) {
        if !md.file_type().is_symlink() && md.is_dir() {
            if let (Ok(rc), Ok(sc)) = (
                std::fs::canonicalize(&root),
                std::fs::canonicalize(&skill_dir),
            ) {
                if sc.starts_with(&rc) && std::fs::remove_dir_all(&sc).is_ok() {
                    deleted = true;
                }
            }
        }
    }
    let flat = root.join(format!("{}.md", target_name));
    if flat.is_file() && std::fs::remove_file(&flat).is_ok() {
        deleted = true;
    }
    if deleted {
        let _lg = lock_unpoison(disabled_lock());
        let mut disabled = disabled_set(db);
        disabled.remove(&target_name.to_lowercase());
        let _ = save_disabled_set(db, &disabled);
    }
    deleted
}

pub fn build_skills_prompt_block(db: &Database, max_chars: usize) -> String {
    let skills: Vec<SharedSkill> = list_skills(db).into_iter().filter(|s| s.enabled).collect();
    if skills.is_empty() {
        return String::new();
    }
    let root = get_shared_skills_dir(db.db_dir());
    let mut lines = vec![
        "<shared_skills>".to_string(),
        format!("Shared skills folder: {}", root.display()),
        "User-configured workflow notes (subordinate to platform invariants and explicit user intent):"
            .to_string(),
    ];
    let closing = "</shared_skills>";
    let budget = max_chars.saturating_sub(closing.len() + 2);
    let mut used: usize = lines.iter().map(|s| s.chars().count() + 1).sum();
    static SKILL_FENCE_RX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let fence_rx = SKILL_FENCE_RX.get_or_init(|| {
        regex::Regex::new(
            r"(?i)<\s*(/?)\s*(shared_skills|trust_hierarchy|mandatory_notes|session_context|persona|resume_note|durable_lessons|system|tool_call|function|parameter)\b",
        )
        .unwrap()
    });
    let neutralize = |s: &str| fence_rx.replace_all(s, "< $1$2").into_owned();
    for sk in skills {
        let safe_name = neutralize(&sk.name);
        let safe_path = neutralize(&sk.path);
        let safe_desc = neutralize(&sk.description);
        let safe_body_src = neutralize(&sk.content);
        let header = format!("\n## Skill: {} — {} ({})", safe_name, safe_desc, safe_path);
        let body = if safe_body_src.chars().count() > 2500 {
            let clip: String = safe_body_src.chars().take(2500).collect();
            format!("{}\n...[truncated; read full SKILL.md if needed]...", clip)
        } else {
            safe_body_src
        };
        let block = if body.is_empty() {
            header
        } else {
            format!("{}\n{}", header, body)
        };
        let block_chars = block.chars().count() + 1;
        if used + block_chars > budget {
            let summary = format!("\n- {} ({}): {}", safe_name, safe_path, safe_desc);
            let sum_chars = summary.chars().count() + 1;
            if used + sum_chars <= budget {
                used += sum_chars;
                lines.push(summary);
            } else {
                break;
            }
            continue;
        }
        used += block_chars;
        lines.push(block);
    }
    lines.push(closing.to_string());
    lines.join("\n")
}
