# Postgres Migration (Historical — v5.13.0)

> **Superseded:** As of v5.15.0+, `agy-local-web` is **Postgres-only**. The SQLite backend, `src/db/pg_migrate.rs`, `src/db/pg_read.rs`, and `agy-pg-migrate` described below were removed. This document is kept solely as historical reference.

## What shipped (v5.13.0)

- **Postgres replica sync** (`src/db/pg_migrate.rs`): `migrate_sqlite_to_pg`
  creates the Postgres schema (idempotently), copies all 16 app tables
  from the SQLite file (read-only) with `ON CONFLICT (pk) DO UPDATE`, and
  verifies every source primary key is present in Postgres before
  returning. Safe to run repeatedly; a failed table aborts with an error
  and leaves Postgres at its previous state.
- **Boot + periodic sync** (`src/main.rs`): when `AGY_PG_URL` is set, the
  sync runs after `Database::open` and then every 5 minutes
  (`AGY_PG_SYNC_SECS`, min 60) in a background task. Both are
  **non-fatal**: a failure only logs `postgres replica sync failed
  (continuing on SQLite)` and the app keeps serving from SQLite.
- **PG read-serving** (`src/db/pg_read.rs`, v5.13.0): when
  `AGY_PG_READ=1` and `AGY_PG_URL` connects, the read-only library
  methods (`list_personas`, `get_persona`, `list_templates`,
  `list_artifacts`) are served from Postgres with a small client pool;
  any PG error falls back to SQLite. Writes always stay on SQLite.
  Row shaping is shared via the map-based `map_to_*` mappers in
  `src/db/row_map.rs` so both engines produce identical JSON.
- **CLI** (`agy-pg-migrate`): `agy-pg-migrate <sqlite-path> <postgres-url>`
  for manual / one-off syncs; exits non-zero on any failure.
- **Compose** (`docker-compose.yml`): a `postgres:16-alpine` service with
  a `pg_isready` healthcheck; the app sets `AGY_PG_URL` to it and waits
  with `depends_on: condition: service_healthy`. Data persists in the
  `pg-data` volume. To disable, remove the service, `depends_on`,
  `AGY_PG_URL`, and the volume.

## Design decision: SQLite stays primary

SQLite remains the live store. The `Database` layer and all domain
modules are unchanged — no driver-level rewrite, no dual-write, no
risk of serving from a half-migrated schema. Postgres is a **verified
replica** that can be cut over to later (a separate step) once the
replica has been exercised against real traffic.

Why not cut over in this release? The app's DB layer is synchronous
(`rusqlite::Connection` behind a `Mutex`) and called from ~40 sync
methods across 12 modules. Rewriting it to serve from Postgres would
require either an async rewrite of the whole layer or a sync Postgres
driver behind a pool — both are large, risky changes with no way to
validate them without a live database. The replica-first approach
proves the Postgres schema and data path against the real database
while keeping the live app 100% on the proven SQLite path.

## Rollback

Unset `AGY_PG_URL` (or remove it from the environment) and restart —
the app behaves exactly as before. No data is ever deleted from
SQLite by this feature; the source is always opened read-only.

## Cutover (future work)

1. Keep the replica sync running until Postgres matches SQLite on
   every boot for several days.
2. Add a `Database::open_pg` path behind `AGY_PG_URL` serving reads
   from Postgres, with SQLite kept as the write fallback.
3. Only after a soak period, flip writes to Postgres and keep the
   SQLite file as a cold backup.
