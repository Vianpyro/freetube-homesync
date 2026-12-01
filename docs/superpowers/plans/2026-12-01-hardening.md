# freetube-homesync — Plan 5: hardening (what was set aside)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** close the points the reviews of plans 2a, 2b and 3 set aside:
- the client never restamps a value that it wrote itself;
- FreeTube backups survive several syncs in a row;
- the Windows app has a manifest;
- a few build and desktop details.

**Architecture:** the changes stay local to the modules concerned (`engine.rs`, `datadir.rs`, `health.rs`, `crates/desktop`, `scripts/`), each covered by its own tests. Nothing changes in the API or the on-disk format, except the new marker file of Task 5.

**Tech Stack:** Rust (existing code), `embed-resource` (Windows manifest, build-dependency of `ftsync-desktop`), the existing Docker scripts.

**Spec:** `docs/superpowers/specs/2026-11-28-freetube-homesync-design.md` (« Écriture sûre », « Garde-fou anti-suppression-fantôme », « Exigences pour le client »).

Branch `fix/hardening` from `main`, one PR, merged at the end. Release-wise this gives a `fix` bump (v0.1.1) through the existing pipeline.

## Global Constraints

- CLI and on-disk state are compatible: an existing `state.json` keeps loading, and no field is renamed.
- Rust runs in Docker (`scripts/cargo.sh`, `scripts/windows.sh`). Each logic change gets its test first (TDD). `crapper` stays under 10 on the functions you touch.
- Commits: Conventional Commits with a lowercase or acronym-led description, no AI attribution.

## Review Focus

1. **A crash between writing the files and saving the state:** the next cycle, even with FreeTube running, must not push again the values the client just wrote (Task 1).
2. **Five syncs in a row:** at least one backup older than one day is still there (Task 2).
3. **A real edit followed by a return to the written value:** it is an edit, and it gets sent (Task 1).

---

### Task 1: Save `written` before writing, and drop it on a real edit

**Files:** `crates/client/src/engine.rs`, tests in `crates/client/tests/engine.rs`.

- [ ] **Step 1:** test `crash_after_write_does_not_restamp_the_written_values`, with a `DataDir` and `Store` in a temp dir:
  - an apply fails right after `write_all`, before the state is saved (simulate it with a `DataDir` that returns its write and then makes the next `store.save` fail, or with a hook on the engine);
  - then an `observe` runs with FreeTube **running**;
  - expected: nothing goes into the outbox for the written keys.
- [ ] **Step 2:** test `real_edit_drops_the_written_mark`. Key `k` was written as V1 (`written[k] = V1`). The user edits `k` to V2 (sent), then comes back to V1. Expected: V1 is sent as an edit.
- [ ] **Step 3:** implement, in `write()`:
  - `state.written = changes` and `self.store.save(state, base)` **before** `write_all` (a crash then leaves the mark);
  - after a committed write, `written.clear()` as today;
  - in `detect`, every key detected as a real edit (`d` after `split_written`) is removed from `state.written`.
- [ ] **Step 4:** `scripts/cargo.sh test -p ftsync-client`, then crapper on `engine.rs`. Commit `fix(client): never restamp a value the client wrote itself`.

### Task 2: Backups spaced out in time and durable

**Files:** `crates/client/src/datadir.rs` (tests in the same file).

- [ ] **Step 1:** pure test of `fn kept(stamps: &[u128], now: u128) -> Vec<u128>`. It keeps the 3 newest, plus the newest one older than 24 h, plus the newest one older than 7 days: at most 5, no duplicates. Cases:
  - 10 backups made one minute apart: the 3 newest;
  - with one 2 days old and one 10 days old: those two as well;
  - with none older than 24 h: only the 3.
- [ ] **Step 2:** `backup()` deletes whatever `kept` leaves out, instead of the oldest beyond 5. The backup copy is `sync_all`-ed. On Unix, after the `rename` in `write_one`, the parent directory is `sync_all`-ed (`File::open(dir)?.sync_all()`, `#[cfg(unix)]`).
- [ ] **Step 3:** the existing `keeps_only_five_backups` test is rewritten to match the new rule. Commit `fix(client): keep an older FreeTube backup and make backups durable`.

### Task 3: Small build and server fixes

- `crates/server/src/health.rs`: `.no_proxy()` on the probe's reqwest client, so that an `HTTP(S)_PROXY` in the container never intercepts `127.0.0.1`. Test: none needed, since the existing `health` test covers the call.
- `scripts/linux.sh` and `scripts/windows.sh`: `--locked` on `cargo build`.
- `scripts/macos-bundle.sh`: `trap 'rm -rf "$tmp"' EXIT` on its `mktemp -d`.
- `.github/workflows/ci.yml` (`nix` job): `nix build --no-link`.
- [ ] Verify with shellcheck, actionlint, `scripts/cargo.sh test -p ftsync-server` and `scripts/windows.sh`. Commit `fix: proxy-proof healthcheck and locked release builds`.

### Task 4: Windows manifest (themed controls, DPI)

**Files:** `crates/desktop/build.rs` (new), `crates/desktop/freetube-homesync.manifest` (new), `crates/desktop/Cargo.toml` (`[build-dependencies] embed-resource`), plus `scripts/windows.Dockerfile` if `x86_64-w64-mingw32-windres` is missing.

- The manifest contains:
  - `Microsoft.Windows.Common-Controls` 6.0.0.0;
  - `dpiAware` true/pm;
  - `dpiAwareness` PerMonitorV2;
  - `activeCodePage` UTF-8;
  - `supportedOS` for Windows 10/11.
- `build.rs` embeds it **only** when `CARGO_CFG_TARGET_OS == "windows"`.
- [ ] Verify that `scripts/windows.sh` builds, that the manifest is present in the exe (`x86_64-w64-mingw32-objdump -p` or `strings` on `RT_MANIFEST`), and that the Linux build is unchanged. Commit `feat(desktop): Windows manifest for themed controls and DPI awareness`.

### Task 5: Desktop details

**Files:** `crates/desktop/src/view.rs`, `crates/desktop/src/main.rs`, `crates/desktop/src/session.rs`.

- **State read without the base:** `snapshot` deserialises only `{blocked, held, push_refused}` from `state.json` (a local `#[derive(Deserialize)]` struct; serde ignores the other fields, so `base` is never allocated). Test: the snapshot of a state with a large base gives the same values as today.
- **A single warning per streak** when the state is unreadable (`notice_once`, already in `sync.rs`). Test: two unreadable reads in a row produce one warning; a readable read in between resets the streak.
- **Session start on the first launch of the app**, even for a device already enrolled through the CLI: a `<state>/desktop.started` marker. If it is absent and the start is not managed, register the session start, then create the marker. A pure test: `fn should_register(marker_exists: bool, managed: bool) -> bool`.
- [ ] Verify with `scripts/cargo.sh test -p ftsync-desktop`, clippy, and `scripts/windows.sh`. Commit `fix(desktop): lighter state read, one warning per streak, start at login on first launch`.

### Task 6: PR and release

- [ ] Open the PR `fix/hardening`, then merge it once CI, Binaries and the PR title check are green.
- [ ] Check that the pipeline publishes `v0.1.1`, with the 3 archives attached and the release marked « latest » after the upload.
- [ ] VHome: pin `:v0.1.1`. PR and merge are allowed.
