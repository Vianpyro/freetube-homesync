# freetube-homesync — Plan 3: CI, releases and binaries for every OS

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** every pull request and every push to `main` goes through a CI that gates the merge. After a green CI on `main`, the version is bumped from the Conventional Commits, a GitHub release is created, and binaries are attached to it for Windows, Linux and macOS (universal, x86_64 + aarch64). The server image is tagged `vX.Y.Z`, and the desktop app's "new version" notice starts working. The Windows address prompt stops depending on VBScript.

**Architecture:** modelled on `Vianpyro/pals` (`.github/workflows/{ci,release}.yml`, `.github/release.sh`, `tests/release/check.sh`, `.githooks/commit-msg`, one `gate` job). CI reuses the local scripts (`scripts/cargo.sh`, `scripts/windows.sh`) on Linux runners, so it runs exactly what the developer runs. macOS is built natively on a single `macos-latest` runner, with no container since there is no macOS image: both targets are compiled there, then joined with `lipo`, because GitHub is retiring its Intel macOS runners. A `binaries.yml` workflow, dispatched by `release.sh` on the tag (a tag pushed with `GITHUB_TOKEN` triggers no workflow), builds and uploads the artefacts.

**Tech Stack:** GitHub Actions (actions pinned by SHA, `step-security/harden-runner`), shellcheck, actionlint, zizmor, gitleaks (Docker), `gh` CLI, `windows-sys` (native Win32 dialog), the existing Docker scripts, `nixos/nix` (flake check).

**Spec:** `docs/superpowers/specs/2026-11-28-freetube-homesync-design.md`, sections « Décisions » (CI et releases sur le modèle de `Vianpyro/pals`), « Versions et mises à jour » and « Retours de l'application de bureau (plan 2b) ».

Repo `freetube-homesync`, branch `feat/ci-releases` from `main`. Commit, push and PR merge are allowed, with no AI attribution.

## Global Constraints

- Actions pinned by full SHA with a `# vX.Y.Z` comment, `harden-runner` first in every job, `permissions: {}` at the top of each workflow, and the smallest `permissions` per job. Same SHAs as `image.yml` for the actions already in use (harden-runner `1d88384…` v2.22.4, checkout `3d3c42e…` v7.0.1). Every new action is pinned the same way. `persist-credentials: false` everywhere, except in the release job, which pushes.
- Workflows are checked by actionlint and zizmor, and shell scripts by shellcheck, all in CI.
- A single version for the workspace: `[workspace.package] version = "X.Y.Z"` in the root `Cargo.toml`, and `version.workspace = true` in every crate. The tag is `vX.Y.Z`. The desktop app's update notice compares against `CARGO_PKG_VERSION`, which is that version.
- Bump rule, verbatim from pals: Conventional Commits → SemVer. Before 1.0.0 a breaking change bumps the minor, while `feat` and `fix`/`perf` bump the patch. From 1.0.0 on, `feat` bumps the minor. A version raised by hand is kept. 1.0.0 is set by hand. The first release, with no tag yet, is the current version from `Cargo.toml`.
- Commit messages: Conventional Commits, lowercase description, no trailing period (the pals `commit-msg` hook, checked in CI). No AI attribution.
- Tests run in containers: CI calls `scripts/cargo.sh` (Docker image `ftsync-dev`), never a bare `cargo` on the runner. The macOS exception is native builds only, with no tests: the tests already run on Linux.
- Release artefacts, attached to the release `vX.Y.Z`:
  - `freetube-homesync-vX.Y.Z-windows-x86_64.zip`: `freetube-homesync.exe`, `ftsync.exe`, `README.txt`;
  - `freetube-homesync-vX.Y.Z-linux-x86_64.tar.gz`: `ftsync`, `freetube-homesync`, `freetube-homesync.desktop`, `freetube-homesync.svg`;
  - `freetube-homesync-vX.Y.Z-macos-universal.zip`: `FreeTube HomeSync.app` (universal binaries x86_64 + aarch64 joined with `lipo`, with `ftsync` in `Contents/MacOS/`);
  - `SHA256SUMS`.
- No signing and no notarisation (non-goal of the spec). The README documents the SmartScreen and Gatekeeper workarounds.
- The server image keeps its current tags (`main`, `sha-…`) and gains `vX.Y.Z` when `image.yml` is dispatched on the tag.

## Review Focus

1. **A broken release on `main`:** if the bump push fails because `main` moved, the next run takes over and nothing is half-released (no tag without a bump commit). This is tested in dry run in Task 1.
2. **A pull request from a fork:** no secret and a read-only token. No job may need more, and `release.yml` only runs for a `push` to `main`, never for a PR's CI (Task 3, with zizmor).
3. **The Windows address prompt** (native Win32): an empty field is not masked, Esc and Cancel return `None`, a long URL fits, and accented text displays correctly (UTF-16). The test is a Wine smoke in Task 5, plus a check on real Windows in Task 6.
4. **An unsigned macOS app:** without `LSUIElement` the app would show a Dock icon, and Gatekeeper refuses the quarantined app. The README gives "right-click → Open" (Task 4).
5. **The flaky log-capture test:** a red CI for no reason teaches people to ignore it. It moves into its own test binary (Task 2), and the suite must pass 5 runs in a row.

---

### Task 1: Single version, commit hook and `release.sh` (dry run)

**Files:**
- Modify: `Cargo.toml` (`[workspace.package] version = "0.1.0"`), `crates/*/Cargo.toml` (`version.workspace = true`), `Cargo.lock` (via `scripts/cargo.sh update --workspace`)
- Create: `.githooks/commit-msg`, `.github/release.sh`, `tests/release/check.sh`, copied from pals and adapted:
  - `release.sh`: the `version` sed and the read target the line inside `[workspace.package]` of the root `Cargo.toml` (the only `^version = "…"$` line there); `cargo update --workspace` goes through `scripts/cargo.sh`; after `gh release create`, run `gh workflow run binaries.yml --ref "v$version"` and `gh workflow run image.yml --ref "v$version"`.
  - `check.sh`: the pals cases, verbatim.

**Interfaces:**
- Produces: `.github/release.sh` (env `DRY_RUN=1` prints `+ <command>`), `tests/release/check.sh` (exit 0 and `release: ok`), `.githooks/commit-msg <file>` (exit ≠ 0 on an invalid message).

- [ ] **Step 1:** copy `tests/release/check.sh` and run it before the scripts exist. Expected: FAIL (missing hook or script).
- [ ] **Step 2:** add the hook and `release.sh`, then make the version a workspace version.
- [ ] **Step 3:** run `bash tests/release/check.sh` (Git Bash), then `shellcheck` in Docker (`koalaman/shellcheck:stable`) on the three scripts, then `scripts/cargo.sh test --workspace`. Expected: `release: ok`, shellcheck clean, all tests pass.
- [ ] **Step 4:** commit `build: single workspace version and the release script`.

### Task 2: CI workflow and the flaky test

**Files:**
- Create: `.github/workflows/ci.yml`, with these jobs:
  - `lint`: shellcheck on every `git ls-files '*.sh' '.githooks/*'`; the commit messages of the range through `.githooks/commit-msg`; gitleaks on the range; `bash tests/release/check.sh`; actionlint; zizmor. Same images and SHAs as pals.
  - `rust`: `scripts/cargo.sh fmt --all -- --check`, then `scripts/cargo.sh clippy --workspace --all-targets -- -D warnings`, then `scripts/cargo.sh test --workspace`.
  - `windows`: `scripts/windows.sh` (proves the cross-compilation).
  - `nix`: `nix flake check` and `nix build .#default` in `nixos/nix`.
  - `gate`: `needs` all the others, `if: always()`, fails if any of them failed or was cancelled.
- Modify: `crates/client/tests/auth.rs`. Move `refused_token_request_logs_only_the_oauth_error_code` and its `Logs` helper into `crates/client/tests/auth_logs.rs`, its own test binary: the global tracing callsite cache is shared by the tests that run in parallel in the same binary.
- Modify: `README.md`, with a CI badge at the top.

- [ ] **Step 1:** move the test, then run `scripts/cargo.sh test -p ftsync-client` 5 times in a row (a shell loop). Expected: 5/5 green.
- [ ] **Step 2:** write `ci.yml`, then run actionlint and zizmor locally in Docker. Expected: both clean.
- [ ] **Step 3:** push the branch and open the PR. Expected: every job green on the PR, `gate` included.
- [ ] **Step 4:** commit `ci: lint, test, cross-compile and nix check every change` and `test(client): isolate the log capture test in its own binary`.

### Task 3: Release workflow and the version tag on the image

**Files:**
- Create: `.github/workflows/release.yml`, verbatim from pals:
  - trigger `workflow_run` on `CI`, `completed`, `main`;
  - `if: conclusion == 'success' && event == 'push'`;
  - `permissions: contents: write, actions: write`;
  - checkout of `head_sha` with `fetch-depth: 0`;
  - `bash .github/release.sh` with `GH_TOKEN`.
- Modify: `.github/workflows/image.yml`:
  - keep `push: main`;
  - drop `push: tags`, since a tag pushed by the bot triggers nothing;
  - `workflow_dispatch` builds the requested ref;
  - `type=semver` reads the version from the ref name when it is a `v*` tag.

  Check against docker/metadata-action v6 that `semver` works on a dispatch on a tag; otherwise add `type=raw,value=${{ github.ref_name }},enable=${{ startsWith(github.ref, 'refs/tags/v') }}`.

- [ ] **Step 1:** `DRY_RUN=1 bash .github/release.sh` on the branch. Expected: no tag yet, so it prints `+ gh release create v0.1.0 …` followed by the two `gh workflow run` commands.
- [ ] **Step 2:** actionlint and zizmor clean. The `workflow_run` trigger gets the same `zizmor: ignore[dangerous-triggers]` comment and justification as pals.
- [ ] **Step 3:** commit `ci: release after a green main and tag the server image`.

### Task 4: Binaries for every OS (`binaries.yml`)

**Files:**
- Create:
  - `.github/workflows/binaries.yml`: `workflow_dispatch`, plus `workflow_call` if it helps. The jobs below run on the dispatched tag, and `upload` attaches every artefact to the release `${{ github.ref_name }}` with `gh release upload --clobber`, then `SHA256SUMS` (`permissions: contents: write` only for this job).

    | Job | Runner | Build | Package |
    |---|---|---|---|
    | `linux` | `ubuntu-latest` | `scripts/cargo.sh build --release -p ftsync-client -p ftsync-desktop` | `.tar.gz` |
    | `windows` | `ubuntu-latest` | `scripts/windows.sh` | `.zip` with `README.txt` |
    | `macos` | `macos-latest` | `rustup target add x86_64-apple-darwin aarch64-apple-darwin`, native `cargo build --release` for both targets, then `lipo -create` | universal `.app` via `scripts/macos-bundle.sh` |

  - `packaging/macos/Info.plist`: `CFBundleIdentifier` `io.github.vianpyro.freetube-homesync`, `CFBundleName` `FreeTube HomeSync`, `CFBundleExecutable` `freetube-homesync`, `CFBundleShortVersionString` substituted by the script, `LSUIElement` true, `LSMinimumSystemVersion` 11.0.
  - `scripts/macos-bundle.sh <version> <out.zip>`: joins the two targets with `lipo -create` into universal binaries, then builds `FreeTube HomeSync.app/Contents/{Info.plist,MacOS/freetube-homesync,MacOS/ftsync,Resources/}` and zips it with `ditto -c -k --keepParent`.
  - `packaging/windows/README.txt`: install to `%LOCALAPPDATA%\Programs\freetube-homesync`, then SmartScreen « Informations complémentaires → Exécuter quand même ». French, UTF-8 with BOM so that Notepad shows the accents.
- Modify: `README.md`. Each OS links to the latest release; macOS: move the `.app` to Applications, then right-click → Open on first launch (unsigned app).

- [ ] **Step 1:** shellcheck the bundle script; actionlint and zizmor `binaries.yml`.
- [ ] **Step 2:** run the workflow by hand on the PR branch (`gh workflow run binaries.yml --ref feat/ci-releases`) with a `dry_run` input that builds and packages but uploads nothing. Expected: all 3 jobs green, and the 3 artefacts visible as workflow artifacts (`actions/upload-artifact`, pinned).
- [ ] **Step 3:** commit `ci: build and attach the binaries of every OS to the release`.

### Task 5: Native Windows address prompt (no more VBScript)

**Files:**
- Create: `crates/desktop/src/dialog_win.rs` (`#[cfg(windows)]`), with `pub fn input(title: &str, message: &str, default: &str) -> Option<String>`. It builds an in-memory `DLGTEMPLATE` (static text, edit control pre-filled and selected, OK, Cancel), shows it with `DialogBoxIndirectParamW`, encodes everything as UTF-16, and takes `WM_INITDIALOG` / `IDOK` / `IDCANCEL`. Esc maps to Cancel, which returns `None`. Use `windows-sys` (features `Win32_UI_WindowsAndMessaging`, `Win32_Foundation`, `Win32_System_LibraryLoader`, `Win32_Graphics_Gdi` as needed), as a `[target.'cfg(windows)'.dependencies]`.
- Modify: `crates/desktop/src/dialog.rs`. On Windows, `input` delegates to `dialog_win::input` (still under the `DIALOG` mutex). The text needs no tinyfiledialogs sanitising here, since there is no shell or VBS, but keeps the newline handling. Remove the `vbscript.dll` check and its message in `main.rs`.
- Test: a pure layout helper (`fn template(title, message, default) -> Vec<u16>`), unit-tested for alignment and for the presence of the UTF-16 strings, `#[cfg(windows)]`, run in the Windows cross build (`cargo test --target x86_64-pc-windows-gnu --no-run`) and under Wine.

- [ ] **Step 1:** write the `template` test, then cross-compile the tests with `--no-run` and run them under Wine in the `ftsync-win` image (add `wine64` there if missing). Expected: FAIL first, then PASS.
- [ ] **Step 2:** smoke under Wine: show the dialog, confirm it appears, and check that Cancel returns `None` (a small `examples/ask.rs`, not shipped).
- [ ] **Step 3:** `scripts/windows.sh`, `scripts/cargo.sh clippy --workspace --all-targets -- -D warnings`, `scripts/cargo.sh test --workspace`.
- [ ] **Step 4:** commit `feat(desktop): native Windows address prompt without VBScript`.

### Task 6: First release and rollout

- [ ] **Step 1:** merge the PR (merge commit). Expected: CI green on `main`, then `Release` creates `v0.1.0`: with no tag yet, `release.sh` releases the version in `Cargo.toml` as it is, and the bumps start with the next merge. `binaries.yml` attaches the 3 archives and `SHA256SUMS`, and `image.yml` publishes `ghcr.io/vianpyro/freetube-homesync-server:v0.1.0`.
- [ ] **Step 2:** check the release page (`gh release view v0.1.0`) and that the image tag can be pulled anonymously.
- [ ] **Step 3:** VHome. Pin `freetube_homesync_image` to `:v0.1.0` in `roles/freetube_homesync/defaults/main.yml` on a branch, open the PR, then merge it. Push is allowed in VHome. Deployment through WSL is optional: the digest is the same as `sha-…`, so a deploy only changes the label.
- [ ] **Step 4 (Vianney, Windows):** replace the exe with the release exe and check the new prompt with `Se connecter…`. On the next release, the tray menu should show « Nouvelle version … disponible ».
- [ ] **Step 5:** add what the trial taught to the spec, then commit.

## Out of scope (still parked)

- Engine hardening found in the plan 2a review: save `written` before `write_all`, drop `written[k]` on a real edit, space out backups and fsync them.
- Server healthcheck: `.no_proxy()` for reqwest.
- Renovate, scorecard and code signing.
- The plan 2b minors: full `state.json` parse on the UI thread, warn spam, log growth, auto-registration of devices enrolled through the CLI.
