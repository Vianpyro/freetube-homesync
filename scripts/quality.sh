#!/bin/sh
# Runs a quality-gate tool in a container: scripts/quality.sh <package dir> <crapper|dryer|mutator> [args...]
# e.g. scripts/quality.sh crates/core crapper --changed --threshold 10
set -eu
cd "$(dirname "$0")/.."
export MSYS_NO_PATHCONV=1
root=$(pwd -W 2>/dev/null || pwd)
pkg=$1; shift
tools=$(cd "${UNCLEBOB_TOOLS:-$HOME/tools/unclebob}" && (pwd -W 2>/dev/null || pwd))
docker build -q -t ftsync-quality -f scripts/quality.Dockerfile "$tools" >/dev/null
exec docker run --rm \
  -v "$root:/w" -w "/w/$pkg" \
  -v ftsync-registry:/usr/local/cargo/registry \
  -v ftsync-target:/w/target \
  -e CARGO_TARGET_DIR=/w/target \
  ftsync-quality "$@"
