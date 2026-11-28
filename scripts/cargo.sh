#!/bin/sh
# Runs cargo in a rust container; never run cargo on the host.
set -eu
cd "$(dirname "$0")/.."
export MSYS_NO_PATHCONV=1
# pwd -W gives the Windows path on Git Bash (Docker Desktop cannot mount /c/...); plain pwd elsewhere.
root=$(pwd -W 2>/dev/null || pwd)
# ftsync-rustup persists the clippy component (the base image does not ship it).
exec docker run --rm \
  -v "$root:/w" -w /w \
  -v ftsync-registry:/usr/local/cargo/registry \
  -v ftsync-rustup:/usr/local/rustup \
  -v ftsync-target:/w/target \
  rust:1-bookworm sh -c 'rustup component add clippy >/dev/null 2>&1 || true; exec cargo "$@"' cargo "$@"
