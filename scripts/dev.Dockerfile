# Toolchain image for scripts/cargo.sh: the base image ships neither clippy nor rustfmt;
# the GTK packages are for the desktop crate's tray (tao, tray-icon).
FROM rust:1-bookworm
RUN rustup component add clippy rustfmt \
 && apt-get update && apt-get install -y --no-install-recommends \
    libgtk-3-dev libxdo-dev libayatana-appindicator3-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
