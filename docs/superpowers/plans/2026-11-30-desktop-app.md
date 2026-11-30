# freetube-homesync — Plan 2b : application de bureau (icône, premier lancement, démarrage de session)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Un binaire graphique `freetube-homesync` que la famille lance une fois. Au premier lancement, il demande l'adresse du serveur, ouvre la connexion dans le navigateur et s'inscrit au démarrage de session. Il synchronise ensuite en arrière-plan, et son icône dans la barre système montre l'état, la dernière synchro, les suppressions bloquées et les nouvelles versions.

**Architecture:** Une nouvelle crate `crates/desktop` (paquet `ftsync-desktop`, binaire `freetube-homesync`) réutilise la bibliothèque `ftsync-client`. Elle fait tourner `cli::execute(Cmd::Run)` sur un runtime tokio en arrière-plan, et la boucle d'événements `tao` de l'icône sur le thread principal. La bibliothèque gagne deux points d'extension à `Host`, `tick_seen` et `sleep`, plus un module `os` partagé par le CLI et l'application. Tout ce qui décide (vue de l'icône, comparaison de versions, autostart géré ou non) est fait de fonctions pures testées. La colle avec l'OS reste mince et se vérifie à la main.

**Tech Stack:** `tray-icon` (+ `muda` pour les menus, comme `sunrise-brightness`), `tao` (boucle d'événements multi-OS), `tinyfiledialogs` (saisie de l'URL et confirmations : Win32 natif, `osascript`, zenity ou kdialog), `auto-launch` (clé `Run`, LaunchAgent, autostart XDG, comme `sunrise-brightness`), `reqwest` (déjà présent), `fs4` (déjà présent).

**Spec:** `docs/superpowers/specs/2026-11-28-freetube-homesync-design.md` : sections « Installation côté utilisateur », « Versions et mises à jour », « Fonctionnement » (garde-fous) et « Exigences pour le client ».

Dépôt `freetube-homesync`, branche `feat/desktop` coupée depuis `main`. Commit, push et merge par PR sont autorisés, sans attribution IA.

## Global Constraints

- Le CLI `ftsync` garde exactement son comportement et ses messages actuels. Les tests existants passent sans modification, à l'exception du `TestHost` de `tests/commands.rs`, qui ne gagne que ce que les nouvelles méthodes par défaut rendent optionnel.
- `ftsync-client` ne dépend d'aucune crate graphique. Seule `crates/desktop` tire `tray-icon`, `tao`, `tinyfiledialogs` et `auto-launch`.
- L'image serveur reste construite par `cargo build -p ftsync-server`, sans GTK.
- Les textes affichés sont en français, dans le ton du CLI. Le code, les commentaires et les commits sont en anglais.
- Les entrées de l'icône sont « État », « Dernière synchro », « Synchroniser maintenant » et « Quitter » (spec). Viennent s'y ajouter, seulement quand c'est utile : « Se connecter… », « Autoriser les suppressions… », « Récupérer la copie du serveur… », « Nouvelle version x.y.z disponible » et la case « Lancer à l'ouverture de session ».
- Démarrage de session : clé `Run` sous Windows, LaunchAgent sous macOS, autostart XDG sous Linux. Sous NixOS, c'est le module home-manager qui s'en charge : quand `FTSYNC_AUTOSTART_MANAGED=1`, l'application n'inscrit rien et masque la case.
- Nouvelles versions : on interroge `https://api.github.com/repos/Vianpyro/freetube-homesync/releases/latest` 10 s après le lancement, puis toutes les 24 h. On ne le fait pas quand `FTSYNC_AUTOSTART_MANAGED=1`, car NixOS suit le flake. Un 404, faute de release (plan 3), n'affiche rien.
- Une seule instance de l'application par utilisateur : un second lancement affiche « FreeTube HomeSync est déjà lancé. » et quitte.
- Sous Windows, aucune console ne s'ouvre (`windows_subsystem = "windows"` en release). Les journaux vont dans `<état>/desktop.log`, réécrit à chaque lancement.
- Rust dans Docker via `scripts/cargo.sh` ; Windows via `scripts/windows.sh` (Task 5). Les portes ub-mode (`crapper` < 10, `mutator`, `dryer`) s'appliquent aux nouveaux modules purs, via `scripts/quality.sh`.
- macOS : le code reste portable (`cfg`), mais il n'est ni compilé ni testé ici. Le bundle `.app` (`LSUIElement`) et sa compilation reviennent au plan 3 (CI sur un runner macOS).

## Review Focus

1. **Connexion perdue pendant la nuit :** l'icône doit passer en « Reconnexion requise » et proposer « Se connecter… ». Après la connexion, la boucle se réveille tout de suite au lieu d'attendre les 15 min du délai maximal (tests en Task 1 et Task 2).
2. **Serveur injoignable hors de la maison :** l'icône affiche « Serveur injoignable depuis HH:MM », avec l'heure du **premier** échec de la série et non du dernier. Le premier succès efface le message (test en Task 2).
3. **Double lancement** (autostart, puis clic sur le raccourci) : la seconde instance ne doit pas démarrer une seconde boucle (test du verrou en Task 4).
4. **URL mal saisie au premier lancement** (espace, `http://` vers un hôte public, chemin en trop) : on refuse avec le message de `check_url`, on redemande, et rien n'est écrit dans `config.toml` (vérifié dans le smoke test de la Task 7 ; la validation elle-même est déjà testée dans `app.rs`).
5. **Suppressions bloquées :** les deux entrées n'apparaissent que si `blocked` n'est pas vide. Chacune demande confirmation avant d'appeler `ConfirmDeletions` ou `Restore` (test de la vue en Task 2).

---

### Task 1: Points d'extension de la bibliothèque

**Files:**
- Create: `crates/client/src/os.rs` (and `pub mod os;` in `lib.rs`)
- Modify: `crates/client/src/cli.rs` (trait `Host`, `Runner::tick`, `run`), `crates/client/src/daemon.rs` (`outcome` becomes `pub`), `crates/client/src/main.rs` (`RealHost` delegates to `os::Os`)
- Test: `crates/client/tests/commands.rs`

**Interfaces:**
- Produces:
  - `pub struct os::Os { pub backups: PathBuf }`, with `Os::new(paths: &Paths) -> Os` (backups = `paths.state.join("backups")`), `fn secret_store(&self, url: &str) -> KeyringStore`, `fn data_dir(&self, config: &Config) -> Result<FsDataDir, NoDataDir>`, `fn probe(&self, config: &Config) -> SysinfoProbe`, `fn open_browser(&self, url: &str) -> bool`. These are the bodies currently in `main.rs`, moved as they are.
  - `Host::tick_seen(&self, result: &TickResult)` with a default empty body, called by `Runner::tick` after every `locked_tick`, including skipped ticks (`Ok(None)`).
  - `Host::sleep(&self, delay: Duration) -> impl Future<Output = ()> + Send`, by default `tokio::time::sleep(delay)`. `cli::run` passes it to `daemon::run` in place of `tokio::time::sleep`.
  - `pub fn daemon::outcome(result: &TickResult) -> Outcome`, unchanged except for its visibility.

- [ ] **Step 1: Write the failing tests** in `tests/commands.rs`:
  - `run_reports_every_tick_to_the_host`: a `TestHost` records `tick_seen` calls; `execute(Cmd::Run)` with no configured server, stopped after 2 ticks, records 2 results that are both `Err(TickError::Setup(_))`.
  - `run_waits_through_the_host`: a `TestHost` whose `sleep` records the delays and returns at once, with `shutdown` resolving after the 3rd call. It records `[60s, 120s, 240s]` (Setup is `Transient`: `next_delay` doubles from `poll` = 30 s from the very first tick).
- [ ] **Step 2: Run `scripts/cargo.sh test -p ftsync-client --test commands`.** Expected: compile FAIL (`tick_seen` / `sleep` are not part of `Host`).
- [ ] **Step 3: Implement** the methods with their default bodies, the call in `Runner::tick`, `|d| host.sleep(d)` in `cli::run`, `os.rs`, and the delegation in `main.rs`.
- [ ] **Step 4: Run `scripts/cargo.sh test -p ftsync-client` and `scripts/cargo.sh clippy --workspace --all-targets -- -D warnings`.** Expected: everything PASSES, the existing tests unchanged.
- [ ] **Step 5: Commit** `refactor(client): share the OS host and expose tick and sleep hooks`.

### Task 2: Crate `desktop` and the icon's view model

**Files:**
- Create: `crates/desktop/Cargo.toml` (package `ftsync-desktop`, bin `freetube-homesync`, path `src/main.rs`), `crates/desktop/src/lib.rs`, `crates/desktop/src/view.rs`, `crates/desktop/src/icon.rs`
- Modify: `scripts/dev.Dockerfile` (`apt-get install -y libgtk-3-dev libxdo-dev libayatana-appindicator3-dev`), `Cargo.toml` (workspace deps `tray-icon`, `tao`, `tinyfiledialogs`, `auto-launch`)
- Test: unit tests in `view.rs` and `icon.rs`

**Interfaces:**
- Consumes: `daemon::{TickResult, TickError, outcome}`, `sync::Outcome`, `state::State`, `app::{collection_name, local_time}` (make `local_time` `pub` if it is not).
- Produces:
  - `pub enum TickSummary { Skipped, Success, Unreachable, LoginRequired, Setup(String) }` and `pub fn TickSummary::of(result: &TickResult) -> TickSummary` (via `daemon::outcome`; `Send`, unlike `TickResult`).
  - `pub struct Health { since_ms: Option<i64>, kind: HealthKind }` with `pub enum HealthKind { Unknown, Ok, Unreachable, LoginRequired, Setup(String) }`, and `pub fn Health::after(self, tick: &TickSummary, now_ms: i64) -> Health`. `Skipped` changes nothing. `since_ms` keeps the start of the current streak.
  - `pub struct Snapshot { pub configured: bool, pub health: Health, pub last_sync_ms: Option<i64>, pub blocked: Vec<Collection>, pub held: usize, pub update: Option<Update>, pub autostart: Option<bool> }`, where `autostart` is `None` when managed.
  - `pub struct Update { pub version: String, pub url: String }` (shared with Task 3).
  - `pub enum Action { SyncNow, Login, ConfirmDeletions, Restore, OpenUpdate(String), ToggleAutostart, Quit }`.
  - `pub struct TrayView { pub icon: IconKind, pub tooltip: String, pub status: String, pub last_sync: String, pub items: Vec<(String, Action)>, pub autostart: Option<bool> }`, `pub enum IconKind { Ok, Warning, Error }`.
  - `pub fn view(s: &Snapshot) -> TrayView`.
  - `pub fn icon::rgba(kind: IconKind) -> (Vec<u8>, u32, u32)`: 32×32, a red play triangle like FreeTube's, with a status dot in the bottom right (green `Ok`, orange `Warning`, red `Error`).

- [ ] **Step 1: Write the failing tests** in `view.rs`:
  - `unreachable_keeps_the_first_failure_time`: Ok at t0, then a Transient engine error at t1 and at t2, gives `status == "Serveur injoignable depuis <local_time(t1)>"` and `icon == Warning`. A success at t3 gives `status == "Synchronisé"` and `icon == Ok`.
  - `login_required_offers_login`: `status == "Reconnexion requise"`, `icon == Error`, `items` contains `("Se connecter…", Login)` and still contains `("Synchroniser maintenant", SyncNow)`.
  - `unconfigured_asks_to_connect`: `configured == false` gives `status == "Pas encore connecté"` and a first item `("Se connecter…", Login)`, with no `SyncNow`.
  - `setup_missing_freetube_folder`: `HealthKind::Setup(why)` gives `status == why`, `icon == Warning`.
  - `blocked_deletions_add_two_items`: `blocked = [History]` gives the items `("Autoriser les suppressions…", ConfirmDeletions)` and `("Récupérer la copie du serveur…", Restore)`, with `icon == Warning`. With `blocked` empty, neither item appears.
  - `held_changes_are_counted`: `held = 2` gives a `status` ending in ` — 2 changements écartés`.
  - `push_refused_is_an_error`: `push_refused = Some(413)` gives `status == "Envoi refusé par le serveur (HTTP 413)"` and `icon == Error`.
  - `update_adds_link`: `update = Some(Update{version:"0.2.0", url:"u"})` gives the item `("Nouvelle version 0.2.0 disponible", OpenUpdate("u"))`.
  - `last_sync_line`: `None` gives `"Dernière synchro : jamais"`; `Some(t)` gives `"Dernière synchro : <local_time(t)>"`.
  - `quit_is_always_last`: the last item is `("Quitter", Quit)`.
  - In `icon.rs`, `rgba_is_32_square_and_dot_colour_differs_by_kind`: length 32·32·4. The bottom-right pixel of the dot is green, orange or red depending on `kind`.
- [ ] **Step 2: Run `scripts/cargo.sh test -p ftsync-desktop`.** Expected: FAIL (the types do not exist yet).
- [ ] **Step 3: Implement** `view.rs` and `icon.rs`. Status precedence, from highest to lowest: unconfigured, LoginRequired, push_refused, Setup, Unreachable, blocked, Ok, Unknown (`"Démarrage…"`). Every item is built in `view`. `main.rs` at this stage is just `fn main() {}`.
- [ ] **Step 4: Run `scripts/cargo.sh test -p ftsync-desktop`, then `scripts/quality.sh crates/desktop crapper` and `mutator --use-existing-coverage src/view.rs`.** Expected: PASS, CRAP < 10, no surviving mutant.
- [ ] **Step 5: Commit** `feat(desktop): tray view model and status icons`.

### Task 3: New-version notice

**Files:**
- Create: `crates/desktop/src/update.rs`
- Test: unit tests in `update.rs`

**Interfaces:**
- Produces:
  - `pub fn newer(current: &str, tag: &str) -> bool`: `tag` may start with `v`. Compares up to three numeric components; a missing component counts as 0. Any non-numeric component, or a pre-release such as `-rc1`, returns `false`.
  - `pub async fn latest(client: &reqwest::Client) -> Option<Update>`: GET of the URL in the Global Constraints, with a `User-Agent: freetube-homesync`, a 10 s timeout, and reads `tag_name` and `html_url`. It returns `None` on any failure, a 404 included, and when `!newer(env!("CARGO_PKG_VERSION"), tag)`.
- [ ] **Step 1: Write the failing tests:**
  - `newer("0.1.0","v0.2.0")` and `newer("0.1.9","0.1.10")` are true;
  - `newer("0.1.0","v0.1.0")`, `newer("0.2.0","0.1.9")`, `newer("0.1.0","v0.2.0-rc1")` and `newer("0.1.0","garbage")` are false;
  - `newer("0.1","0.1.1")` is true.
- [ ] **Step 2: Run the tests.** Expected: FAIL.
- [ ] **Step 3: Implement.** No new crate (no `semver`); `latest` is not unit-tested, since it is a thin call with no logic beyond `newer`.
- [ ] **Step 4: Run `scripts/cargo.sh test -p ftsync-desktop` and `mutator` on `update.rs`.** Expected: PASS, no survivor.
- [ ] **Step 5: Commit** `feat(desktop): notice of a newer GitHub release`.

### Task 4: Single instance and session start

**Files:**
- Create: `crates/desktop/src/session.rs`
- Test: unit tests in `session.rs` (`tempfile` as a dev-dependency)

**Interfaces:**
- Produces:
  - `pub struct AppLock(std::fs::File)` and `pub fn AppLock::acquire(state_dir: &Path) -> Result<Option<AppLock>, std::io::Error>`: an exclusive `fs4` `try_lock` on `<state>/desktop.lock`. Returns `Ok(None)` when it is already held. This file is distinct from the per-tick `ftsync.lock`.
  - `pub fn managed(var: Option<&str>) -> bool`: true only for `Some("1")`. `main` passes it `std::env::var("FTSYNC_AUTOSTART_MANAGED").ok().as_deref()`.
  - `pub struct Autostart(auto_launch::AutoLaunch)` with `Autostart::for_current_exe() -> Option<Autostart>` (app name `freetube-homesync`, path `std::env::current_exe()`, no arguments), `is_enabled(&self) -> bool` and `set(&self, on: bool) -> Result<(), String>`.
- [ ] **Step 1: Write the failing tests:**
  - `second_lock_is_refused`: the first `acquire` gives `Some`, the second (lock still held) `None`, and after a `drop` it gives `Some` again;
  - `managed_only_for_1`: true for `Some("1")`; false for `None`, `Some("0")` and `Some("true")`.
- [ ] **Step 2: Run the tests.** Expected: FAIL.
- [ ] **Step 3: Implement.** `Autostart` stays a thin wrapper, not unit-tested because it writes to the registry or to the user's session.
- [ ] **Step 4: Run `scripts/cargo.sh test -p ftsync-desktop`.** Expected: PASS.
- [ ] **Step 5: Commit** `feat(desktop): single instance lock and session start registration`.

### Task 5: The application (event loop, menus, dialogs)

**Files:**
- Create: `crates/desktop/src/main.rs` (real), `crates/desktop/src/host.rs`, `scripts/windows.sh`
- Test: build only (thin OS glue); behaviour is checked in Task 7.

**Interfaces:**
- Consumes: everything from Tasks 1 to 4, plus `cli::{execute, Cmd, Paths}`, `app::check_url` and `os::Os`.
- Produces: `struct DesktopHost { os: Os, proxy: EventLoopProxy<UiEvent>, wake: Arc<tokio::sync::Notify>, stop: watch::Receiver<bool> }` implementing `Host`:
  - `tick_seen` sends `UiEvent::Tick(TickSummary::of(result))` to the proxy;
  - `sleep(d)` resolves on the first of `tokio::time::sleep(d)` or `wake.notified()`;
  - `shutdown` resolves when `stop` turns true;
  - `print` goes to `tracing::info!`.

  `enum UiEvent { Tick(TickSummary), Menu(MenuId), Update(Option<Update>), Refresh }`.

- [ ] **Step 1: Write `scripts/windows.sh`**, on the model of `cargo.sh`. It builds `ftsync-win` from `rust:1-bookworm` with `gcc-mingw-w64-x86-64` and `rustup target add x86_64-pc-windows-gnu`, then runs `cargo build --release --target x86_64-pc-windows-gnu -p ftsync-client -p ftsync-desktop`. The exes end up in `target/x86_64-pc-windows-gnu/release/`, in the `ftsync-target` volume, and are copied out to `dist/windows/` (git-ignored).
- [ ] **Step 2: Implement `main.rs`:**
  - `#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]`;
  - `tracing` to `<state>/desktop.log` (truncated);
  - `AppLock::acquire`: if it returns `None`, show a `tinyfiledialogs::message_box_ok` with « FreeTube HomeSync est déjà lancé. » and exit 0;
  - on Linux, `gtk::init`;
  - a `tao` `EventLoop<UiEvent>`, and a tokio multi-thread runtime on a background thread running `execute(Cmd::Run, &paths, &host)`;
  - the tray, built from `view(&snapshot)`. On every event, recompute `Snapshot` from `Config::load`, `Store::load`, `Store::last_sync`, `Health` and the latest `Update`, then rebuild the menu with `tray.set_menu`, `set_icon` and `set_tooltip`.
  - `TrayIconEvent::set_event_handler(Some(|_| {}))`, as in `sunrise-brightness`;
  - `MenuEvent::set_event_handler` → `proxy.send_event(UiEvent::Menu)`;
  - Unix signals (SIGTERM/SIGINT/SIGHUP) → Quit, with the 2 s grace period from `sunrise-brightness`.
- [ ] **Step 3: Implement the actions.** Every command runs on the tokio runtime (`spawn`), never in the event loop:
  - `SyncNow` → `wake.notify_one()`.
  - `Login` → `tinyfiledialogs::input_box("FreeTube HomeSync", "Adresse du serveur de synchronisation :", current_or_empty)`, then `check_url`. If the URL is invalid, show `message_box_ok` with the error and ask again; Cancel ends the action. Then `execute(Cmd::Login{server_url})`, which opens the browser through `Os`. On success: `wake.notify_one()` and, unless the start is managed, `Autostart::set(true)` on the first successful login (spec: "le client s'inscrit au démarrage de session"). On failure, show `message_box_ok` with the `exit_status` text.
  - `ConfirmDeletions` / `Restore` → `message_box_yes_no` naming the collections (`collection_name`), then `execute(...)`, then `wake`.
  - `OpenUpdate(url)` → `webbrowser::open`.
  - `ToggleAutostart` → `Autostart::set(!is_enabled)`.
  - `Quit` → `stop` set to true, wait for the end of the run (at most 5 s), then leave the loop.
  - At startup, if `config.server_url` is `None`, run `Login` once by itself.
- [ ] **Step 3b: Updates.** Unless the start is managed, `spawn` a task that runs `latest()` after 10 s and then every 24 h, and sends `UiEvent::Update`.
- [ ] **Step 4: Verify the builds.** Run `scripts/cargo.sh build -p ftsync-desktop`, `scripts/cargo.sh clippy --workspace --all-targets -- -D warnings` and `scripts/windows.sh`. Expected: all three are clean, `dist/windows/freetube-homesync.exe` exists, and `dist/windows/ftsync.exe` still works on the command line.
- [ ] **Step 5: Commit** `feat(desktop): tray application with first-run login and session start`.

### Task 6: Linux packaging, Nix and README

**Files:**
- Create: `packaging/linux/freetube-homesync.desktop`, `packaging/freetube-homesync.svg` (the same design as `icon::rgba` `Ok`, hand-written)
- Modify:
  - `nix/package.nix`: build both crates; `buildInputs` gtk3, xdotool, libayatana-appindicator; `nativeBuildInputs` pkg-config, makeWrapper; `patchelf --add-rpath` for libayatana-appindicator (dlopen'd), as `sunrise-brightness` does; `wrapProgram $out/bin/freetube-homesync --prefix PATH : ${zenity}/bin`; install the `.desktop` file and the icon.
  - `nix/module.nix`: `ExecStart = "${lib.getExe' cfg.package "freetube-homesync"}"`, `Environment = [ "FTSYNC_AUTOSTART_MANAGED=1" ]`.
  - `README.md`:
    - « Installation » per OS: Windows (download, then SmartScreen « Informations complémentaires → Exécuter quand même », first launch); Linux (binary + `.desktop`); NixOS (unchanged); macOS (« bientôt : plan 3 »);
    - the two command families (`freetube-homesync` graphical, `ftsync` CLI).
- [ ] **Step 1: Build in a `nixos/nix` container:** `nix build path:.#default`, with the same source staging as before (tracked files plus the new ones). Expected: `result/bin/{ftsync,freetube-homesync}` exist, `ldd result/bin/freetube-homesync` shows no `not found`, and the client tests pass in `checkPhase`.
- [ ] **Step 2: Evaluate `nixos-config` with `--override-input freetube-homesync path:…`.** Expected: `ExecStart` points at `…/bin/freetube-homesync` and `Environment` contains `FTSYNC_AUTOSTART_MANAGED=1`, on both hosts. Run `nixfmt --check` on the `.nix` files.
- [ ] **Step 3: Commit** `feat(nix): package the desktop app and run it from the Home Manager module`.

### Task 7: Smoke test and rollout

- [ ] **Step 1:** Open the PR `feat/desktop` → `main`, then merge it (squash or merge, whichever the repo allows).
- [ ] **Step 2 (Vianney, Windows, FreeTube closed):** run `ftsync logout`, delete `%APPDATA%\freetube-homesync\config.toml` and `%LOCALAPPDATA%\freetube-homesync`, then launch `dist\windows\freetube-homesync.exe` (copied to `%LOCALAPPDATA%\Programs\freetube-homesync\`). Check, in order:
  1. a dialog asks for the address: first `freetube thevhome.com` (refused), then `https://freetube.thevhome.com`;
  2. the browser opens Rauthy and the login succeeds;
  3. the icon goes to « Synchronisé » with the date of the last sync, and FreeTube shows the history from NixOS;
  4. `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` has a `freetube-homesync` entry;
  5. a second launch says « déjà lancé »;
  6. « Quitter » closes the icon.
- [ ] **Step 3 (Vianney, NixOS Desktop):** in `nixos-config`, `nix flake update freetube-homesync` (Claude commits it; the push is asked for), then `nixos-rebuild switch`. The icon appears in the Plasma tray without the « Lancer à l'ouverture de session » checkbox, and `systemctl --user status freetube-homesync` is active.
- [ ] **Step 4:** Record in the spec what the trial taught us, if anything, then commit.
