# freetube-homesync — Plan 1 : cœur et serveur

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Une bibliothèque Rust qui lit/réécrit les fichiers NeDB de FreeTube, en extrait des entrées, calcule les changements et les fusionne ; et un serveur HTTP qui stocke ces changements par utilisateur OIDC et les redistribue.

**Architecture:** Workspace Cargo à deux crates. `ftsync-core` est pur (aucune E/S réseau) et partagé avec le futur client (plan 2). `ftsync-server` (axum + SQLite) garde, par utilisateur, l'état gagnant de chaque entrée avec une séquence monotone ; les clients poussent leurs changements puis tirent tout ce qui a une séquence supérieure à la leur.

**Tech Stack:** Rust stable, édition 2024 ; `serde`, `serde_json`, `uuid` (v4, serde), `thiserror` ; serveur : `tokio`, `axum`, `tower-http` (limit), `rusqlite` (feature `bundled`), `jsonwebtoken`, `reqwest` (features `json`, `rustls-tls`, sans OpenSSL), `governor`, `tracing`, `tracing-subscriber`. Dev : `ed25519-dalek` (features `rand_core`, `pkcs8`), `rand`, `tower` (`util`).

**Spec:** `docs/superpowers/specs/2026-11-28-freetube-homesync-design.md`

Plans suivants (hors de celui-ci) : 2 client d'arrière-plan, 3 CI/releases/flake Nix, 4 rôle Ansible dans `vhome-infrastructure`.

## Global Constraints

- Aucune perte de données : en cas de doute (ligne illisible au milieu d'un fichier, entrée invalide), on **échoue**, on ne jette jamais en silence — un document jeté devient une suppression au diff suivant.
- Les documents FreeTube sont du JSON opaque : tous les champs, connus ou non, sont conservés tels quels.
- Aucun contenu d'entrée (titres, IDs de vidéos, réglages) dans les journaux.
- Chaque requête SQLite est filtrée par `user_id`.
- API versionnée sous `/v1/` ; `api_version: 1` dans `/v1/config`.
- Réglages jamais synchronisés (`LOCAL_ONLY_SETTINGS`) : `useProxy`, `proxyProtocol`, `proxyHostname`, `proxyPort`, `proxyUsername`, `proxyPassword`, `externalPlayer`, `externalPlayerExecutable`, `externalPlayerIgnoreWarnings`, `externalPlayerIgnoreDefaultArgs`, `externalPlayerCustomArgs`, `showAddedExternalPlayerCustomArgs`, `disableSmoothScrolling`, `hideToTrayOnMinimize`, `screenshotAskPath`, `screenshotFolderPath`, `backendFallback`, `backendPreference`, `proxyVideos`, `bounds`, `uiScale`.
- Tous les tests et builds tournent dans Docker via `scripts/cargo.sh`, jamais sur l'hôte.
- Commits : Conventional Commits en anglais, sans trailer d'attribution, locaux uniquement.

## Review Focus

1. Fichier `.db` contenant des lignes `$$indexCreated` / `$$indexRemoved` : elles doivent survivre à une réécriture (test en Task 1).
2. Même `videoId` avec des `_id` différents sur deux appareils : un seul document dans l'historique reconstruit, `_id` local conservé (test en Task 2).
3. Horloge d'un appareil en avance : `changed_at` est ramené à l'heure du serveur, sinon cet appareil gagnerait tous les conflits pour toujours (test en Task 5).
4. Push rejoué après un timeout réseau : idempotent, pas de double séquence (test en Task 5).
5. Ligne corrompue au **milieu** d'un `.db` : erreur, jamais ignorée ; seule une dernière ligne sans `\n` final (écriture en cours) est ignorée (test en Task 1).

---

## Structure des fichiers

```
Cargo.toml                         workspace (members = crates/*), resolver 3
scripts/cargo.sh                   cargo dans rust:1-bookworm, caches en volumes Docker
crates/core/src/lib.rs             re-exports
crates/core/src/nedb.rs            parse/serialize du format NeDB
crates/core/src/model.rs           Collection, EntryKey, Entries, FileKind, LOCAL_ONLY_SETTINGS
crates/core/src/extract.rs         fichier ⇄ entrées, par FileKind
crates/core/src/merge.rs           Change, Versioned, diff, apply_pulled, mass_deletions
crates/core/src/api.rs             types de requêtes/réponses partagés client/serveur
crates/core/examples/inspect.rs    vérification aller-retour sur de vrais fichiers
crates/server/src/{main,lib,config,store,auth,api}.rs
crates/server/tests/common/mod.rs  clé Ed25519 de test + fabrique de jetons
crates/server/tests/{api,convergence}.rs
Dockerfile
```

---

### Task 1: Workspace, script de test, format NeDB

**Files:**
- Create: `Cargo.toml`, `.gitignore` (`/target`), `scripts/cargo.sh`, `crates/core/Cargo.toml`, `crates/core/src/lib.rs`, `crates/core/src/nedb.rs`

**Interfaces:**
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq, Default)]
  pub struct Datafile { pub docs: BTreeMap<String, Value>, pub indexes: BTreeMap<String, Value> }
  #[derive(thiserror::Error, Debug, PartialEq)] pub enum NedbError { #[error("corrupt line {line}")] Corrupt { line: usize } }
  pub fn parse(text: &str) -> Result<Datafile, NedbError>
  pub fn serialize(d: &Datafile) -> String
  ```
  `docs` indexé par `_id`. `indexes` indexé par `fieldName` (valeur = l'objet complet de `$$indexCreated`).
- `scripts/cargo.sh <args…>` : `docker run --rm` de `rust:1-bookworm`, dépôt monté sur `/w`, volumes nommés `ftsync-registry` (`/usr/local/cargo/registry`) et `ftsync-target` (`/w/target`), `MSYS_NO_PATHCONV=1` pour Git Bash, puis `cargo "$@"`.

Règles de `parse` : une ligne JSON par ligne non vide, la dernière occurrence d'un `_id` gagne ; `{"$$deleted":true,"_id":X}` retire X ; `{"$$indexCreated":{…}}` ajoute/remplace l'index de ce `fieldName` ; `{"$$indexRemoved":"f"}` le retire. Document sans `_id` chaîne → `Corrupt`. Ligne illisible → `Corrupt`, **sauf** si c'est la dernière et que le texte ne finit pas par `\n` (écriture en cours) : elle est ignorée. `line` est 1-based.

`serialize` : index d'abord (ordre de `fieldName`), puis documents (ordre de `_id`), une ligne JSON compacte chacun, `\n` final.

- [x] **Step 1: Tests dans `nedb.rs` (`#[cfg(test)]`)**

```rust
#[test] fn last_line_wins_and_deleted_removes() {
    let d = parse("{\"_id\":\"a\",\"v\":1}\n{\"_id\":\"a\",\"v\":2}\n{\"_id\":\"b\"}\n{\"$$deleted\":true,\"_id\":\"b\"}\n").unwrap();
    assert_eq!(d.docs.len(), 1);
    assert_eq!(d.docs["a"]["v"], 2);
}
#[test] fn index_lines_survive_roundtrip() {
    let text = "{\"$$indexCreated\":{\"fieldName\":\"videoId\",\"unique\":true}}\n{\"_id\":\"a\"}\n";
    assert_eq!(parse(&serialize(&parse(text).unwrap())).unwrap(), parse(text).unwrap());
    assert!(serialize(&parse(text).unwrap()).starts_with("{\"$$indexCreated\""));
}
#[test] fn truncated_last_line_is_ignored() {
    assert_eq!(parse("{\"_id\":\"a\"}\n{\"_id\":\"b\",\"ti").unwrap().docs.len(), 1);
}
#[test] fn corrupt_middle_line_is_an_error() {
    assert_eq!(parse("{\"_id\":\"a\"}\nnot json\n{\"_id\":\"b\"}\n"), Err(NedbError::Corrupt { line: 2 }));
}
#[test] fn corrupt_last_line_with_newline_is_an_error() {
    assert_eq!(parse("{\"_id\":\"a\"}\nnot json\n"), Err(NedbError::Corrupt { line: 2 }));
}
#[test] fn unknown_fields_are_kept() {
    let d = parse("{\"_id\":\"a\",\"futureField\":{\"x\":[1,2]}}\n").unwrap();
    assert_eq!(d.docs["a"]["futureField"]["x"][1], 2);
}
```

- [x] **Step 2:** `scripts/cargo.sh test -p ftsync-core` → FAIL (fonctions absentes).
- [x] **Step 3:** Implémenter `parse` / `serialize` selon les règles ci-dessus.
- [x] **Step 4:** `scripts/cargo.sh test -p ftsync-core` → PASS ; `scripts/cargo.sh clippy --workspace --all-targets -- -D warnings` → aucun avertissement.
- [x] **Step 5:** `git add -A && git commit -m "feat(core): parse and serialize NeDB datafiles"`

---

### Task 2: Modèle et extraction fichier ⇄ entrées

**Files:**
- Create: `crates/core/src/model.rs`, `crates/core/src/extract.rs`

**Interfaces:**
- Consumes: `Datafile` (Task 1).
- Produces:
  ```rust
  #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
  #[serde(rename_all = "snake_case")]
  pub enum Collection { History, Playlists, PlaylistItems, Profiles, Subscriptions, Settings, SearchHistory }
  #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
  pub struct EntryKey { pub collection: Collection, pub parent: Option<String>, pub id: String }
  pub type Entries = BTreeMap<EntryKey, Value>;
  #[derive(Clone, Copy, PartialEq, Eq, Debug)]
  pub enum FileKind { History, Playlists, Profiles, Settings, SearchHistory }
  impl FileKind { pub const ALL: [FileKind; 5]; pub fn file_name(self) -> &'static str; pub fn collections(self) -> &'static [Collection] }
  pub const LOCAL_ONLY_SETTINGS: &[&str]; // liste exacte : Global Constraints
  pub fn extract(kind: FileKind, d: &Datafile) -> Entries
  pub fn rebuild(kind: FileKind, entries: &Entries, previous: &Datafile) -> Datafile
  ```
  Noms de fichiers : `history.db`, `playlists.db`, `profiles.db`, `settings.db`, `search-history.db`.

Règles (`parent` vaut `None` sauf mention) :

| FileKind | Entrées extraites | Reconstruction |
|---|---|---|
| History | `id = doc.videoId`, doc complet | un doc par `videoId` ; `_id` = celui du doc de `previous` ayant ce `videoId` s'il existe, sinon celui du doc |
| Playlists | `Playlists` : `id = _id`, doc sans `videos` ; `PlaylistItems` : `parent = _id de la playlist`, `id = playlistItemId`, doc de la vidéo | `videos` triées par (`timeAdded` numérique, absent = 0 ; puis `playlistItemId`) ; vidéos dont la playlist n'existe pas → abandonnées |
| Profiles | `Profiles` : `id = _id`, doc sans `subscriptions` ; `Subscriptions` : `parent = _id du profil`, `id = sub.id` | ordre de `previous` pour les abonnements déjà présents, nouveaux ajoutés à la fin triés par `name` puis `id` ; orphelins abandonnés |
| Settings | `id = _id`, sauf `LOCAL_ONLY_SETTINGS` | docs `LOCAL_ONLY_SETTINGS` de `previous` recopiés tels quels |
| SearchHistory | `id = _id` | — |

`rebuild` recopie toujours `previous.indexes`. Un doc sans la clé requise (`videoId`, `playlistItemId`, `sub.id`) dans un fichier valide : `extract` le **garde** sous `id = "_id:" + _id` pour ne rien perdre, et `rebuild` le réécrit tel quel.

- [x] **Step 1: Tests dans `extract.rs`**

```rust
#[test] fn roundtrip_is_identity_for_every_kind() { /* pour chaque FileKind, fixture inline réaliste :
    assert_eq!(extract(k, &rebuild(k, &extract(k, &d), &d)), extract(k, &d)); */ }
#[test] fn history_keeps_local_id_for_same_video() {
    // previous : {_id:"L", videoId:"v1"} ; entries : doc {_id:"R", videoId:"v1", watchProgress:42}
    // → rebuild contient exactement un doc, _id "L", watchProgress 42
}
#[test] fn playlist_items_sorted_by_time_added_and_orphans_dropped() {}
#[test] fn new_subscriptions_appended_after_existing_order() {}
#[test] fn local_only_settings_are_never_extracted_but_survive_rebuild() {
    // previous : bounds, proxyPort=9050, currentLocale="fr" ; extract → seul currentLocale ;
    // rebuild(entries vides) → bounds et proxyPort intacts, currentLocale absent
}
#[test] fn doc_without_video_id_is_kept() {}
```

- [x] **Step 2:** `scripts/cargo.sh test -p ftsync-core` → FAIL.
- [x] **Step 3:** Implémenter `model.rs` et `extract.rs` selon le tableau.
- [x] **Step 4:** `scripts/cargo.sh test -p ftsync-core` → PASS ; clippy propre.
- [x] **Step 5:** `git commit -m "feat(core): extract FreeTube entries and rebuild datafiles"`

---

### Task 3: Changements, diff, fusion, garde-fou suppressions

**Files:**
- Create: `crates/core/src/merge.rs`, `crates/core/src/api.rs`

**Interfaces:**
- Consumes: `EntryKey`, `Entries`, `Collection` (Task 2).
- Produces:
  ```rust
  #[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
  pub struct Change { pub id: Uuid, pub key: EntryKey, pub doc: Option<Value>, pub changed_at: i64, pub device_id: Uuid }
  #[derive(Clone, PartialEq, Debug)]
  pub struct Versioned { pub doc: Option<Value>, pub changed_at: i64, pub device_id: Uuid }
  impl Change { pub fn beats(&self, current: &Versioned) -> bool }   // (changed_at, device_id) strictement supérieur
  pub fn diff(base: &Entries, current: &Entries) -> Vec<(EntryKey, Option<Value>)>   // None = suppression ; docs égaux ignorés
  pub fn apply_pulled(entries: &mut Entries, changes: &[Change])                      // doc → insère/remplace, None → retire
  pub fn mass_deletions(base: &Entries, diff: &[(EntryKey, Option<Value>)], min_entries: usize, max_ratio: f64) -> Vec<Collection>
  // api.rs
  pub const API_VERSION: u32 = 1;
  #[derive(Serialize, Deserialize)] pub struct ServerInfo { pub issuer: String, pub client_id: String, pub api_version: u32 }
  #[derive(Serialize, Deserialize)] pub struct PushRequest { pub client_version: String, pub changes: Vec<Change> }
  #[derive(Serialize, Deserialize)] pub struct PushResponse { pub seq: i64, pub superseded: Vec<Change> }
  #[derive(Serialize, Deserialize)] pub struct PullResponse { pub changes: Vec<Change>, pub next: i64, pub more: bool }
  ```
  `changed_at` en millisecondes Unix. `mass_deletions` renvoie les collections où `base` a au moins `min_entries` entrées et où les suppressions dépassent `max_ratio` de celles-ci (le client utilisera 20 et 0.5).

- [x] **Step 1: Tests dans `merge.rs`**

```rust
#[test] fn later_change_beats_and_device_id_breaks_ties() {}
#[test] fn diff_reports_added_changed_deleted_only() {}
#[test] fn apply_pulled_then_diff_against_server_view_is_empty() {}
#[test] fn change_json_shape_is_stable() {
    // sérialise un Change et compare à la chaîne exacte :
    // {"id":"…","key":{"collection":"playlist_items","parent":"p1","id":"i1"},"doc":null,"changed_at":1764300000000,"device_id":"…"}
}
#[test] fn mass_deletion_flags_only_large_collections_over_ratio() {
    // 30 History supprimées sur 40 → [History] ; 5 sur 6 SearchHistory (< 20) → rien
}
```

- [x] **Step 2:** `scripts/cargo.sh test -p ftsync-core` → FAIL.
- [x] **Step 3:** Implémenter.
- [x] **Step 4:** PASS ; clippy propre.
- [x] **Step 5:** `git commit -m "feat(core): diff, last-write-wins merge and mass-deletion guard"`

---

### Task 4: Vérification sur de vrais fichiers FreeTube

**Files:**
- Create: `crates/core/examples/inspect.rs`

**Interfaces:**
- Consumes: `parse`, `serialize`, `extract`, `rebuild`, `FileKind::ALL`.
- `cargo run -p ftsync-core --example inspect -- <dossier>` : pour chaque fichier présent, affiche le nombre de docs, d'index et d'entrées par collection, puis vérifie `extract(rebuild(extract(d), d)) == extract(d)` et `parse(serialize(d)) == d`. Code de sortie 1 si une vérification échoue. N'écrit **rien** dans le dossier.

- [x] **Step 1:** Implémenter l'exemple.
- [x] **Step 2:** Copier (lecture seule) les `.db` de FreeTube Windows de Vianney dans un dossier temporaire **hors du dépôt**, FreeTube fermé : `mkdir -p /tmp/ft && cp "$APPDATA/FreeTube/"*.db /tmp/ft/`.
- [x] **Step 3:** `MSYS_NO_PATHCONV=1 docker run --rm -v ftsync-registry:/usr/local/cargo/registry -v "$PWD":/w -v /tmp/ft:/ft:ro -w /w rust:1-bookworm cargo run -p ftsync-core --example inspect -- /ft` → toutes les vérifications OK. Noter dans le message de commit (sans données personnelles) : présence d'index, présence de `timeAdded` sur les vidéos de playlist, forme de l'`_id` du profil principal. Si l'ordre des playlists ou la clé d'une entrée ne tient pas, corriger la règle de Task 2 avec un test avant de continuer.
- [x] **Step 4:** `rm -rf /tmp/ft` puis `git commit -m "feat(core): add inspect example for real FreeTube data"`

---

### Task 5: Stockage SQLite du serveur

**Files:**
- Create: `crates/server/Cargo.toml`, `crates/server/src/lib.rs`, `crates/server/src/store.rs`

**Interfaces:**
- Consumes: `Change`, `EntryKey`, `Versioned` (Task 3).
- Produces:
  ```rust
  pub struct Store { /* std::sync::Mutex<rusqlite::Connection> */ }
  #[derive(thiserror::Error, Debug)] pub enum StoreError { #[error(transparent)] Sqlite(#[from] rusqlite::Error), #[error("quota exceeded")] QuotaExceeded }
  pub struct PullPage { pub changes: Vec<Change>, pub next: i64, pub more: bool }
  pub struct PushOutcome { pub seq: i64, pub superseded: Vec<Change> }
  impl Store {
      pub fn open(path: &Path) -> Result<Self, StoreError>;      // WAL, synchronous=NORMAL, crée le schéma
      pub fn open_in_memory() -> Result<Self, StoreError>;
      pub fn user(&self, iss: &str, sub: &str) -> Result<i64, StoreError>;   // crée au besoin
      pub fn push(&self, user: i64, changes: &[Change], now_ms: i64, quota: usize) -> Result<PushOutcome, StoreError>;
      pub fn pull(&self, user: i64, since: i64, limit: usize) -> Result<PullPage, StoreError>;
  }
  ```

Schéma : `users(id INTEGER PRIMARY KEY, iss TEXT, sub TEXT, UNIQUE(iss, sub))` ; `seen(user_id, change_id TEXT, PRIMARY KEY(user_id, change_id))` ; `state(user_id, collection TEXT, parent TEXT NOT NULL DEFAULT '', key_id TEXT, doc TEXT NULL, changed_at INTEGER, device_id TEXT, change_id TEXT, seq INTEGER, PRIMARY KEY(user_id, collection, parent, key_id))`, index `(user_id, seq)` ; `counters(user_id PRIMARY KEY, seq INTEGER)`.

`push`, en une transaction : pour chaque change, ignorer si `change_id` est déjà dans `seen` ; sinon l'y ajouter, ramener `changed_at` à `min(changed_at, now_ms)`, puis si la ligne `state` n'existe pas ou que le change la `beats`, l'écrire avec `seq` = compteur + 1 ; sinon ajouter la ligne `state` actuelle (en `Change`) à `superseded`. Si le nombre de lignes `state` de l'utilisateur dépasse `quota` → rollback et `QuotaExceeded`. `PushOutcome.seq` = compteur après la transaction.

`pull` : lignes `state` de `user` avec `seq > since`, triées par `seq`, au plus `limit` ; `next` = plus grand `seq` renvoyé (ou `since` si aucune), `more` = il en reste.

- [ ] **Step 1: Tests dans `store.rs`**

```rust
#[test] fn push_then_pull_since_zero_returns_compacted_state() {}
#[test] fn replayed_push_is_idempotent() { /* même lot deux fois → seq inchangé, pull identique */ }
#[test] fn losing_change_is_returned_as_superseded() {}
#[test] fn future_timestamp_is_clamped_to_now() {
    // change à now+1h poussé, puis change à now+1 min d'un autre appareil → le second gagne
}
#[test] fn users_are_isolated() { /* user A ne voit jamais les lignes de B */ }
#[test] fn quota_exceeded_rolls_back_whole_batch() {}
#[test] fn pull_pages_with_limit_and_more_flag() {}
```

- [ ] **Step 2:** `scripts/cargo.sh test -p ftsync-server` → FAIL.
- [ ] **Step 3:** Implémenter.
- [ ] **Step 4:** PASS ; clippy propre.
- [ ] **Step 5:** `git commit -m "feat(server): SQLite store with per-user last-write-wins state"`

---

### Task 6: Vérification des jetons OIDC

**Files:**
- Create: `crates/server/src/auth.rs`, `crates/server/tests/common/mod.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct AuthConfig { pub issuer: String, pub audience: String, pub required_claim: Option<(String, String)> }
  pub struct Identity { pub iss: String, pub sub: String }
  #[derive(thiserror::Error, Debug)] pub enum AuthError { #[error("invalid token")] Invalid, #[error("forbidden")] Forbidden, #[error("jwks unavailable")] Jwks }
  pub struct Verifier { /* cfg, RwLock<JwkSet>, Option<jwks_uri>, reqwest::Client, dernier rafraîchissement */ }
  impl Verifier {
      pub async fn discover(cfg: AuthConfig, http: reqwest::Client) -> Result<Self, AuthError>; // {issuer}/.well-known/openid-configuration → jwks_uri
      pub fn with_jwks(cfg: AuthConfig, jwks: JwkSet) -> Self;                                   // tests, sans rafraîchissement
      pub async fn verify(&self, bearer: &str) -> Result<Identity, AuthError>;
  }
  // tests/common/mod.rs
  pub struct TestIdp { pub jwks: JwkSet, /* clé Ed25519 générée à l'exécution */ }
  impl TestIdp { pub fn new() -> Self; pub fn token(&self, claims: serde_json::Value) -> String }
  ```

Règles : algorithmes acceptés RS256/RS384/RS512/PS256/ES256/ES384/EdDSA uniquement (HS*, `none` → `Invalid`) ; `iss` exact, `aud` contient `audience`, `exp` obligatoire ; `kid` inconnu → un rafraîchissement du JWKS au plus toutes les 60 s, puis `Invalid`. `required_claim = (nom, valeur)` : le claim est égal à la valeur, ou est un tableau qui la contient, sinon `Forbidden`. Clé de test générée à chaque exécution (rien de secret dans le dépôt).

- [ ] **Step 1: Tests (`#[cfg(test)]` dans `auth.rs`, avec `TestIdp`)**

```rust
#[tokio::test] async fn valid_token_yields_identity() {}
#[tokio::test] async fn wrong_issuer_audience_or_expired_is_invalid() {}
#[tokio::test] async fn hs256_token_is_invalid() {}
#[tokio::test] async fn required_claim_missing_is_forbidden_and_array_member_passes() {
    // required_claim = ("groups","freetube") ; {"groups":["family","freetube"]} → Ok ; {"groups":["family"]} → Forbidden
}
```

- [ ] **Step 2:** `scripts/cargo.sh test -p ftsync-server` → FAIL.
- [ ] **Step 3:** Implémenter avec `jsonwebtoken::DecodingKey::from_jwk` et `Validation`.
- [ ] **Step 4:** PASS ; clippy propre.
- [ ] **Step 5:** `git commit -m "feat(server): verify OIDC bearer tokens against the issuer JWKS"`

---

### Task 7: API HTTP, limites, configuration, binaire

**Files:**
- Create: `crates/server/src/api.rs`, `crates/server/src/config.rs`, `crates/server/src/main.rs`, `crates/server/tests/api.rs`

**Interfaces:**
- Consumes: `Store` (Task 5), `Verifier` (Task 6), types de `ftsync_core::api` (Task 3).
- Produces:
  ```rust
  pub struct ServerConfig { pub bind: SocketAddr, pub db_path: PathBuf, pub issuer: String, pub client_id: String,
      pub audience: String, pub required_claim: Option<(String, String)>, pub max_body_bytes: usize, pub quota_entries: usize,
      pub rate_per_min_user: u32, pub rate_per_min_ip: u32, pub real_ip_header: Option<String> }
  impl ServerConfig { pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> }
  #[derive(Clone)] pub struct AppState { pub store: Arc<Store>, pub verifier: Arc<Verifier>, pub cfg: Arc<ServerConfig> /* + limiteurs */ }
  pub fn router(state: AppState) -> axum::Router
  ```

Variables d'environnement (défaut) : `FTSYNC_BIND` (`0.0.0.0:8080`), `FTSYNC_DB` (`/data/ftsync.sqlite3`), `FTSYNC_ISSUER` (obligatoire), `FTSYNC_CLIENT_ID` (obligatoire), `FTSYNC_AUDIENCE` (= client_id), `FTSYNC_REQUIRED_CLAIM` (`nom=valeur`, optionnel), `FTSYNC_MAX_BODY_BYTES` (8 388 608), `FTSYNC_QUOTA_ENTRIES` (500 000), `FTSYNC_RATE_PER_MIN_USER` (120), `FTSYNC_RATE_PER_MIN_IP` (300), `FTSYNC_REAL_IP_HEADER` (optionnel, ex. `X-Real-IP` ; sinon adresse du pair).

Routes :
- `GET /healthz` → 200 `ok` (anonyme)
- `GET /v1/config` → `ServerInfo` (anonyme)
- `POST /v1/changes` (`PushRequest`) → `PushResponse`
- `GET /v1/changes?since=<i64>&limit=<1..=5000, défaut 1000>` → `PullResponse`

Validation de chaque `Change` avant le store : `doc` est un objet JSON ou `null`, ≤ 65 536 octets sérialisé ; `key.id` et `key.parent` de 1 à 256 caractères ; `parent` présent si et seulement si la collection est `PlaylistItems` ou `Subscriptions` ; au plus 5 000 changes par push.

Codes : 400 validation, 401 jeton absent/`Invalid` (avec `WWW-Authenticate: Bearer`), 403 `Forbidden`, 413 corps ou lot trop gros, 429 limite de débit (IP vérifiée avant l'authentification, utilisateur après), 507 `QuotaExceeded`, 503 `Jwks`. Les appels au store passent par `spawn_blocking`. Journaux : méthode, route, statut, durée, `user_id` ; jamais le corps.

- [ ] **Step 1: Tests `crates/server/tests/api.rs` (via `tower::ServiceExt::oneshot`, `Store::open_in_memory`, `Verifier::with_jwks`)**

```rust
#[tokio::test] async fn healthz_and_config_are_anonymous() {}
#[tokio::test] async fn changes_without_token_is_401_with_www_authenticate() {}
#[tokio::test] async fn push_then_pull_roundtrip() {}
#[tokio::test] async fn invalid_change_is_400() { /* parent manquant sur PlaylistItems ; doc = tableau */ }
#[tokio::test] async fn oversized_body_is_413() {}
#[tokio::test] async fn user_rate_limit_is_429() { /* rate_per_min_user = 2, troisième requête → 429 */ }
#[test] fn config_from_env_defaults_and_required_vars() {}
```

- [ ] **Step 2:** `scripts/cargo.sh test -p ftsync-server` → FAIL.
- [ ] **Step 3:** Implémenter `config.rs`, `api.rs` (limite de corps via `tower_http::limit::RequestBodyLimitLayer`, débit via `governor` à clés), `main.rs` (`tracing_subscriber` JSON, `Verifier::discover`, `axum::serve` avec `into_make_service_with_connect_info`).
- [ ] **Step 4:** PASS ; clippy propre.
- [ ] **Step 5:** `git commit -m "feat(server): HTTP API with validation, limits and env config"`

---

### Task 8: Test de convergence à deux appareils et image Docker

**Files:**
- Create: `crates/server/tests/convergence.rs`, `Dockerfile`, `.dockerignore` (`target`, `.git`)

**Interfaces:**
- Consumes: tout ce qui précède (via le routeur HTTP, comme un vrai client).

Scénario du test : deux appareils A et B partent du même jeu de fichiers (fixtures inline : historique, une playlist, un profil avec abonnements, réglages dont `bounds`). En parallèle : A regarde v1 (nouveau `watchProgress`) et ajoute une vidéo à la playlist ; B supprime v2 de l'historique, ajoute un abonnement et change `bounds`. Chacun : `diff(base, actuel)` → push → pull depuis son `since` → `apply_pulled` → `rebuild`. Puis un second tour de pull pour chacun.

- [ ] **Step 1: Test**

```rust
#[tokio::test] async fn two_devices_converge_without_loss() {
    // pour chaque FileKind : extract(A) == extract(B)
    // v1.watchProgress = valeur de A ; v2 absent ; nouvel abonnement présent ; vidéo ajoutée présente
    // bounds de A et de B restent chacun les leurs
}
```

- [ ] **Step 2:** `scripts/cargo.sh test --workspace` → PASS (sinon corriger dans la task fautive, avec son test).
- [ ] **Step 3:** `Dockerfile` : étape build `rust:1-bookworm`, `cargo build --release -p ftsync-server --locked` ; étape finale `gcr.io/distroless/cc-debian12:nonroot`, binaire en `/usr/local/bin/ftsync-server`, `VOLUME /data`, `EXPOSE 8080`, `USER nonroot`.
- [ ] **Step 4:** `docker build -t ftsync-server:dev .` puis :
  ```sh
  docker run -d --name ftsync-smoke -e FTSYNC_ISSUER=https://idp.thevhome.com/auth/v1 -e FTSYNC_CLIENT_ID=freetube-homesync --tmpfs /data:uid=65532 ftsync-server:dev
  docker run --rm --network container:ftsync-smoke curlimages/curl -fsS http://127.0.0.1:8080/healthz
  docker rm -f ftsync-smoke
  ```
  Attendu : `ok` (la découverte OIDC ne dépend pas du client, seulement de l'émetteur public). Vérifier aussi qu'avec `FTSYNC_ISSUER=https://invalid.example` le conteneur quitte avec un message d'erreur clair et un code non nul.
- [ ] **Step 5:** `git commit -m "test(server): two-device convergence; build distroless image"`
