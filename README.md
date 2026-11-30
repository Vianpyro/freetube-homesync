# freetube-homesync

Syncs FreeTube's history, playlists, subscriptions (profiles), settings and
search history between devices through a small self-hosted server. Entries are
merged one by one (last write wins, with tombstones), so two devices can be used
at the same time. Users sign in with any OpenID Connect provider.

- `crates/server`: HTTP API + SQLite, shipped as `ghcr.io/vianpyro/freetube-homesync-server`.
- `crates/client`: `ftsync`, which watches FreeTube's data directory and only
  writes to it while FreeTube is closed.
- Design: [docs/superpowers/specs/2026-11-28-freetube-homesync-design.md](docs/superpowers/specs/2026-11-28-freetube-homesync-design.md).

## Client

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
services.freetube-homesync.enable = true;  # `ftsync run` as a user service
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
