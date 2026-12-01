#!/bin/sh
# Cross-compiles ftsync.exe and freetube-homesync.exe in a container, into dist/windows/.
set -eu
cd "$(dirname "$0")/.."
export MSYS_NO_PATHCONV=1
root=$(pwd -W 2>/dev/null || pwd)
docker build -q -t ftsync-win -f scripts/windows.Dockerfile scripts >/dev/null
# Its own target volume: the Linux and Windows builds would otherwise evict each other's artefacts.
# Stripped: the exes are handed out as they are, a third smaller without symbols.
exec docker run --rm \
  -v "$root:/w" -w /w \
  -v ftsync-registry:/usr/local/cargo/registry \
  -v ftsync-target-win:/w/target \
  -e CARGO_PROFILE_RELEASE_STRIP=true \
  ftsync-win sh -c 'set -e
    cargo build --locked --release --target x86_64-pc-windows-gnu -p ftsync-client -p ftsync-desktop
    # The Windows-only tests and example compile nowhere else (the Linux suite never sees them).
    cargo test --target x86_64-pc-windows-gnu -p ftsync-desktop --no-run
    mkdir -p dist/windows
    cp target/x86_64-pc-windows-gnu/release/ftsync.exe \
       target/x86_64-pc-windows-gnu/release/freetube-homesync.exe dist/windows/'
