# freetube-homesync — Plan 2a : moteur du client et démon sans interface

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Un binaire `ftsync` (Windows, macOS, Linux) qui se connecte au serveur via OIDC, observe les fichiers de FreeTube, pousse les changements pendant que FreeTube tourne et applique ceux des autres appareils quand FreeTube est fermé — sans icône ni installateur (plan 2b).

**Architecture:** Nouveau crate `ftsync-client` (lib + bin). Un moteur de synchro générique sur trois traits (`DataDir` fichiers, `SyncServer` serveur, `FreeTubeProbe` processus) pour être testé sans réseau ni FreeTube réel ; implémentations réelles : système de fichiers, HTTP (reqwest + jeton OIDC), `sysinfo`. L'état local (base, curseur, changements en attente) est persisté atomiquement dans le dossier de configuration de l'OS.

**Tech Stack:** Rust 2024 ; `ftsync-core` ; `tokio`, `reqwest` (rustls, workspace), `serde`/`serde_json`, `toml`, `clap` 4 (derive), `dirs` 6, `sysinfo`, `keyring` 3, `webbrowser` 1, `sha2` + `base64` + `rand` (PKCE), `thiserror`, `tracing`. Dev : `tempfile`, `axum` (stubs), `ftsync-server` (store réel pour les tests du moteur), `ed25519-dalek` (jetons de test).

**Spec:** `docs/superpowers/specs/2026-11-28-freetube-homesync-design.md` — en particulier « Cycle du client », « Première synchro d'un appareil », « Authentification » et « Exigences pour le client (plan 2) ».

Hors de ce plan : 2b (icône, démarrage de session, assistant de premier lancement, paquets OS, module home-manager), 3 (CI/releases), 4 (déploiement VHome). Ordre conseillé : 2a → 4 → 3 → 2b, pour que Vianney utilise `ftsync run` sur ses propres machines avant d'outiller la famille.

## Global Constraints

- Jamais écrire un `.db` pendant que FreeTube tourne ; écriture = fichier temporaire dans le même dossier puis renommage ; sauvegarde des 5 dernières versions de chaque fichier avant écrasement.
- Aucune perte de données : fichier corrompu → le cycle échoue (rien n'est poussé, rien n'est écrit) ; dossier de données absent → erreur (jamais « vide ») ; un fichier individuel absent → vide.
- Les changements tirés (en attente) n'entrent jamais dans la base avant l'écriture des fichiers ; base, curseur, époque et changements en attente sont persistés ensemble, atomiquement.
- Utiliser `PullResponse.next` comme curseur, jamais `PushResponse.seq`. Époque changée ou `409 cursor_ahead` → curseur à 0 et union de première synchro.
- Tout changement passe `Change::is_valid` avant envoi ; un changement refusé (local ou `rejected`) est mis de côté (liste `held`) et jamais renvoyé en boucle.
- Lots découpés par `max_changes_per_push` et `max_body_bytes` publiés par `/v1/config`.
- Garde-fou de volume : `mass_deletions(base, diff, 20, 0.5)` ; collections signalées → leurs suppressions ne sont pas poussées tant que `ftsync confirm-deletions` n'a pas été lancé.
- L'`issuer` de `/v1/config` peut finir par `/` ; 401 → un nouvel essai après rafraîchissement du jeton, puis « reconnexion requise ».
- Playlists `protected: true` jamais supprimées localement, même si une tombstone arrive.
- Jeton de rafraîchissement dans le trousseau de l'OS ; aucun jeton ni contenu d'entrée dans les journaux.
- Tests et builds dans Docker via `scripts/cargo.sh` ; portes `scripts/quality.sh crates/client …` (crapper < 10, mutator 0 survivant / 0 non couvert, dryer < 0.8).
- Commits Conventional Commits en anglais, sans trailer d'attribution IA ; push autorisé.

## Review Focus

1. FreeTube démarre pendant l'écriture : base et changements en attente ne sont pas validés, tout est refait à la prochaine fermeture (test en Task 7).
2. Mauvais dossier de données ou réinstallation (dossier vide) : erreur ou garde-fou, jamais une vague de suppressions (tests en Task 2 et Task 6).
3. Serveur injoignable pendant des jours : rien n'est perdu, le diff suivant contient toujours les changements non acquittés (test en Task 6).
4. Pull interrompu au milieu de la pagination : ni curseur ni attente persistés à moitié (test en Task 7).
5. Changement local poussé après un pull, sur la même clé qu'un changement en attente : le gagnant du serveur est appliqué, pas la valeur en attente périmée (test en Task 6).

---

## Structure des fichiers

```
crates/client/Cargo.toml
crates/client/src/lib.rs          re-exports
crates/client/src/config.rs       Config (config.toml), chemins par OS
crates/client/src/datadir.rs      trait DataDir + FsDataDir (lecture, écriture atomique, sauvegardes)
crates/client/src/state.rs        State (state.json + base.json), chargement/sauvegarde atomiques
crates/client/src/batch.rs        découpage des lots (pur)
crates/client/src/server.rs       trait SyncServer + HttpServer + SyncError
crates/client/src/engine.rs       observe / apply / first sync / epoch (moteur)
crates/client/src/auth.rs         PKCE loopback, rafraîchissement, trait SecretStore
crates/client/src/probe.rs        trait FreeTubeProbe + SysinfoProbe
crates/client/src/main.rs         CLI clap + boucle `run`
crates/client/tests/common/mod.rs faux DataDir/Probe, StoreServer (store réel), mini-IdP
crates/client/tests/{engine,http,auth,e2e}.rs
```

---

### Task 1: Crate, configuration et chemins

**Files:** Create `crates/client/Cargo.toml`, `src/lib.rs`, `src/config.rs`.

**Interfaces — Produces:**
```rust
pub struct Config { pub server_url: Option<String>, pub data_dir: Option<PathBuf>, pub process_names: Vec<String>, pub poll_secs: u64 }
impl Config {
    pub fn parse(text: &str) -> Result<Self, ConfigError>;     // TOML ; champs absents → défauts
    pub fn load(path: &Path) -> Result<Self, ConfigError>;     // fichier absent → défauts
}
pub fn default_process_names() -> Vec<String>;                  // ["FreeTube.exe", "FreeTube", "freetube"]
pub fn freetube_data_dir_candidates(os: Os, home: &Path, appdata: Option<&Path>) -> Vec<PathBuf>;
pub fn client_dir() -> Result<PathBuf, ConfigError>;           // dirs::config_dir()/freetube-homesync
pub enum Os { Windows, MacOs, Linux }
```
Défauts : `poll_secs = 30`. Candidats : Windows `%APPDATA%\FreeTube` ; macOS `~/Library/Application Support/FreeTube` ; Linux `~/.config/FreeTube` puis `~/.var/app/io.freetubeapp.FreeTube/config/FreeTube`. `data_dir` dans la config prime sur les candidats. `server_url` doit commencer par `https://` (sinon `ConfigError`), sauf `http://127.0.0.1` / `http://localhost` (tests, serveur local).

- [x] **Step 1: Tests (`config.rs`)** : `defaults_when_empty`, `unknown_key_is_an_error` (faute de frappe → erreur, pas ignorée), `server_url_must_be_https_except_loopback`, `candidates_per_os` (valeurs exactes ci-dessus), `missing_file_gives_defaults`.
- [x] **Step 2:** `scripts/cargo.sh test -p ftsync-client` → FAIL.
- [x] **Step 3:** Implémenter (serde `deny_unknown_fields`).
- [x] **Step 4:** PASS ; clippy ; portes.
- [x] **Step 5:** `git commit -m "feat(client): config file and FreeTube data dir candidates"`

---

### Task 2: Dossier de données FreeTube

**Files:** Create `src/datadir.rs`.

**Interfaces — Produces:**
```rust
pub trait DataDir {
    fn read_all(&self) -> Result<BTreeMap<FileKind, Datafile>, DataDirError>;
    fn write_all(&self, files: &BTreeMap<FileKind, Datafile>) -> Result<(), DataDirError>;
}
pub struct FsDataDir { pub dir: PathBuf, pub backup_dir: PathBuf }
#[derive(thiserror::Error, Debug)] pub enum DataDirError { Missing(PathBuf), Corrupt { file: &'static str, line: usize }, Io(#[from] std::io::Error) }
```
`read_all` : dossier absent → `Missing` ; fichier absent → `Datafile::default()` ; `nedb::parse` en erreur → `Corrupt`. `write_all` : pour chaque fichier dont le contenu change, copie l'ancien dans `backup_dir/<nom>.<horodatage ms>` (garder les 5 plus récents par fichier), écrit `<nom>.ftsync-tmp` dans le même dossier puis `rename` ; un fichier inchangé n'est pas réécrit.

- [x] **Step 1: Tests** (`tempfile`) : `missing_dir_is_an_error_not_empty`, `missing_file_reads_as_empty`, `corrupt_file_is_an_error_naming_the_file`, `write_is_atomic_and_backs_up` (après écriture : contenu nouveau, sauvegarde identique à l'ancien, aucun `.ftsync-tmp` restant), `keeps_only_five_backups`, `unchanged_file_is_not_rewritten` (mtime inchangé).
- [x] **Step 2–4:** RED → implémenter → GREEN, portes.
- [x] **Step 5:** `git commit -m "feat(client): read and atomically write FreeTube datafiles with backups"`

---

### Task 3: État local persistant

**Files:** Create `src/state.rs`.

**Interfaces — Produces:**
```rust
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct State {
    pub version: u32,                 // 1
    pub device_id: Uuid,
    pub cursor: i64,
    pub epoch: Option<Uuid>,
    pub first_sync_done: bool,
    pub pending: BTreeMap<EntryKey, Change>,   // changements distants pas encore écrits (le plus récent par clé)
    pub held: Vec<Change>,                     // refusés, affichés par `status`, jamais renvoyés
    pub blocked: Vec<Collection>,              // collections signalées par le garde-fou
    pub allow_deletions_once: bool,
}
pub struct Store { pub dir: PathBuf }          // state.json + base.json
impl Store {
    pub fn load(&self) -> Result<(State, Entries), StateError>;   // absents → État neuf (device_id aléatoire), base vide
    pub fn save(&self, state: &State, base: &Entries) -> Result<(), StateError>;
}
```
`save` écrit les deux fichiers en temporaire puis renomme `base.json` d'abord, `state.json` ensuite ; `load` refuse une `version` inconnue. `Entries` sérialisé comme liste de paires `[key, doc]` (les clés ne sont pas des chaînes).

- [x] **Step 1: Tests** : `fresh_state_has_random_device_id_and_empty_base`, `save_then_load_roundtrips` (avec pending, held, blocked), `unknown_version_is_an_error`, `no_temp_files_left`.
- [x] **Step 2–4:** RED → GREEN, portes.
- [x] **Step 5:** `git commit -m "feat(client): persist sync state and base atomically"`

---

### Task 4: Découpage des lots

**Files:** Create `src/batch.rs`.

**Interfaces — Produces:** `pub fn split(changes: Vec<Change>, max_count: usize, max_bytes: usize) -> Vec<Vec<Change>>` — ordre conservé ; un lot ne dépasse ni `max_count` changements ni `max_bytes` octets de `PushRequest` sérialisé (prévoir 1 KiB de marge pour l'enveloppe) ; un changement seul plus gros que la limite forme son propre lot (le serveur le refusera → `held`). `max_count == 0` ou `max_bytes == 0` (serveur ancien, champ absent) → valeurs par défaut de `ftsync_core::api` (`MAX_CHANGES_PER_PUSH`, 8 MiB).

- [x] **Step 1: Tests** : `respects_count`, `respects_bytes`, `oversized_change_is_alone`, `zero_limits_use_defaults`, `order_is_kept`, `empty_gives_no_batch`.
- [x] **Step 2–4:** RED → GREEN, portes.
- [x] **Step 5:** `git commit -m "feat(client): split pushes by count and bytes"`

---

### Task 5: Client HTTP du serveur

**Files:** Create `src/server.rs`, `tests/http.rs`, `tests/common/mod.rs`.

**Interfaces — Produces:**
```rust
pub trait SyncServer {
    async fn info(&self) -> Result<ServerInfo, SyncError>;
    async fn push(&self, changes: &[Change]) -> Result<PushResponse, SyncError>;
    async fn pull(&self, since: i64, limit: usize) -> Result<PullResponse, SyncError>;
}
#[derive(thiserror::Error, Debug)] pub enum SyncError { Unreachable(String), Unauthorized, CursorAhead, RateLimited, Rejected(u16), Server(u16) }
pub trait TokenSource { async fn token(&self) -> Result<String, SyncError>; async fn refresh(&self) -> Result<String, SyncError>; }
pub struct HttpServer<T: TokenSource> { pub base_url: String, pub tokens: T, http: reqwest::Client }
```
`base_url` sans `/` final ; `push` envoie `PushRequest { client_version: env!("CARGO_PKG_VERSION"), changes }`. 401 → `tokens.refresh()` puis un seul nouvel essai, puis `Unauthorized`. 409 `cursor_ahead` → `CursorAhead` ; 429 → `RateLimited` ; erreurs réseau → `Unreachable`. reqwest : `connect_timeout` 5 s, `timeout` 60 s.

- [x] **Step 1: Tests (`tests/http.rs`, stub axum local)** : `info_push_pull_roundtrip`, `unauthorized_refreshes_once_then_fails` (compte des appels refresh = 1), `cursor_ahead_maps_to_variant`, `rate_limited_maps_to_variant`, `unreachable_when_server_down`.
- [x] **Step 2–4:** RED → GREEN, portes.
- [x] **Step 5:** `git commit -m "feat(client): HTTP sync server client with one-shot token refresh"`

---

### Task 6: Moteur — observation et envoi

**Files:** Create `src/engine.rs`, `tests/engine.rs`; extend `tests/common/mod.rs` (`MemDataDir`, `StoreServer`).

**Interfaces — Consumes:** `DataDir`, `Store`/`State`, `SyncServer`, `batch::split`, `ftsync_core::{extract, diff, changes_from_diff, first_sync_changes, mass_deletions, Change::is_valid}`.
**Produces:**
```rust
pub struct Engine<D: DataDir, S: SyncServer> { pub data: D, pub server: S, pub store: Store, pub clock: fn() -> i64 }
pub struct Report { pub pushed: usize, pub held: usize, pub pulled: usize, pub applied: bool, pub blocked: Vec<Collection> }
impl<D: DataDir, S: SyncServer> Engine<D, S> {
    pub async fn observe(&self) -> Result<Report, EngineError>;   // FreeTube ouvert ou fermé : lit, pousse, tire, n'écrit jamais
}
pub fn extract_all(files: &BTreeMap<FileKind, Datafile>) -> Entries;
```
`StoreServer` (tests) implémente `SyncServer` sur `ftsync_server::store::Store::open_in_memory()` (mêmes règles LWW que le vrai serveur, sans HTTP ; époque fixe modifiable par le test).

Algorithme de `observe` (l'ordre est la décision) :
1. `info()` ; si `epoch` ≠ `state.epoch` (et `state.epoch` connu) → `cursor = 0`, `first_sync_done = false`.
2. `local = extract_all(read_all())` (erreur → aucun envoi, aucune sauvegarde).
3. `d = diff(base, local)` ; garde-fou `mass_deletions(base, d, 20, 0.5)` sauf si `allow_deletions_once` : retirer de `d` les suppressions des collections signalées, les noter dans `blocked` ; ces entrées restent dans la base.
4. Si `first_sync_done` : `changes = changes_from_diff(d, device_id, clock())`. Sinon (appareil neuf ou époque changée) : les entrées de `d` dont la clé existe dans `base` (modifications et suppressions depuis la dernière synchro) gardent `clock()` ; toutes les autres entrées de `local` partent via `first_sync_changes` (`changed_at = 0`, le serveur gagne). Appareil neuf ⇒ base vide ⇒ tout à 0.
5. Séparer les invalides (`!is_valid`) → `held`. Pousser par lots ; ids de `rejected` → `held`. Pour chaque changement accepté : retirer sa clé de `pending` ; puis chaque `superseded` → `pending[key] = c`.
6. Tirer depuis `cursor` en boucle tant que `more` (limite `max_pull_limit`) ; chaque changement → `pending[key] = c` (le plus récent `seq` gagne) ; sauf si sa clé vient d'être acceptée avec le même `change_id` (écho de soi-même).
7. Seulement si tout a réussi : `base = local`, plus les entrées de l'ancienne base dont la suppression est bloquée (pour que le diff suivant les signale encore) ; les changements `held` restent dans la base (donc jamais renvoyés) ; `cursor = next`, `epoch`, `first_sync_done = true`, `allow_deletions_once = false` ; `save` unique. Toute erreur avant → rien n'est sauvegardé (le prochain diff recontient tout).

- [x] **Step 1: Tests (`tests/engine.rs`)** :
  - `local_edit_is_pushed_and_base_advances`
  - `server_down_keeps_base_and_retries_everything_next_cycle` (Review Focus 3)
  - `emptied_playlists_are_blocked_not_pushed` et `confirm_once_lets_them_through` (Review Focus 2)
  - `corrupt_file_pushes_nothing`
  - `invalid_and_rejected_changes_are_held_not_repushed` (2e cycle : 0 envoi)
  - `local_win_after_pull_drops_stale_pending` et `local_loss_after_pull_takes_superseded` (Review Focus 5)
  - `first_sync_lets_the_server_win` (serveur a une valeur plus récente et une tombstone → `pending` les contient)
  - `epoch_change_resets_cursor_and_redoes_union`
- [x] **Step 2–4:** RED → GREEN, portes.
- [x] **Step 5:** `git commit -m "feat(client): observe cycle — diff, guard, push, pull into pending"`

---

### Task 7: Moteur — application quand FreeTube est fermé

**Files:** Modify `src/engine.rs`, `tests/engine.rs`; Create `src/probe.rs`.

**Interfaces — Produces:**
```rust
pub trait FreeTubeProbe { fn running(&self) -> bool; }
pub struct SysinfoProbe { pub names: Vec<String> }
impl<D: DataDir, S: SyncServer> Engine<D, S> {
    pub async fn apply(&self, probe: &impl FreeTubeProbe) -> Result<Report, EngineError>;
}
```
`apply` : refuse si `probe.running()` ; fait d'abord un `observe` complet ; si `pending` est vide → fin. Sinon `entries = base ⊕ pending` (`apply_pulled` dans l'ordre des clés), en ignorant les tombstones visant une playlist `protected: true` ; `rebuild` chaque `FileKind` contre le fichier relu ; re-vérifier `probe.running()` → `write_all` → re-vérifier `probe.running()`. Si FreeTube tourne à l'une des vérifications → ne rien sauvegarder (`pending` et base intacts, `Report.applied = false`). Sinon `base = extract_all(rebuilt)`, `pending` vidé, `save`.

- [x] **Step 1: Tests** :
  - `pending_is_written_and_cleared`
  - `freetube_started_during_write_keeps_pending` (sonde qui passe à `true` après l'écriture — Review Focus 1)
  - `refuses_while_running`
  - `protected_playlist_survives_a_tombstone`
  - `pull_failure_midway_persists_nothing` (2e page en erreur → curseur et pending sur disque inchangés — Review Focus 4)
  - `two_devices_converge_through_apply` (deux moteurs, un `StoreServer`, fichiers réels en `tempfile`)
- [x] **Step 2–4:** RED → GREEN, portes.
- [x] **Step 5:** `git commit -m "feat(client): apply pending changes when FreeTube is closed"`

---

### Task 8: Connexion OIDC (code + PKCE, loopback)

**Files:** Create `src/auth.rs`, `tests/auth.rs`.

**Interfaces — Produces:**
```rust
pub trait SecretStore { fn get(&self) -> Option<String>; fn set(&self, v: &str) -> Result<(), AuthError>; fn clear(&self) -> Result<(), AuthError>; }
pub struct KeyringStore { pub account: String }      // service "freetube-homesync"
pub struct OidcTokens<S: SecretStore> { /* issuer, client_id, http, secret store, access token en mémoire */ }
impl<S: SecretStore> OidcTokens<S> {
    pub async fn login(info: &ServerInfo, store: S, open: impl Fn(&str) -> bool) -> Result<Self, AuthError>;
    pub async fn resume(info: &ServerInfo, store: S) -> Result<Self, AuthError>;   // depuis le refresh token
}
impl<S: SecretStore> TokenSource for OidcTokens<S> { … }
```
`login` : découverte `{issuer sans / final}/.well-known/openid-configuration` ; écoute `127.0.0.1:0` ; `redirect_uri = http://127.0.0.1:<port>/callback` ; PKCE S256 (verifier 64 octets aléatoires base64url), `state` aléatoire vérifié ; scopes `openid offline_access` ; ouvre le navigateur via `open` (en vrai : `webbrowser::open`) ; échange du code ; refresh token → `store.set`. Expiration de l'attente : 5 min. Page de retour : « Connecté, vous pouvez fermer cet onglet. » sans aucun jeton. Rafraîchissement : un refresh token rotatif reçu remplace l'ancien dans le store.

- [x] **Step 1: Tests (`tests/auth.rs`, mini-IdP axum : discovery, authorize qui redirige avec un code, token)** : `login_full_flow_stores_refresh_token`, `state_mismatch_is_rejected`, `pkce_verifier_matches_challenge` (l'IdP de test vérifie S256), `refresh_rotates_stored_token`, `issuer_with_trailing_slash_discovers`, `timeout_when_browser_never_returns` (temps en pause).
- [x] **Step 2–4:** RED → GREEN, portes (`KeyringStore` exclu des tests : mince, documenté).
- [x] **Step 5:** `git commit -m "feat(client): OIDC loopback login with PKCE and keyring refresh token"`

---

### Task 9: Binaire `ftsync`

**Files:** Create `src/main.rs`; Modify `src/lib.rs` (`pub async fn tick(...)` testable).

**Interfaces — Produces:** sous-commandes clap : `login <server-url>`, `sync` (un `observe`, puis `apply` si FreeTube est fermé), `run` (boucle), `status`, `confirm-deletions`, `logout`.
```rust
pub enum Phase { Running, Closed }
pub async fn tick<D, S, P>(engine: &Engine<D, S>, probe: &P, last: Option<Phase>) -> (Phase, Result<Report, EngineError>);
```
`tick` : FreeTube ouvert → `observe` ; fermé → `apply` ; passage ouvert→fermé → `apply` immédiat. `run` appelle `tick` toutes les `poll_secs` s ; erreurs réseau → délai doublé jusqu'à 15 min, retour à `poll_secs` au premier succès. `status` affiche : serveur, dernière synchro, nombre en attente, `held` (clé et raison, jamais le contenu), `blocked`. Journaux `tracing` sans jeton ni contenu.

- [ ] **Step 1: Tests** : `tick_observes_while_running`, `tick_applies_on_close`, `backoff_doubles_and_resets` (fonction pure `next_delay(current, ok) -> Duration`), `status_never_prints_doc_content`.
- [ ] **Step 2–4:** RED → GREEN, portes (`main.rs` reste mince).
- [ ] **Step 5:** `git commit -m "feat(client): ftsync CLI with login, sync, run, status"`

---

### Task 10: Bout en bout contre le vrai serveur

**Files:** Create `tests/e2e.rs`; dev-dependency sur `ftsync-server` (routeur, `Verifier::with_jwks`).

- [ ] **Step 1: Test** `two_clients_over_http_converge` : serveur réel (`ftsync_server::api::router`) sur `127.0.0.1:0`, jetons signés par une clé Ed25519 générée dans le test, deux `Engine<FsDataDir, HttpServer>` sur des dossiers `tempfile` remplis de fixtures réalistes, modifications concurrentes, cycles `observe`/`apply` alternés → `extract_all` identique sur les deux, `bounds` propre à chacun.
- [ ] **Step 2:** `scripts/cargo.sh test --workspace` → PASS ; portes sur `crates/client`.
- [ ] **Step 3:** Vérification manuelle (Vianney, sur Windows, FreeTube fermé, après le plan 4 ou avec un serveur local `docker run` + client Rauthy de test) : `ftsync login`, `ftsync sync`, `ftsync status` ; noter si Rauthy accepte la redirection loopback à port variable — sinon ouvrir une tâche « port fixe configurable ».
- [ ] **Step 4:** `git commit -m "test(client): end-to-end convergence over HTTP"`
