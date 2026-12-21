# Serena code-intelligence sidecar

Persistent Serena MCP server (streamable-HTTP) for symbol-aware navigation
(definitions, references, call sites, diagnostics) over the Rust + Python
codebase. One active project per instance; this instance serves
`agy-local-web` only.

## Run

```bash
docker compose --profile serena up -d serena
# or: docker compose -f docker-compose.yml --profile serena up -d serena
```

The service uses `--network: host` (see the note in the Dockerfile): the
server binds `127.0.0.1:9121` inside its own netns, so a published `-p` port
never matches forwarded traffic. The agent reaches it at
`http://127.0.0.1:9121/mcp` from the host, and the app container reaches it
via `http://host.docker.internal:9121/mcp` (the `serena` MCP registry entry
is seeded only when `AGY_ENABLE_SERENA` is set).

The repo is mounted at `/proj` and auto-activated at startup via
`--project /proj` in the Dockerfile CMD (which also registers it in
`serena_config.yml` in the persistent `serena-home` volume on first run).
`activate_project` only accepts paths that exist inside the container, so
always use `/proj` or the project name `agy-local-web` — never the host
path `/home/matt/agy-local-web`, which does not exist in the container and
returns `ProjectNotFoundError: Existing project names: []`.

Project config lives in `.serena/project.yml` (versioned): `rust` first,
`python` (pyright) second, `ls_workspace_folders: [./src, ./tests]`,
explicit ignores for `target/`, `node_modules/`, `.venv/`, `reports/`,
`data/`, and rust-analyzer `checkOnSave: clippy --all-targets --locked`.

## Measured performance (2026-12-21, this repo)

| Operation | Cold | Warm / steady-state |
|---|---|---|
| `find_symbol` (Rust) | 1.5 s | **100 ms** |
| `find_referencing_symbols` | 10.2 s | **168 ms** |
| `get_symbols_overview` | — | **99 ms** |
| `find_symbol` (Python) | — | **99–230 ms** |
| `get_diagnostics_for_file` (Rust) | 8.2 s | 8.2 s (clippy, not indexing) |
| Steady-state memory | — | 2.2–2.7 GB (rust-analyzer dominant) |

## Probe

```bash
docker exec agy-serena sh /probe.sh        # in-container
SERENA_URL=http://127.0.0.1:9121/mcp sh serena/probe.sh   # from host
```

## Caveats

- Editing tools (`replace_symbol_body`, `rename_symbol`,
  `safe_delete_symbol`) are exposed but untested — prefer the native
  `edit_file`/`create_file` tools for edits; use Serena for navigation.
- `activate_project` requires the MCP `session` argument (Serena 2.1.0).
- Pyright diagnostics need the project's `.venv` mounted to resolve imports;
  without it they report `reportMissingImports` (e.g. `psycopg`).
- `agy-local-win` needs its own instance (different bind port / container).
