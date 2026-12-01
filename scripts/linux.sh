#!/bin/sh
# Builds ftsync and freetube-homesync for release in the ftsync-dev container, into dist/linux/.
set -eu
cd "$(dirname "$0")/.."
export MSYS_NO_PATHCONV=1
root=$(pwd -W 2>/dev/null || pwd)
docker build -q -t ftsync-dev -f scripts/dev.Dockerfile scripts >/dev/null
# Its own target volume, like windows.sh: release builds would evict cargo.sh's debug artefacts.
# Stripped: the binaries are handed out as they are.
exec docker run --rm \
  -v "$root:/w" -w /w \
  -v ftsync-registry:/usr/local/cargo/registry \
  -v ftsync-target-linux:/w/target \
  -e CARGO_PROFILE_RELEASE_STRIP=true \
  ftsync-dev sh -c 'set -e
    cargo build --locked --release -p ftsync-client -p ftsync-desktop
    mkdir -p dist/linux
    cp target/release/ftsync target/release/freetube-homesync dist/linux/'
