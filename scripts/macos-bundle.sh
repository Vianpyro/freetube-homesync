#!/bin/sh
# Joins the x86_64 and aarch64 release builds into universal binaries, puts them in
# "FreeTube HomeSync.app" and zips it. Runs on macOS, after
# cargo build --release --target x86_64-apple-darwin --target aarch64-apple-darwin.
# Usage: scripts/macos-bundle.sh <version> <out.zip>
set -eu
[ $# -eq 2 ] || { echo "usage: $0 <version> <out.zip>" >&2; exit 2; }
version=$1 out=$2
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
app=$tmp/"FreeTube HomeSync.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/@VERSION@/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
for bin in freetube-homesync ftsync; do
  lipo -create -output "$app/Contents/MacOS/$bin" \
    "$root/target/x86_64-apple-darwin/release/$bin" "$root/target/aarch64-apple-darwin/release/$bin"
  lipo -info "$app/Contents/MacOS/$bin"
  lipo "$app/Contents/MacOS/$bin" -verify_arch x86_64 arm64
done
# Ad-hoc signature, no identity: Apple Silicon refuses to run an unsigned arm64 binary, and a
# bundle whose seal does not match its contents is reported as "damaged" instead of "unverified".
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"
ditto -c -k --keepParent "$app" "$out"
