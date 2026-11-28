#!/bin/sh
# Runs cargo in a rust container; never run cargo on the host.
set -eu
cd "$(dirname "$0")/.."
export MSYS_NO_PATHCONV=1
# pwd -W gives the Windows path on Git Bash (Docker Desktop cannot mount /c/...); plain pwd elsewhere.
root=$(pwd -W 2>/dev/null || pwd)
# Cached after the first build; rebuilt only when dev.Dockerfile changes.
docker build -q -t ftsync-dev -f scripts/dev.Dockerfile scripts >/dev/null
exec docker run --rm \
  -v "$root:/w" -w /w \
  -v ftsync-registry:/usr/local/cargo/registry \
  -v ftsync-target:/w/target \
  ftsync-dev cargo "$@"
