# freetube-homesync — Plan 4 : déploiement sur VHome

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Le serveur `ftsync-server` tourne sur le Dell derrière NPM à `https://freetube.thevhome.com`, réservé au LAN et au WireGuard, sauvegardé par restic, et le client `ftsync` de Vianney s'y synchronise avec ses vraies données FreeTube.

**Architecture:** L'image est publiée sur GHCR par un workflow GitHub Actions du dépôt `freetube-homesync`, et le paquet est rendu public, sur le modèle de `penny-game-api`. Dans `vhome-infrastructure`, un rôle `freetube_homesync` déploie l'image épinglée via Compose sur le réseau d'ingress `npm`, avec une sauvegarde SQLite cohérente avant restic. La configuration NPM et AdGuard reste manuelle et documentée dans le playbook, comme pour les autres stacks.

**Tech Stack:** GitHub Actions (`docker/build-push-action`, actions épinglées par SHA), GHCR ; Ansible (`community.docker.docker_compose_v2`), Compose ; `sqlite3` CLI (déjà installé sur le Dell par `nginx_manager`).

**Spec:** `docs/superpowers/specs/2026-11-28-freetube-homesync-design.md` — section « Déploiement VHome ».

Deux dépôts :
- `freetube-homesync`, branche `feat/deploy-vhome`, pour les tâches 1 et 2. Commit, push et merge par PR autorisés.
- `vhome-infrastructure` (`C:\Users\Vianney\Documents\VHome`), branche `feat/freetube-homesync` coupée depuis `origin/main`, pour les tâches 3 à 5. Commit et push autorisés, avec `git push -u origin <branche>` explicite.

## Global Constraints

- Aucun secret dans l'image ni dans le rôle. Le client OIDC `freetube-homesync` est public et existe déjà dans Rauthy LAN, avec la redirect URI `http://127.0.0.1:47821/callback`.
- Le conteneur tourne en non-root (`65532`) avec la racine en lecture seule (`read_only: true`), `cap_drop: [ALL]` et `no-new-privileges`, sans aucun port publié sur l'hôte (`expose` seulement). Il est joint au réseau externe `{{ ingress_network }}` (`npm`).
- Variables : `FTSYNC_ISSUER=https://idp.thevhome.com/auth/v1`, `FTSYNC_CLIENT_ID=freetube-homesync`, `FTSYNC_REAL_IP_HEADER=X-Real-IP` (NPM le fixe). Les autres gardent leurs valeurs par défaut.
- Le nom de projet Compose est épinglé (`name: freetube_homesync`), ce qui donne le volume `freetube_homesync_freetube-homesync-data`.
- Le style VHome s'applique : des commentaires « POURQUOI » en tête de chaque fichier et de chaque décision non évidente, et `ansible-lint` propre. Le lint et les déploiements passent par WSL Ubuntu, suivant la procédure de la mémoire « Running ansible from Windows ».
- Commits en Conventional Commits, en anglais, sans aucun trailer d'attribution IA.
- Les tests Rust tournent dans Docker via `scripts/cargo.sh`.

## Review Focus

1. **Sauvegarde :** la copie de SQLite en WAL doit être cohérente. On fait un `.backup` avant restic, jamais une simple copie de fichier (test en Task 4).
2. **Exposition :** le proxy host NPM doit avoir sa liste d'accès. Depuis Internet, via Cloudflare, la réponse doit être 403 (vérifié en Task 5).
3. **Démarrage avant Rauthy :** le serveur réessaie la découverte OIDC pendant environ 2 minutes. Si Rauthy n'est toujours pas là, `restart: unless-stopped` prend le relais (vérifié en Task 5).
4. **Volume renommé :** le nom de projet est épinglé, sinon Compose recréerait une base vide si le dossier changeait (Task 3).
5. **Première synchro réelle :** elle doit envoyer tout l'historique sans erreur et sans rien réécrire dans FreeTube (Task 5).

---

### Task 1: Sous-commande `healthcheck` du serveur

**Files:** Modify `crates/server/src/main.rs`; Create `crates/server/src/health.rs` (lib), test in `crates/server/tests/api.rs` or a new `tests/health.rs`.

**Interfaces — Produces:** `ftsync-server healthcheck` makes `GET http://127.0.0.1:<port de FTSYNC_BIND>/healthz` with a 3 s timeout. It exits 0 if the response is `200 ok`, and 1 otherwise, printing one line on stderr. Without this subcommand the distroless image can't have a Compose healthcheck, because it has no shell or curl. The logic goes in `pub async fn probe(addr: SocketAddr) -> bool` in the lib; main only dispatches.

- [ ] **Step 1: Tests** : `probe_ok_against_a_running_router`, `probe_fails_when_nothing_listens`, `probe_fails_on_non_200`.
- [ ] **Step 2–4:** RED → GREEN ; `scripts/cargo.sh test -p ftsync-server`, clippy, crapper < 10, mutator 0 survivant sur `health.rs`, dryer.
- [ ] **Step 5:** `docker build -t ftsync-server:dev .` puis `docker run --rm --entrypoint /usr/local/bin/ftsync-server ftsync-server:dev healthcheck` → code 1 (rien n'écoute) ; et avec un serveur lancé (`--network container:`) → code 0.
- [ ] **Step 6:** `git commit -m "feat(server): healthcheck subcommand for container health checks"`

---

### Task 2: Publication de l'image sur GHCR

**Files:** Create `.github/workflows/image.yml`.

The workflow runs on push to `main` and on `v*` tags, with permissions `contents: read` and `packages: write`. It uses `docker/setup-buildx-action`, `docker/login-action` (registry `ghcr.io`, `GITHUB_TOKEN`), `docker/metadata-action` and `docker/build-push-action`, all pinned by SHA with the version in a comment (the pals style). It runs `step-security/harden-runner` first.

The image is `ghcr.io/vianpyro/freetube-homesync-server`, with these tags:
- `main`;
- `sha-<7>`;
- `vX.Y.Z` on a tag.

Build cache via `type=gha`. Platform `linux/amd64`, which is what the Dell runs.

- [ ] **Step 1:** Écrire le workflow ; `docker run --rm -v "$(pwd -W):/repo" -w /repo rhysd/actionlint:latest` → aucun avertissement.
- [ ] **Step 2:** PR `feat/deploy-vhome` → `main` (avec la tâche 1), merge après CI verte ; le workflow publie.
- [ ] **Step 3 (Vianney, une fois):** GitHub → Packages → `freetube-homesync-server` → Package settings → Change visibility → **Public**.
- [ ] **Step 4:** Vérifier sans identifiant : `docker logout ghcr.io; docker pull ghcr.io/vianpyro/freetube-homesync-server:sha-<7>` → OK ; noter le tag `sha-<7>` pour la tâche 3.

---

### Task 3: Rôle Ansible `freetube_homesync`

**Files (VHome):**
- Create:
  - `roles/freetube_homesync/defaults/main.yml`
  - `roles/freetube_homesync/tasks/main.yml`
  - `roles/freetube_homesync/handlers/main.yml`
  - `roles/freetube_homesync/templates/compose.yml.j2`
  - `playbooks/freetube_homesync.yml`
- Modify:
  - `inventory/hosts.yml`: add the group `freetube_homesync_hosts` (Dell), with a comment block on the WAN exposure in the style of `actualbudget_hosts`.
  - `playbooks/site.yml`: import after `rauthy_idp.yml`, before `nginx_manager.yml`.

**Defaults:**
- `freetube_homesync_image`, pinned to `ghcr.io/vianpyro/freetube-homesync-server:sha-<7>`. The service owns data, so the pin follows the vaultwarden convention, not penny_game's.
- `freetube_homesync_project_dir: /opt/freetube_homesync`
- `freetube_homesync_issuer: https://idp.thevhome.com/auth/v1`
- `freetube_homesync_client_id: freetube-homesync`
- `freetube_homesync_cpu_limit: "0.5"`
- `freetube_homesync_memory_limit: 256m`

**Tasks** (mirror `roles/actualbudget`):
1. Make sure the ingress network exists.
2. Create the project dir.
3. Render `compose.yml` with mode 0644; it holds no secrets.
4. `docker_compose_v2` with `pull: always` and `remove_orphans: true`; `when: not ansible_check_mode`.
5. `flush_handlers`.
6. Wait for the container to be healthy through `docker_container_info`, 12 tries × 5 s.

**Compose:**
- `name: freetube_homesync`
- service `freetube-homesync`, `container_name: freetube-homesync`, `restart: unless-stopped`
- `user: "65532:65532"`, `read_only: true`, `cap_drop: [ALL]`, `security_opt: [no-new-privileges:true]`
- env: the three Global Constraints variables
- volume `freetube-homesync-data:/data`
- `expose: ["8080"]`, network `{{ ingress_network }}` (external)
- `healthcheck: test: ["CMD", "/usr/local/bin/ftsync-server", "healthcheck"]`, with an interval of 30 s and a start_period of 150 s, which covers the ~2 min OIDC discovery retry
- `cpus` and `mem_limit`
- json-file logging 10m × 3

**Playbook header**, written in the same style as `playbooks/actualbudget.yml`. It covers:
- the WAN exposure: the public Cloudflare wildcard, and the NPM access list as the only barrier;
- the manual steps before the first run:
  1. AdGuard: rewrite `freetube.thevhome.com` → `192.168.3.18`.
  2. NPM proxy host `freetube.thevhome.com` → `http://freetube-homesync:8080`, with the existing `*.thevhome.com` cert, the "LAN & WG Admins" access list, websockets off, and Force SSL.
  3. Rauthy: the `freetube-homesync` client already exists. It is public, with flows `authorization_code` + `refresh_token`, PKCE S256 and redirect `http://127.0.0.1:47821/callback`.
- `--ask-vault-pass` is needed because the Dell's vaulted group_vars load anyway; same reason as penny_game.

- [ ] **Step 1:** Écrire le rôle et le playbook.
- [ ] **Step 2:** Lint via WSL (copie temporaire du dépôt, `~/.lintvenv`) : `ansible-lint playbooks/freetube_homesync.yml roles/freetube_homesync` → 0 violation ; `ansible-playbook --syntax-check playbooks/freetube_homesync.yml`.
- [ ] **Step 3:** Rendu du template contrôlé hors ligne : `ansible -m template` local, ou rendu Jinja dans le venv, puis `docker compose -f <rendu> config` dans un conteneur `docker:cli` → valide.
- [ ] **Step 4:** `git commit -m "feat(freetube_homesync): deploy the FreeTube sync server behind NPM"`

---

### Task 4: Sauvegarde cohérente

**Files (VHome):** Modify `inventory/host_vars/vhome-delloptiplex/vars.yml` (`backup_pre_commands`), in the same style and with the same comments as the Actual Budget hook.

Hook (POSIX `sh`) :
```sh
FH_DATA=/var/lib/docker/volumes/freetube_homesync_freetube-homesync-data/_data
FH_DUMP={{ backup_dump_dir }}/freetube_homesync
if [ -f "$FH_DATA/ftsync.sqlite3" ]; then
    install -d -m 0700 "$FH_DUMP"
    sqlite3 "$FH_DATA/ftsync.sqlite3" ".backup \"$FH_DUMP/ftsync.sqlite3\""
else
    echo "restic: freetube_homesync data absent, skipping the FreeTube sync dump"
fi
```

- [ ] **Step 1:** Ajouter le hook avec ses commentaires : WAL et `synchronous=FULL`, pourquoi `.backup`, garde sur le fichier plutôt que sur le conteneur.
- [ ] **Step 2:** Vérifier le script dans un conteneur `alpine` + `sqlite` : créer une base en WAL avec des écritures en cours, lancer le hook rendu, ouvrir la copie (`PRAGMA integrity_check` → `ok`) ; et le cas « absent » → message et code 0.
- [ ] **Step 3:** Lint ; `git commit -m "feat(backup): consistent dump of the FreeTube sync database"`

---

### Task 5: Mise en service

- [ ] **Step 1:** Ouvrir la PR VHome `feat/freetube-homesync` → `main` ; la fusionner (Vianney a autorisé commit/push dans VHome ; pour la PR : demander si la fusion revient à Claude).
- [ ] **Step 2 (Vianney, UI):** les trois prérequis manuels du playbook (AdGuard, NPM, vérifier le client Rauthy).
- [ ] **Step 3:** Déploiement via WSL : `bw unlock` ouvert, agent SSH chargé par Vianney ; `ansible-playbook playbooks/freetube_homesync.yml --check --diff --vault-password-file scripts/vault-pass-bw.sh` puis sans `--check`. Si l'outil refuse l'accès SSH à Claude, Vianney lance les deux commandes et colle la sortie.
- [ ] **Step 4: Vérifications** (Review Focus 2–3) :
  - LAN : `curl -fsS https://freetube.thevhome.com/healthz` → `ok`, et `/v1/config` → issuer `https://idp.thevhome.com/auth/v1/`.
  - WAN : depuis un conteneur qui résout via `1.1.1.1` (comme dans `playbooks/actualbudget.yml`) → `403` de NPM.
  - Redémarrage : `docker restart rauthy-idp` puis `docker restart freetube-homesync` dans la minute → le serveur finit sain.
  - Sauvegarde : lancer `restic-backup` une fois (ou attendre la nuit) → le dump `freetube_homesync/ftsync.sqlite3` est présent dans le snapshot.
- [ ] **Step 5: Première vraie synchro (Vianney, Windows, FreeTube fermé)** :
  1. `ftsync logout`, puis supprimer l'ancienne config d'essai (`%APPDATA%\freetube-homesync\config.toml`, sans `data_dir`) et l'ancien état (`%LOCALAPPDATA%\freetube-homesync`).
  2. `ftsync login https://freetube.thevhome.com`, puis `ftsync sync`, puis `ftsync status` → historique envoyé, 0 en attente.
  3. Vérifier que les `.db` de FreeTube n'ont pas changé : leur empreinte avant et après doit être identique, puisque rien n'est à écrire au premier appareil.
- [ ] **Step 6:** Noter dans le README du dépôt `freetube-homesync` l'adresse du serveur VHome et la commande `login`. Mettre à jour les exigences de la spec si l'essai réel apprend quelque chose. Commit.
