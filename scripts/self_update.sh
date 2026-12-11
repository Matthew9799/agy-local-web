#!/usr/bin/env bash
# self_update.sh — resume-safe self-update for the agy-local-web container.
#
# Called at the END of a perf/QoL update turn (the Rust server's
# `POST /api/ops/self-update` handler spawns this script). The turn that triggers it may die from the
# container restart it causes, so this script:
#   1. waits until no agent turn is actively running (grace period),
#   2. rebuilds the Docker image from /home/matt/agy-local-web,
#   3. recreates the container,
#   4. polls /api/health until healthy (or fails after ~5 min).
#
# Safe to run detached (nohup/setsid); logs to /var/log/mcp-agents/self-update.log.
set -euo pipefail
REPO=/home/matt/agy-local-web
LOG_DIR=/var/log/mcp-agents
mkdir -p "$LOG_DIR" 2>/dev/null || true
LOG="$LOG_DIR/self-update.log"

log() { echo "[$(date -u '+%F %T')] $*" >> "$LOG"; }

log "self-update started (pid $$)"

# --- 1. Wait for idle: no active agent turns for 2 consecutive checks --------
IDLE_NEEDED=2
idle=0
for i in $(seq 1 90); do  # up to 90 checks (~7.5 min)
  active=$(curl -s -m 3 http://127.0.0.1:8090/api/health 2>/dev/null | \
           python3 -c 'import sys,json; d=json.load(sys.stdin); print(d.get("active_turns", d.get("running_turns", 0)))' 2>/dev/null || echo "probe-failed")
  # If health is unreachable the container is already restarting — keep waiting
  # for it to come back so we don't rebuild mid-boot.
  if [ "$active" = "probe-failed" ]; then
    idle=0
    sleep 5
    continue
  fi
  if [ "$active" = "0" ]; then
    idle=$((idle + 1))
    [ "$idle" -ge "$IDLE_NEEDED" ] && break
  else
    idle=0
  fi
  sleep 5
done

if [ "$idle" -lt "$IDLE_NEEDED" ]; then
  log "timeout waiting for idle; proceeding anyway"
fi
log "server idle, proceeding with rebuild"

# --- 2. Rebuild -----------------------------------------------------------------
cd "$REPO" || { log "FATAL: repo missing"; exit 1; }
# Pull latest ONLY when explicitly opted in (AGY_SELF_UPDATE_PULL=1).
# Default: rebuild from the repo as-is, never auto-merging remote code into
# the build — an unreviewed push on origin must not become running code here.
if [ "${AGY_SELF_UPDATE_PULL:-0}" = "1" ]; then
  timeout 30 git fetch origin 2>/dev/null && timeout 20 git merge --ff-only origin/main >> "$LOG" 2>&1 || \
    log "WARN: fetch/ff-only merge skipped or failed (continuing with local tree)"
else
  log "auto-merge disabled (set AGY_SELF_UPDATE_PULL=1 to opt in); building local tree"
fi

BUILD_LOG="$LOG_DIR/self-update-build.log"
# Stamp build identity into the tree so it is baked into the image (COPY app
# includes app/static/BUILD_ID) and served by /api/build. Also log it so the
# self-update log itself records which build was deployed.
BUILD_ID_VALUE="$(git -C "$REPO" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)-$(date -u '+%Y%m%d%H%M')"
printf '%s\n' "$BUILD_ID_VALUE" > "$REPO/app/static/BUILD_ID"
log "build_id=$BUILD_ID_VALUE"
if ! timeout 900 docker compose build >> "$BUILD_LOG" 2>&1; then
  log "FATAL: docker compose build failed (see $BUILD_LOG)"
  exit 1
fi
log "build succeeded"

# --- 3. Recreate container ------------------------------------------------------
if ! timeout 120 docker compose up -d >> "$LOG" 2>&1; then
  log "FATAL: docker compose up failed"
  exit 1
fi
log "container recreated"

# --- 4. Health verification -----------------------------------------------------
ok=0
for i in $(seq 1 60); do  # up to 5 min
  code=$(curl -s -m 3 -o /dev/null -w '%{http_code}' http://127.0.0.1:8090/api/health 2>/dev/null || true)
  if [ "$code" = "200" ]; then ok=1; break; fi
  sleep 5
done
if [ "$ok" = "1" ]; then
  log "self-update COMPLETE: container healthy on new image"
  exit 0
else
  log "ERROR: container not healthy after 5 min"
  exit 1
fi
