# freetube-homesync

[![CI](https://github.com/Vianpyro/freetube-homesync/actions/workflows/ci.yml/badge.svg)](https://github.com/Vianpyro/freetube-homesync/actions/workflows/ci.yml)

Syncs FreeTube's history, playlists, subscriptions (profiles), settings and
search history between devices through a small self-hosted server. Entries are
merged one by one (last write wins, with tombstones), so two devices can be used
at the same time. Users sign in with any OpenID Connect provider.

- `crates/server`: HTTP API + SQLite, shipped as `ghcr.io/vianpyro/freetube-homesync-server`.
- `crates/client`: `ftsync`, which watches FreeTube's data directory and only
  writes to it while FreeTube is closed.
- `crates/desktop`: `freetube-homesync`, the same sync behind a tray icon.
- Design: [docs/superpowers/specs/2026-11-28-freetube-homesync-design.md](docs/superpowers/specs/2026-11-28-freetube-homesync-design.md).

## Install

Two programs ship together: `freetube-homesync` is the graphical tray app
(status, "Sync now", sign-in, start at login), and `ftsync` is the command line.
Download them for your OS from the
[latest release](https://github.com/Vianpyro/freetube-homesync/releases/latest)
(`SHA256SUMS` lists the archives' checksums). The apps are not signed.

- **Windows** (`…-windows-x86_64.zip`, with a `README.txt` in French): move both exes to a permanent folder,
  for example `%LOCALAPPDATA%\Programs\freetube-homesync`, *before* the first
  launch: the start-at-login entry remembers the path the app was started from.
  Then launch `freetube-homesync.exe`. SmartScreen may warn about
  an unsigned app: click "More info" then "Run anyway" (« Informations
  complémentaires » then « Exécuter quand même » on a French Windows). On first
  launch the app asks for your server address; if you cancel, use
  « Se connecter… » in the tray menu. Windows 11 may put a new tray icon in the
  overflow area: click ^ next to the clock to find it, and drag it out to keep it
  in view.
- **Linux** (`…-linux-x86_64.tar.gz`, x86_64 with glibc 2.34 or later): put
  `freetube-homesync` and `ftsync` (extract it first: the files are in a
  `freetube-homesync-vX.Y.Z/` folder) on your `PATH`, copy
  `freetube-homesync.desktop` to `~/.local/share/applications/` and
  `freetube-homesync.svg` to `~/.local/share/icons/hicolor/scalable/apps/`.
  It needs GTK 3, an appindicator library (`libayatana-appindicator`) and
  `zenity`.
- **NixOS**: see below.
- **macOS** (`…-macos-universal.zip`, macOS 11 or later, Intel and Apple
  silicon): unzip it and move `FreeTube HomeSync.app` to Applications. On the
  first launch, right-click the app → Open, then Open again: a double-click
  only says it cannot be verified. Since macOS 15, open it once, then click
  "Open Anyway" in System Settings → Privacy & Security. The app lives in the
  menu bar. The command line is
  `/Applications/FreeTube HomeSync.app/Contents/MacOS/ftsync`.

## Command line

```sh
ftsync login https://freetube.example.com   # once per device, opens the browser
ftsync run                                  # keep syncing (or `ftsync sync` once)
ftsync status
```

A device's first sync merges its data with the server's, and the server wins
conflicts: enroll the device whose data you trust first.

### NixOS (Home Manager)

```nix
# flake inputs
freetube-homesync.url = "github:Vianpyro/freetube-homesync";

# Home Manager configuration
imports = [ inputs.freetube-homesync.homeManagerModules.default ];
services.freetube-homesync.enable = true;  # `freetube-homesync` as a user service
```

Tokens are stored in the Secret Service (KWallet, GNOME Keyring).

## Server

Environment: `FTSYNC_ISSUER` and `FTSYNC_CLIENT_ID` (a public OIDC client with
PKCE, redirect `http://127.0.0.1:47821/callback`), optional `FTSYNC_BIND`
(default `0.0.0.0:8080`), `FTSYNC_DB` (default `/data/ftsync.sqlite3`) and
`FTSYNC_REAL_IP_HEADER` behind a reverse proxy.

Every account the issuer authenticates may sync. With a provider anyone can sign
up to, set `FTSYNC_REQUIRED_CLAIM=name=value` (e.g. `groups=freetube`), or the
server is open to everyone.

## Releasing

Releases are automatic after a green CI on `main` (`.github/release.sh`). If the builds of a
release were not dispatched, start them by hand:
`gh workflow run binaries.yml --ref vX.Y.Z` and `gh workflow run image.yml --ref vX.Y.Z`.
