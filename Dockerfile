FROM python:3.12-slim

LABEL org.opencontainers.image.title="agy-local-web" \
      org.opencontainers.image.description="Self-hosted Antigravity agentic web console for llama.cpp, Ollama, LM Studio, OpenAI-compatible APIs, Strata, and Gemini." \
      org.opencontainers.image.version="4.1.0"

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    IN_DOCKER=1 \
    PORT=8090 \
    AGY_WEB_DB_PATH=/data/agy_local.db \
    AGY_WEB_SDK_DIR=/data/sdk_sessions \
    AGY_WEB_UPLOAD_DIR=/data/uploads \
    AGY_DEFAULT_WORKSPACE=/workspace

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
    && rm -rf /var/lib/apt/lists/*

COPY --from=docker:cli /usr/local/bin/docker /usr/local/bin/docker

WORKDIR /opt/agy-local-web

COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt

COPY app ./app
COPY scripts ./scripts

# Vendor frontend assets locally (zero runtime CDN dependency)
RUN mkdir -p /opt/agy-local-web/app/static/vendor /data /data/uploads /workspace /var/log/agy \
    && curl -fsSL https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/lib/xterm.min.js -o /opt/agy-local-web/app/static/vendor/xterm.min.js \
    && curl -fsSL https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/css/xterm.min.css -o /opt/agy-local-web/app/static/vendor/xterm.min.css \
    && curl -fsSL https://cdn.jsdelivr.net/npm/@xterm/addon-fit@0.10.0/lib/addon-fit.min.js -o /opt/agy-local-web/app/static/vendor/addon-fit.min.js \
    && curl -fsSL https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.10.0/build/highlight.min.js -o /opt/agy-local-web/app/static/vendor/highlight.min.js \
    && curl -fsSL https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.10.0/build/styles/github-dark.min.css -o /opt/agy-local-web/app/static/vendor/highlight-dark.min.css \
    && curl -fsSL https://cdn.jsdelivr.net/npm/mermaid@11.4.1/dist/mermaid.min.js -o /opt/agy-local-web/app/static/vendor/mermaid.min.js

VOLUME ["/data", "/workspace"]

EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}/api/health" || exit 1

CMD ["sh", "-c", "exec uvicorn app.main:app --host 0.0.0.0 --port ${PORT:-8090} --proxy-headers --forwarded-allow-ips '*'"]
