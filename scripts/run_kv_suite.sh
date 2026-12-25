#!/usr/bin/env bash
# Run the KV-Prefix Invariance Test Suite in parallel (Mock llama.cpp KV simulator)
# or against a dedicated real testing llama-server (`--live <base_url> [model]`).
#
# Usage:
#   ./scripts/run_kv_suite.sh
#   ./scripts/run_kv_suite.sh --live http://127.0.0.1:1234/v1 my-test-model
#   AGY_KV_TEST_LLAMA_API_KEY=... ./scripts/run_kv_suite.sh --live http://host:1234/v1 auto
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

MODE="mock"
LIVE_URL=""
LIVE_MODEL="${AGY_KV_TEST_LLAMA_MODEL:-auto}"

if [[ "${1:-}" == "--live" ]]; then
  MODE="live"
  LIVE_URL="${2:-${AGY_KV_TEST_LLAMA_URL:-}}"
  LIVE_MODEL="${3:-$LIVE_MODEL}"
  if [[ -z "$LIVE_URL" ]]; then
    echo "error: --live requires a llama-server base URL (e.g. http://127.0.0.1:1234/v1)" >&2
    exit 2
  fi
fi

# Start ephemeral tmpfs Postgres if AGY_PG_TEST_URL is not already provided.
PG_CONTAINER=""
cleanup() {
  if [[ -n "$PG_CONTAINER" ]]; then
    docker rm -f "$PG_CONTAINER" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

if [[ -z "${AGY_PG_TEST_URL:-}" ]]; then
  PG_CONTAINER="agy-kv-suite-pg-$$"
  docker run -d --rm --name "$PG_CONTAINER" \
    -e POSTGRES_USER=agy \
    -e POSTGRES_PASSWORD=agytest \
    -e POSTGRES_DB=agy \
    --tmpfs /var/lib/postgresql/data \
    -p "127.0.0.1:0:5432" \
    postgres:16-alpine \
    postgres -c max_connections=300 >/dev/null
  PG_PORT="$(docker port "$PG_CONTAINER" 5432/tcp | head -n 1 | awk -F: '{print $NF}')"
  for _ in $(seq 1 30); do
    docker exec "$PG_CONTAINER" pg_isready -U agy -d agy >/dev/null 2>&1 && break
    sleep 0.3
  done
  export AGY_PG_TEST_URL="postgres://agy:agytest@127.0.0.1:${PG_PORT}/agy"
  export AGY_PG_URL="$AGY_PG_TEST_URL"
  export AGY_PG_POOL_SIZE=2
fi

if [[ "$MODE" == "mock" ]]; then
  echo "==> Running 16 parallel KV-Prefix Invariance tests (Mock llama.cpp KV Simulator)"
  if command -v cargo-nextest >/dev/null 2>&1; then
    cargo nextest run --locked --test test_kv_prefix_invariance
  else
    cargo test --locked --test test_kv_prefix_invariance -- --test-threads=1
  fi
else
  echo "==> Running Live KV-Prefix Invariance matrix against $LIVE_URL (model=$LIVE_MODEL)"
  export AGY_KV_TEST_LLAMA_URL="$LIVE_URL"
  export AGY_KV_TEST_LLAMA_MODEL="$LIVE_MODEL"
  cargo test --locked --test test_kv_prefix_invariance kv_live_real_llama_server_full_matrix -- --ignored --nocapture
fi
