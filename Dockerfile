# syntax=docker/dockerfile:1

# --- Stage 1: Build stripped release binary -----------------------------------
FROM rust:1-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends make \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Cache cargo dependency compilation independently of application source edits
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src app/static \
    && printf 'pub fn _stub() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

# Copy actual Rust sources + frontend assets and compile release binary
COPY src ./src
COPY app/static ./app/static
RUN touch src/lib.rs src/main.rs \
    && cargo build --release --locked \
    && strip target/release/agy-local-web

# --- Stage 2: Minimal Debian Bookworm runtime ---------------------------------
FROM debian:bookworm-slim

LABEL org.opencontainers.image.title="agy-local-web" \
      org.opencontainers.image.description="Memory-efficient Rust self-hosted Antigravity agentic web console for llama.cpp, Ollama, LM Studio, OpenAI-compatible APIs, Strata, and Gemini." \
      org.opencontainers.image.version="5.0.0"

ENV IN_DOCKER=1 \
    PORT=8090 \
    AGY_WEB_DB_PATH=/data/agy_local.db \
    AGY_WEB_UPLOAD_DIR=/data/uploads \
    AGY_DEFAULT_WORKSPACE=/workspace \
    AGY_STATIC_DIR=/opt/agy-local-web/app/static \
    MALLOC_ARENA_MAX=2 \
    MALLOC_CONF="dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2" \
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
    && python3 -m venv /opt/mcp-venv \
    && /opt/mcp-venv/bin/pip install --no-cache-dir mcp httpx cryptography \
    && find /opt/mcp-venv -type d -name '__pycache__' -exec rm -rf {} + \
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
    && curl -fsSL --retry 2 -o /dev/null https://cdn.jsdelivr.net || true

VOLUME ["/data", "/workspace"]

EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}/api/health" || exit 1

CMD ["/usr/local/bin/agy-local-web"]
