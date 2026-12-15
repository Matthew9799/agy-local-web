# syntax=docker/dockerfile:1

# --- Stage 1: Build stripped release binary -----------------------------------
# v5.3.2 reliability: never let an inherited/empty CARGO_BUILD_JOBS (leaked
# from a CI runner service environment) reach cargo — it panics the build with
# "failed to execute command: No such file or directory". Unset it explicitly.
FROM rust:1-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends make \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# v5.3.2 reliability: an inherited/empty CARGO_BUILD_JOBS (leaked from a CI
# runner service environment) makes cargo abort with "could not parse ``" or
# panic with "failed to execute command". Unset it before every cargo call.
#
# v5.3.2 speed: BuildKit cache mounts keep the cargo registry + compiled
# dependency artifacts across builds even when the layer cache is pruned
# (`docker builder prune`), a daemon restart happens, or the tree is rebuilt
# from a fresh checkout. Warm cache turns a ~47s cold dependency compile into
# a ~10s link-only rebuild. The target dir lives OUTSIDE /build/target so the
# `COPY --from=builder /build/target/release/...` export still sees the real
# artifact, and the mounts never leak into the final image.
COPY Cargo.toml Cargo.lock ./
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/target-cache \
    sh -c 'unset CARGO_BUILD_JOBS; mkdir -p src app/static \
    && printf "pub fn _stub() {}\n" > src/lib.rs \
    && printf "fn main() {}\n" > src/main.rs \
    && CARGO_TARGET_DIR=/target-cache cargo build --release --locked \
    && rm -rf src'

# Copy actual Rust sources + frontend assets and compile release binary
COPY src ./src
COPY app/static ./app/static
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/target-cache \
    sh -c 'unset CARGO_BUILD_JOBS; touch src/lib.rs src/main.rs \
    && CARGO_TARGET_DIR=/target-cache cargo build --release --locked \
    && strip /target-cache/release/agy-local-web \
    && mkdir -p /build/target/release \
    && cp /target-cache/release/agy-local-web /build/target/release/agy-local-web'

# --- Stage 2: Minimal Debian Bookworm runtime ---------------------------------
FROM debian:bookworm-slim

LABEL org.opencontainers.image.title="agy-local-web" \
      org.opencontainers.image.description="Memory-efficient Rust self-hosted Antigravity agentic web console for llama.cpp, Ollama, LM Studio, OpenAI-compatible APIs, Strata, and Gemini." \
      org.opencontainers.image.version="5.5.8"

ENV IN_DOCKER=1 \
    HOST=0.0.0.0 \
    PORT=8090 \
    AGY_WEB_DB_PATH=/data/agy_local.db \
    AGY_WEB_UPLOAD_DIR=/data/uploads \
    AGY_DEFAULT_WORKSPACE=/workspace \
    AGY_STATIC_DIR=/opt/agy-local-web/app/static \
    MALLOC_ARENA_MAX=2 \
    MALLOC_CONF="dirty_decay_ms:500,muzzy_decay_ms:0,narenas:1" \
    _RJEM_MALLOC_CONF="background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000" \
    PATH="/opt/mcp-venv/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    git \
    jq \
    ripgrep \
    wakeonlan \
    procps \
    iputils-ping \
    fail2ban \
    python3 \
    python3-venv \
    nodejs \
    && python3 -m venv /opt/mcp-venv \
    && /opt/mcp-venv/bin/pip install --no-cache-dir mcp httpx cryptography \
    && python3 -m venv /opt/plex-venv \
    && /opt/plex-venv/bin/pip install --no-cache-dir 'mcp==1.26.0' plexapi==4.18.0 aiohttp python-dotenv requests \
    && find /opt/mcp-venv /opt/plex-venv -type d -name '__pycache__' -exec rm -rf {} + \
    && apt-get purge -y --auto-remove python3-venv \
    && rm -rf /var/lib/apt/lists/* /root/.cache /tmp/*

COPY --from=docker:cli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=builder /build/target/release/agy-local-web /usr/local/bin/agy-local-web

WORKDIR /opt/agy-local-web
COPY app/static ./app/static
COPY scripts ./scripts

# Vendor frontend assets locally (zero runtime CDN dependency)
RUN mkdir -p /opt/agy-local-web/app/static/vendor /data /data/uploads /workspace /var/log/agy \
    && curl -fsSL https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/lib/xterm.min.js -o /opt/agy-local-web/app/static/vendor/xterm.min.js \
    && curl -fsSL https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/css/xterm.min.css -o /opt/agy-local-web/app/static/vendor/xterm.min.css \
    && curl -fsSL https://cdn.jsdelivr.net/npm/@xterm/addon-fit@0.10.0/lib/addon-fit.min.js -o /opt/agy-local-web/app/static/vendor/addon-fit.min.js \
    && curl -fsSL https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.10.0/build/highlight.min.js -o /opt/agy-local-web/app/static/vendor/highlight.min.js \
    && curl -fsSL https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.10.0/build/styles/github-dark.min.css -o /opt/agy-local-web/app/static/vendor/highlight-dark.min.css \
    && curl -fsSL https://cdn.jsdelivr.net/npm/mermaid@11.4.1/dist/mermaid.min.js -o /opt/agy-local-web/app/static/vendor/mermaid.min.js \
    && curl -fsSL https://cdn.jsdelivr.net/npm/chart.js@4.4.7/dist/chart.umd.min.js -o /opt/agy-local-web/app/static/vendor/chart.umd.min.js

VOLUME ["/data", "/workspace"]

EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}/api/health" || exit 1

CMD ["/usr/local/bin/agy-local-web"]
