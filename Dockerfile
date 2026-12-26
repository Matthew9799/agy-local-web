# syntax=docker/dockerfile:1

# --- Stage 1: Build stripped release binary -----------------------------------
# v5.3.2 reliability: never let an inherited/empty CARGO_BUILD_JOBS (leaked
# from a CI runner service environment) reach cargo — it panics the build with
# "failed to execute command: No such file or directory". Unset it explicitly.
FROM rust:1-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS builder

# `make` is required by tikv-jemalloc-sys build.rs at compile time.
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
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c

ARG VERSION=5.24.1
LABEL org.opencontainers.image.title="agy-local-web" \
      org.opencontainers.image.description="Memory-efficient Rust self-hosted Antigravity agentic web console for llama.cpp, Ollama, LM Studio, OpenAI-compatible APIs, Strata, and Gemini." \
      org.opencontainers.image.version="${VERSION}"

ENV IN_DOCKER=1 \
    HOST=0.0.0.0 \
    PORT=8090 \
    AGY_DATA_DIR=/data \
    AGY_WEB_UPLOAD_DIR=/data/uploads \
    AGY_DEFAULT_WORKSPACE=/workspace \
    AGY_STATIC_DIR=/opt/agy-local-web/app/static \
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
    && /opt/mcp-venv/bin/pip install --no-cache-dir mcp==1.26.0 httpx==0.28.1 cryptography==46.0.1 \
    && python3 -m venv /opt/plex-venv \
    && /opt/plex-venv/bin/pip install --no-cache-dir 'mcp==1.26.0' plexapi==4.18.0 aiohttp==3.12.15 python-dotenv==1.1.1 requests==2.32.4 \
    && find /opt/mcp-venv /opt/plex-venv -type d -name '__pycache__' -exec rm -rf {} + \
    && apt-get purge -y --auto-remove python3-venv \
    && rm -rf /var/lib/apt/lists/* /root/.cache /tmp/*

COPY --from=docker:cli@sha256:cc8dfc3346c62e18fef4a763004e6a4a09edbe23c2796b5a531bc416fea27439 /usr/local/bin/docker /usr/local/bin/docker
COPY --from=builder /build/target/release/agy-local-web /usr/local/bin/agy-local-web

WORKDIR /opt/agy-local-web

# Vendor frontend assets are committed under app/static/vendor/ with pinned SHA-256
# checksums (VENDOR_CHECKSUMS.sha256) — no CDN dependency at build or runtime.
# Copy the whole static tree FIRST (so the gate validates the exact bytes that
# ship), then verify from inside the vendor dir (sha256sum -c resolves paths
# relative to CWD, not the manifest location); the gate fails the build on a
# missing/tampered vendor file.
COPY app/static ./app/static
RUN cd app/static/vendor && sha256sum -c VENDOR_CHECKSUMS.sha256

RUN mkdir -p /data /workspace /var/log/agy

VOLUME ["/data", "/workspace"]

EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}/api/health" || exit 1

CMD ["/usr/local/bin/agy-local-web"]
