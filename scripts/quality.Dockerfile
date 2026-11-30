# Quality-gate image (crapper, dryer, mutator) for scripts/quality.sh.
# Build context: the unclebob tools checkout (UNCLEBOB_TOOLS, default ~/tools/unclebob).
FROM rust:1-bookworm
RUN rustup component add clippy rustfmt llvm-tools-preview \
 && cargo install cargo-llvm-cov --locked \
 && apt-get update && apt-get install -y --no-install-recommends python3 python3-venv \
    libgtk-3-dev libxdo-dev libayatana-appindicator3-dev pkg-config \
 && rm -rf /var/lib/apt/lists/* \
 && git config --system --add safe.directory '*'
COPY crapper /opt/tools/crapper
COPY dryer /opt/tools/dryer
COPY mutator /opt/tools/mutator
RUN python3 -m venv /opt/venv \
 && /opt/venv/bin/pip install --no-cache-dir /opt/tools/crapper /opt/tools/dryer /opt/tools/mutator
ENV PATH="/opt/venv/bin:${PATH}"
