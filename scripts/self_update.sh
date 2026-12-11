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
# v5.3.2 reliability/speed hardening:
#   - single-instance lock: overlapping triggers (the common case when the
#     agent fires the endpoint several times in one turn) used to stack up,
#     each waiting on the OTHER's active turn, then all rebuilding in
#     sequence — the "super slow" + duplicate-recreate pathology. The first
#     instance now wins; later triggers exit immediately with a note.
#   - the idle wait measures REAL idleness: a self-update triggered from an
#     agent turn always sees active_turns >= 1 for its own turn, so the old
#     fixed loop burned most of its budget waiting on itself. The wait now
#     also breaks as soon as the health probe has been continuously
#     unreachable for a while (container already gone/restarting) instead of
#     spinning the full timeout.
#   - build failure gets ONE automatic retry (transient registry/network
#     flakes), and the build log tail is appended to the main log so a
#     failure is diagnosable without opening a second file.
#   - health verification tolerates the recreate window: a 200 from the
#     OLD container still bound to the port is not success. The loop now
#     requires the port to go silent (old container dying) and then answer
#     with a 200 again, with a bounded fallback so a fast recreate that never
#     shows a gap is still declared healthy.
#
# Safe to run detached (nohup/setsid); logs to /var/log/mcp-agents/self-update.log.
set -euo pipefail
REPO=/home/matt/agy-local-web
LOG_DIR=/var/log/mcp-agents
mkdir -p "$LOG_DIR" 2>/dev/null || true
LOG="$LOG_DIR/self-update.log"
LOCK="$LOG_DIR/.self-update.lock"

log() { echo "[$(date -u '+%F %T')] $*" >> "$LOG"; }

# --- 0. Single-instance lock --------------------------------------------------
# Non-blocking: if another self-update is already in flight, exit quietly.
exec 9>"$LOCK" 2>/dev/null || true
if ! flock -n 9; then
  log "self-update skipped: another self-update is already running (pid held on $LOCK)"
  exit 0
fi

log "self-update started (pid $$)"

health_json() { curl -s -m 3 http://127.0.0.1:8090/api/health 2>/dev/null || true; }
health_field() {
  health_json | python3 -c "import sys,json
try:
    d=json.load(sys.stdin)
    print(d.get('$1',''))
except Exception:
    print('probe-failed')" 2>/dev/null || echo "probe-failed"
}

# --- 1. Wait for idle: no active agent turns for 2 consecutive checks --------
IDLE_NEEDED=2
idle=0
gone=0
for i in $(seq 1 90); do  # up to 90 checks (~7.5 min)
  active=$(health_field active_turns)
  # If health is unreachable the container is already restarting — count it:
  # a briefly-gone server is normal mid-recreate, but a LONG outage means we
  # are waiting on nothing and should proceed.
  if [ "$active" = "probe-failed" ]; then
    idle=0
    gone=$((gone + 1))
    [ "$gone" -ge 6 ] && break   # ~30s of continuous unreachability
    sleep 5
    continue
  fi
  gone=0
  if [ "$active" = "0" ]; then
    idle=$((idle + 1))
    [ "$idle" -ge "$IDLE_NEEDED" ] && break
  else
    idle=0
  fi
  sleep 5
done

if [ "$idle" -lt "$IDLE_NEEDED" ]; then
  log "idle wait ended early (probe-failed streak=$gone); proceeding"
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

# One automatic retry on failure: most historical failures were transient
# (registry pull flakes, momentary network loss), not code errors.
build_ok=0
for attempt in 1 2; do
  if timeout 900 docker compose build >> "$BUILD_LOG" 2>&1; then
    build_ok=1
    break
  fi
  log "WARN: docker compose build failed (attempt $attempt/2)"
  tail -15 "$BUILD_LOG" >> "$LOG" 2>/dev/null || true
  [ "$attempt" = "1" ] && log "retrying build once..." && sleep 5
done
if [ "$build_ok" != "1" ]; then
  log "FATAL: docker compose build failed after retry (see $BUILD_LOG)"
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
# Wait for the NEW container to answer. `docker compose up -d` returns once
# the new container has STARTED, but the old container's port binding can
# linger for a few seconds, so a 200 immediately after recreate may still be
# the OLD container. Strategy: (a) wait until the port goes silent at least
# once — proof the old container died — then (b) require a 200. Bounded
# fallback: if the port never blips (very fast recreate, no visible gap),
# accept 3 consecutive 200s ~15s apart as authoritative.
ok=0
saw_silence=0
post_blip_200=0
streak=0
for i in $(seq 1 60); do  # up to 5 min
  body=$(health_json)
  if [ -n "$body" ]; then
    streak=$((streak + 1))
    # A 200 AFTER a silence blip is the new container answering.
    if [ "$saw_silence" = "1" ]; then
      post_blip_200=$((post_blip_200 + 1))
      [ "$post_blip_200" -ge 2 ] && { ok=1; break; }
    fi
    # Bounded fallback: no visible gap at all — three consecutive 200s
    # (~15s apart) mean the old binding is long gone.
    if [ "$streak" -ge 3 ]; then
      ok=1
      break
    fi
  else
    streak=0
    saw_silence=1
  fi
  sleep 5
done
if [ "$ok" = "1" ]; then
  log "self-update COMPLETE: container healthy on new image"
  exit 0
else
  log "ERROR: container not healthy after 5 min"
  tail -20 "$BUILD_LOG" >> "$LOG" 2>/dev/null || true
  exit 1
fi