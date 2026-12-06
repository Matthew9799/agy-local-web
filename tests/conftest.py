"""Shared pytest fixtures isolating agy-local-web state in temporary directories."""

from __future__ import annotations

import os
import sys
import tempfile
from pathlib import Path

import pytest

# Isolate DATA_DIR before importing app modules so live /data is never touched.
_TEST_DATA = Path(tempfile.mkdtemp(prefix="agy_web_test_"))
os.environ["AGY_DATA_DIR"] = str(_TEST_DATA)
os.environ["AGY_WEB_DB_PATH"] = str(_TEST_DATA / "agy_local.db")
os.environ["AGY_WEB_UPLOAD_DIR"] = str(_TEST_DATA / "uploads")
os.environ["AGY_WEB_SDK_DIR"] = str(_TEST_DATA / "sdk_sessions")
os.environ["AGY_LOCAL_CONFIG"] = str(_TEST_DATA / "nonexistent_agy_config.json")
os.environ["IN_DOCKER"] = "0"
os.environ["AGY_HOST_EXEC"] = "0"
# Strip credential/provider vars the host runner may export so tests stay hermetic.
for _var in ("AGY_WEB_PASSWORD_HASH", "STRATA_API_KEY", "AGY_WEB_SECRET", "LLM_API_KEY", "LLM_PROVIDER", "STRATA_HOST", "STRATA_PORT"):
    os.environ.pop(_var, None)

os.environ["AGY_WEB_USERNAME"] = "testadmin"
os.environ["AGY_WEB_PASSWORD"] = "TestPassword123!"
os.environ["AGY_SESSION_SECRET"] = "test-session-secret-key-for-agy-pytest-suite"

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from app import auth, cache, config, db, main as web_main  # noqa: E402

# Snapshot so e2e/ or other suites can restore pristine state afterwards.
_UNIT_TEST_ENV_SNAPSHOT = {k: os.environ.get(k) for k in (
    "AGY_DATA_DIR", "AGY_WEB_DB_PATH", "AGY_WEB_UPLOAD_DIR", "AGY_WEB_USERNAME",
    "AGY_WEB_PASSWORD", "AGY_SESSION_SECRET",
)}
_UNIT_TEST_DB_PATH = db.DB_PATH


@pytest.fixture(autouse=True)
def _isolated_db(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    data_dir = tmp_path / "data"
    data_dir.mkdir(parents=True, exist_ok=True)
    monkeypatch.setattr(db, "DB_PATH", data_dir / "agy_local.db")
    monkeypatch.setattr(web_main, "UPLOAD_DIR", data_dir / "uploads")
    db._reset_pool()
    config.invalidate_config_cache()
    os.environ["AGY_WEB_USERNAME"] = "testadmin"
    os.environ["AGY_WEB_PASSWORD"] = "TestPassword123!"
    monkeypatch.setenv("AGY_WEB_USERNAME", "testadmin")
    monkeypatch.setenv("AGY_WEB_PASSWORD", "TestPassword123!")
    db.init_db()
    db.delete_setting("password_hash")  # e2e or prior suites may have seeded one
    cache.cache_delete("")
    auth._LOGIN_FAILURES.clear()
    auth.ensure_initial_credentials()
    yield data_dir
    # Restore module-level pointers after each test so other suites (e.g. e2e)
    # never inherit this suite's per-test tmp DB.
    db._reset_pool()
    config.invalidate_config_cache()
    db.DB_PATH = _UNIT_TEST_DB_PATH
    web_main.UPLOAD_DIR = Path(os.environ.get("AGY_WEB_UPLOAD_DIR", "/data/uploads"))
