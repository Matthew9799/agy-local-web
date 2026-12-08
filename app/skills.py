"""Global Shared Skills manager — one skills folder shared across every project/workspace.

Skills live in a single directory (``AGY_SHARED_SKILLS_DIR`` env var, defaulting to
``<db_dir>/shared_skills``, i.e. ``/data/shared_skills`` in Docker). Each skill can be
either:
  - ``<dir>/<slug>/SKILL.md`` (standard directory-based skill with optional assets)
  - ``<dir>/<slug>.md`` (single-file markdown skill)

Optional YAML-like frontmatter at the top of the file:
    ---
    name: my-skill
    description: Short description of when to apply this skill
    ---

Enabled shared skills are injected automatically into every conversation's system
instructions regardless of active workspace.
"""

from __future__ import annotations

import os
import re
from pathlib import Path
from typing import Any

from . import db

_SLUG_RE = re.compile(r"[^a-zA-Z0-9._-]+")
_FRONTMATTER_RE = re.compile(r"\A---\s*\n(.*?)\n---\s*\n?", re.DOTALL)


def get_shared_skills_dir() -> Path:
    env_dir = (os.environ.get("AGY_SHARED_SKILLS_DIR") or "").strip()
    if env_dir:
        p = Path(env_dir).expanduser()
    else:
        p = db.DB_PATH.parent / "shared_skills"
    p.mkdir(parents=True, exist_ok=True)
    return p


def _slugify(name: str) -> str:
    slug = _SLUG_RE.sub("-", (name or "").strip().lower()).strip("-.")
    if not slug or slug in (".", ".."):
        raise ValueError("Invalid skill name")
    return slug[:64]


def _parse_frontmatter(raw: str) -> tuple[dict[str, str], str]:
    m = _FRONTMATTER_RE.match(raw or "")
    if not m:
        return {}, raw or ""
    meta: dict[str, str] = {}
    for line in m.group(1).splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            k = k.strip().lower()
            v = v.strip().strip('"').strip("'")
            if k:
                meta[k] = v
    body = raw[m.end() :]
    return meta, body


def _disabled_set() -> set[str]:
    raw = db.get_setting("disabled_shared_skills", [])
    if not isinstance(raw, list):
        return set()
    return {str(x).strip().lower() for x in raw if str(x).strip()}


def _save_disabled_set(names: set[str]) -> None:
    db.set_setting("disabled_shared_skills", sorted(names))


def _skill_file_for_slug(root: Path, slug: str) -> Path | None:
    dir_md = root / slug / "SKILL.md"
    if dir_md.is_file():
        return dir_md
    flat_md = root / f"{slug}.md"
    if flat_md.is_file():
        return flat_md
    return None


def _read_skill_entry(slug: str, path: Path, disabled: set[str]) -> dict[str, Any]:
    raw = path.read_text(encoding="utf-8", errors="replace")
    meta, body = _parse_frontmatter(raw)
    display_name = meta.get("name") or slug
    desc = meta.get("description") or ""
    if not desc:
        for ln in body.splitlines():
            s = ln.strip().lstrip("#").strip()
            if s:
                desc = s[:180]
                break
    st = path.stat()
    return {
        "name": slug,
        "display_name": display_name,
        "description": desc,
        "content": body.strip(),
        "raw": raw,
        "path": str(path),
        "enabled": slug.lower() not in disabled,
        "size": st.st_size,
        "updated_at": st.st_mtime,
    }


def list_skills() -> list[dict[str, Any]]:
    root = get_shared_skills_dir()
    disabled = _disabled_set()
    seen: dict[str, Path] = {}
    for child in sorted(root.iterdir(), key=lambda p: p.name.lower()):
        if child.name.startswith("."):
            continue
        if child.is_dir():
            md = child / "SKILL.md"
            if md.is_file():
                seen[child.name] = md
        elif child.is_file() and child.suffix.lower() == ".md":
            seen.setdefault(child.stem, child)
    out: list[dict[str, Any]] = []
    for slug, path in sorted(seen.items(), key=lambda kv: kv[0].lower()):
        try:
            out.append(_read_skill_entry(slug, path, disabled))
        except OSError:
            continue
    return out


def get_skill(name: str) -> dict[str, Any] | None:
    try:
        slug = _slugify(name)
    except ValueError:
        return None
    root = get_shared_skills_dir()
    path = _skill_file_for_slug(root, slug)
    if not path:
        return None
    return _read_skill_entry(slug, path, _disabled_set())


def save_skill(name: str, *, description: str = "", content: str = "", enabled: bool = True) -> dict[str, Any]:
    slug = _slugify(name)
    root = get_shared_skills_dir()
    skill_dir = root / slug
    skill_dir.mkdir(parents=True, exist_ok=True)
    skill_file = skill_dir / "SKILL.md"
    clean_desc = (description or "").replace("\n", " ").strip()
    clean_body = (content or "").strip()
    if clean_body.startswith("---\n"):
        raw = clean_body + "\n"
    else:
        raw = f"---\nname: {slug}\ndescription: {clean_desc or slug}\n---\n\n{clean_body}\n"
    skill_file.write_text(raw, encoding="utf-8")
    # Remove any legacy flat file of the same slug to avoid ambiguity
    flat = root / f"{slug}.md"
    if flat.is_file():
        flat.unlink(missing_ok=True)
    set_skill_enabled(slug, enabled)
    return _read_skill_entry(slug, skill_file, _disabled_set())


def set_skill_enabled(name: str, enabled: bool) -> dict[str, Any] | None:
    try:
        slug = _slugify(name)
    except ValueError:
        return None
    root = get_shared_skills_dir()
    path = _skill_file_for_slug(root, slug)
    if not path:
        return None
    disabled = _disabled_set()
    if enabled:
        disabled.discard(slug.lower())
    else:
        disabled.add(slug.lower())
    _save_disabled_set(disabled)
    return _read_skill_entry(slug, path, disabled)


def delete_skill(name: str) -> bool:
    try:
        slug = _slugify(name)
    except ValueError:
        return False
    root = get_shared_skills_dir()
    deleted = False
    skill_dir = root / slug
    if skill_dir.is_dir():
        import shutil

        shutil.rmtree(skill_dir, ignore_errors=True)
        deleted = True
    flat = root / f"{slug}.md"
    if flat.is_file():
        flat.unlink(missing_ok=True)
        deleted = True
    if deleted:
        disabled = _disabled_set()
        disabled.discard(slug.lower())
        _save_disabled_set(disabled)
    return deleted


def build_skills_prompt_block(max_chars: int = 12_000) -> str:
    """Render enabled shared skills into a compact system-instruction block."""
    skills = [s for s in list_skills() if s.get("enabled")]
    if not skills:
        return ""
    lines = [
        "<shared_skills>",
        f"Shared skills folder: {get_shared_skills_dir()}",
        "The following user-defined shared skills apply across all projects and workspaces:",
    ]
    used = sum(len(x) for x in lines)
    for sk in skills:
        header = f"\n## Skill: {sk['name']} — {sk['description']} ({sk['path']})"
        body = (sk.get("content") or "").strip()
        if len(body) > 2500:
            body = body[:2500] + "\n...[truncated; read full SKILL.md if needed]..."
        block = f"{header}\n{body}" if body else header
        if used + len(block) > max_chars:
            lines.append(f"\n- {sk['name']} ({sk['path']}): {sk['description']}")
            continue
        lines.append(block)
        used += len(block)
    lines.append("</shared_skills>")
    return "\n".join(lines)
