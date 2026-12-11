"""Shared pytest environment isolation for the agy-local-web test suite.

The Python FastAPI backend was removed in v5.0.0 (Rust rewrite); the only
Python that remains is the Playwright e2e harness under `tests/e2e/`, which
boots the compiled Rust binary and uses the pure-Python `app/{db,auth,cache,config}`
modules purely as DB/auth helpers. This conftest just isolates the filesystem
state (DB, uploads, config) so a local pytest run never touches the live
`/data` volume. Per-test database resets used to live here for the old
Python unit suite; that suite is gone, so only environment isolation remains.
"""

from __future__ import annotations

import os
import sys
import tempfile
from pathlib import Path

# Isolate DATA_DIR before any test module imports app helpers so the live
# /data volume is never touched.
_TEST_DATA = Path(tempfile.mkdtemp(prefix="agy_web_test_"))
os.environ["AGY_DATA_DIR"] = str(_TEST_DATA)
os.environ["AGY_WEB_DB_PATH"] = str(_TEST_DATA / "agy_local.db")
os.environ["AGY_WEB_UPLOAD_DIR"] = str(_TEST_DATA / "uploads")
os.environ["AGY_WEB_SDK_DIR"] = str(_TEST_DATA / "sdk_sessions")
os.environ["AGY_LOCAL_CONFIG"] = str(_TEST_DATA / "nonexistent_agy_config.json")
os.environ["IN_DOCKER"] = "0"
os.environ["AGY_HOST_EXEC"] = "0"
# Strip credential/provider vars the host runner may export so tests stay hermetic.
for _var in (
    "AGY_WEB_PASSWORD_HASH", "STRATA_API_KEY", "AGY_WEB_SECRET",
    "LLM_API_KEY", "LLM_PROVIDER", "STRATA_HOST", "STRATA_PORT",
):
    os.environ.pop(_var, None)

# Make the repo root importable so `tests.e2e.mock_model` and `app` resolve.
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))