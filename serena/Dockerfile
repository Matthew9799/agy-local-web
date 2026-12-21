# Serena + rust-analyzer + pyright, persistent streamable-HTTP sidecar for agy-local-web.
# Build: docker build -t agy-serena:probe -f serena/Dockerfile .
# Run:   docker compose -f docker-compose.yml --profile serena up -d serena
#        (or docker compose --profile serena up -d serena)
# Rust toolchain required: rust-analyzer shells out to cargo/rustc to resolve the workspace.
# pyright installed via npm (node) for Python e2e/helpers. JS frontend is plain JS:
# no TS server needed for this repo.
FROM python:3.12-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    curl ca-certificates git nodejs npm \
    && rm -rf /var/lib/apt/lists/*

# uv (Serena's package manager)
RUN curl -LsSf https://astral.sh/uv/install.sh | sh
ENV PATH="/root/.local/bin:${PATH}"
RUN uv tool install -p 3.12 serena-agent

# rust-analyzer (prebuilt release binary)
RUN curl -LsSf \
    https://github.com/rust-lang/rust-analyzer/releases/latest/download/rust-analyzer-x86_64-unknown-linux-gnu.gz \
    | gunzip > /usr/local/bin/rust-analyzer \
    && chmod +x /usr/local/bin/rust-analyzer \
    && rust-analyzer --version

# Rust toolchain (minimal) for rust-analyzer workspace resolution
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
ENV PATH="/usr/local/cargo/bin:${PATH}"
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path

# pyright language server for Python
RUN npm install -g pyright@1.1.400 && pyright --version

RUN rustc --version && cargo --version && serena --version

ENV PATH="/root/.local/bin:/usr/local/cargo/bin:${PATH}"

# Persistent streamable-HTTP server bound to all interfaces (0.0.0.0) so the
# agy-local-web app container can reach it via host.docker.internal:9121.
# docker-compose uses --network host, so the host still reaches it at
# http://127.0.0.1:9121/mcp as well. (Loopback-only binding broke the app
# container: host.docker.internal resolves to the host gateway, not loopback.)
# Dashboard disabled (headless).
# --project /proj auto-activates the repo (mounted at /proj, see
# docker-compose.yml) and registers it in serena_config.yml on first run;
# without it the server starts with an empty project registry and
# activate_project() fails for host paths like /home/matt/agy-local-web,
# which do not exist inside this container.
CMD ["serena", "start-mcp-server", "--transport", "streamable-http", "--port", "9121", \
     "--host", "0.0.0.0", "--agent-interface", "tools", "--open-web-dashboard", "False", \
     "--project", "/proj"]
