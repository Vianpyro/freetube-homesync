# Toolchain image for scripts/cargo.sh: the base image ships neither clippy nor rustfmt.
FROM rust:1-bookworm
RUN rustup component add clippy rustfmt
