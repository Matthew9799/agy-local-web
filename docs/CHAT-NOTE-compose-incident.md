# Chat-Only Note: Wrong Compose File Incident (Postgres Migration)

Status: CHAT-ONLY note. Do not commit this file. It records a deployment
mistake so the same error is not repeated. Written 2026-12-20.

## What went wrong

The previous agent enabled Postgres in the portable `docker-compose.yml`
and ran `docker compose up -d` instead of using
`docker-compose.homelab.yml`.

The portable compose sets `cap_drop: [ALL]`, which drops
`CAP_DAC_OVERRIDE`. The container (running as root) then panicked on
startup with `attempt to write a readonly database` when opening the
`matt:matt`-owned `./data/agy_local.db` (mode 644).

The portable compose also omitted the homelab mounts, `.env`,
`AGY_HOST_EXEC=auto`, the `mediaserver_default` network, and the
Watchtower labels.

## Rule going forward

- On this host, the app is deployed with
  `docker compose -f docker-compose.homelab.yml up -d` — never the
  portable `docker-compose.yml` — and never run `docker compose up`
  inside the agy container.
- Any Postgres change goes in `docker-compose.homelab.yml` under the
  service name `agy-postgres` (avoiding a generic `postgres` DNS alias
  on the shared `mediaserver_default` network), with `pg-data` volume,
  `pg_isready` healthcheck, `depends_on`, and
  `AGY_PG_URL=postgres://agy:${AGY_PG_PASSWORD:-agy}@agy-postgres:5432/agy`
  plus `AGY_PG_SYNC_SECS=${AGY_PG_SYNC_SECS:-300}` on `agy-local-web`.

## What was done (fix)

- `docker-compose.homelab.yml`: added the `agy-postgres` service
  (`postgres:16-alpine`, `pg-data` volume, `pg_isready` healthcheck,
  `mediaserver_default` network) and wired `depends_on` + `AGY_PG_URL`
  + `AGY_PG_SYNC_SECS` on `agy-local-web`.
- Redeployed the homelab stack (removed the orphan `agy-postgres`
  container created under the old service name, keeping the `pg-data`
  volume, then `docker compose -f docker-compose.homelab.yml up -d`).
- Verified: `agy-local-web`, `agy-postgres`, `agy-watchtower` healthy;
  `GET http://127.0.0.1:8090/api/health` returned ok; boot sync
  completed in 524ms (tables=16, rows=356). All 16 tables exist in
  `agy-postgres` and match SQLite row counts, except
  `agent_resume_notes` (10 in SQLite vs 9 in Postgres) because
  `recover_orphaned_state()` wrote the interrupted-turn auto-resume
  checkpoint for conversation `5081351f1ddf` right after the boot sync
  finished — the 5-minute periodic sync picks it up.
- Committed and pushed `891b20d` (homelab compose: add `agy-postgres`
  service and `AGY_PG_URL` wiring) to `origin/main`.
