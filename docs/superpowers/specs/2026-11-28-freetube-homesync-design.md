# freetube-homesync — conception

Date : 2026-11-28 · Statut : brouillon, en attente d'approbation

## Intention

FreeTube garde tout en local. Vianney l'utilise sur trois installations (Desktop
Windows 11, Desktop NixOS, laptop NixOS) et son historique, ses playlists, ses
abonnements et ses réglages divergent. Il veut aussi offrir le service à sa
famille (Windows, macOS, Linux), dont certains membres ont FreeTube ouvert sur
deux appareils **en même temps**.

L'amont ne le fera pas de sitôt : #370 est ouverte depuis 2019, « Low Priority »,
sans PR, et #9728 (dossier de bases personnalisé) a été refusée sur le principe.
Un mainteneur (absidue, janvier 2026, #370) accepterait au mieux une synchro
locale ou un serveur auto-hébergé. Ce projet vit donc **à côté** de FreeTube
officiel, sans fork, et pourra être présenté sur #370 comme preuve de concept.

## Objectifs

- Historique, playlists, profils/abonnements, historique de recherche et
  réglages transférables identiques sur tous les appareils d'un même compte.
- Fusion **entrée par entrée**, deux appareils ouverts en même temps inclus,
  suppressions propagées. **Aucune perte de données.**
- Un compte par personne, via un fournisseur OIDC (chez VHome : l'instance
  Rauthy « idp », `https://idp.thevhome.com/auth/v1` — publique depuis
  2026-08-09, inscription fermée, voir `playbooks/rauthy_idp.yml`).
- Installation par un non-technicien : un exécutable par OS, connexion dans le
  navigateur, puis invisible.
- Le serveur doit pouvoir être exposé sur Internet par d'autres que VHome, même
  si VHome le garde LAN-only.

## Non-objectifs (v1)

- Synchro en direct pendant que FreeTube tourne : FreeTube ne relit pas ses
  fichiers ; les changements de l'autre appareil arrivent au prochain lancement.
- `subscription-cache.db` (cache régénérable).
- FreeTube Android, mobile, interface web, partage entre comptes.
- Signature de code (SmartScreen / Gatekeeper : on documente le contournement).
- Fusion champ par champ à l'intérieur d'une entrée.
- Mode d'authentification sans IdP (jeton statique) — à rediscuter si #370 le
  demande.

## Anti-objectifs (échec même si « ça marche »)

- Un fichier `.db` corrompu, ou FreeTube qui démarre sur des données à moitié
  écrites.
- Une suppression fantôme : des entrées qui disparaissent partout parce qu'un
  appareil a lu un état incomplet.
- Des données envoyées ailleurs que sur le serveur choisi par l'utilisateur.
- Devoir patcher ou forker FreeTube.

## Contraintes (vérifiées dans le code FreeTube, branche `development`)

- Bibliothèque `@seald-io/nedb` : JSON délimité par lignes, écritures en
  ajout, `compactDatafileAsync()` réécrit le fichier ; une suppression est une
  ligne `{"$$deleted":true,"_id":…}`. Pour un même `_id`, la dernière ligne gagne.
- Le processus principal charge les bases **au démarrage** (`loadDatastores()`).
  Écrire les fichiers pendant que FreeTube tourne est donc inutile et dangereux.
- Fichiers et clés d'entrée :

  | Fichier | Clé de fusion | Remarques |
  |---|---|---|
  | `history.db` | `videoId` (pas `_id`) | `timeWatched`, `watchProgress`, `lastViewedPlaylist*` |
  | `playlists.db` | `_id` ; vidéos par `playlistItemId` | `protected` interdit la suppression ; `lastUpdatedAt` |
  | `profiles.db` | `_id` ; abonnements par `subscriptions[].id` | **aucun horodatage** |
  | `settings.db` | `_id` = nom du réglage, `{value}` | `_id: "bounds"` = fenêtre, jamais synchronisé |
  | `search-history.db` | `_id` | `lastUpdatedAt` |

- FreeTube définit déjà `NON_TRANSFERABLE_SETTINGS` (proxy, lecteur externe,
  dossiers de capture, `backendPreference`, etc.) : réutiliser cette liste, plus
  `bounds` et `uiScale`.
- Dossiers de données : Windows `%APPDATA%\FreeTube`, macOS
  `~/Library/Application Support/FreeTube`, Linux `~/.config/FreeTube`, Flatpak
  `~/.var/app/io.freetubeapp.FreeTube/config/FreeTube`, Windows portable (à côté
  de l'exe). Le chemin doit pouvoir être forcé dans la config.

## Approches considérées

1. **Lanceur** remplaçant le raccourci FreeTube (pull → lance → attend → push).
   Simple, mais un clic sur l'icône FreeTube habituelle saute la synchro.
2. **Programme d'arrière-plan** au démarrage de session. — **Choisie par
   Vianney.** Fonctionne quelle que soit la façon de lancer FreeTube et pousse
   les changements pendant l'utilisation.
3. **Fork de FreeTube** (ex. appliquer #9728 + synchro de dossier). Écarté : #9728
   ne fait que déplacer les fichiers, donc synchro de fichiers entiers (conflits
   en usage simultané), et un fork impose de recompiler et redistribuer chaque
   version pour trois OS.

Aussi écartés : Syncthing/Nextcloud sur le dossier (fichiers entiers, conflits),
freetube-sync de kruno (clés API, pas OIDC, dépôt Codeberg introuvable).

## Décisions

### Dépôt et découpage

Dépôt à part `freetube-homesync` (nom : choix de Claude, modifiable), workspace
Cargo en Rust :

- `core` : lecture/écriture NeDB, extraction des entrées, diff, fusion. Utilisé
  par le client et le serveur.
- `client` : programme d'arrière-plan avec icône dans la barre système.
- `server` : API HTTP + SQLite.

CI et releases sur le modèle de `Vianpyro/pals` (CI verte sur `main` → bump
SemVer par Conventional Commits → release) : binaires Windows, macOS
(x86_64 + aarch64) et Linux, image Docker du serveur sur GHCR, et un flake Nix
(paquet + module home-manager, pour `nixos-config`). Tests dans des conteneurs.

### Modèle de données

Une **entrée** = `(collection, clé)` → document JSON opaque. Les champs inconnus
sont conservés tels quels (FreeTube peut en ajouter). Les tableaux imbriqués
deviennent des entrées à part pour fusionner finement :

- playlist : une entrée « méta » (tout sauf `videos`) + une entrée par vidéo
  `(playlist _id, playlistItemId)` ; l'ordre est reconstruit par `timeAdded` si
  présent, sinon ordre d'arrivée (à vérifier sur fichiers réels) ;
- profil : une entrée méta + une entrée par abonnement `(profil _id, channel id)`.

Chaque changement porte : `id` (UUID, pour l'idempotence), `collection`, `clé`,
`document` ou `deleted`, `changed_at` (horloge de l'appareil, au moment de la
détection), `device_id`. Conflit : **le plus récent `changed_at` gagne**,
égalité départagée par `device_id`. Les suppressions sont des tombstones
conservées (raccourci v1 : jamais purgées ; à revoir si la base grossit).

### Détection des changements (client)

FreeTube n'horodate pas tout (profils), donc le client garde, par appareil, une
**base** : l'état exact après la dernière synchro réussie. Changements locaux =
diff(fichiers actuels, base). Lecture tolérante : une dernière ligne tronquée
(écriture en cours) est ignorée et relue au tour suivant.

### Cycle du client

- **FreeTube ouvert** : toutes les ~30 s, lit les fichiers (lecture seule),
  pousse le diff, met la base à jour. Récupère les changements distants et les
  **met en attente**, sans toucher aux fichiers.
- **FreeTube fermé** (détecté à la fermeture, et au démarrage du client) :
  pousse le diff restant, applique les changements en attente, écrit les
  fichiers.
- **Écriture sûre** : fichier compacté écrit à côté puis renommé (atomique),
  sauvegarde des N dernières versions de chaque `.db`, vérification juste avant
  et juste après que FreeTube ne tourne pas.
- **Garde-fou anti-suppression-fantôme** : si un processus FreeTube a démarré
  avant la fin de l'écriture, l'application est annulée (base remise à l'état
  d'avant) et refaite à la prochaine fermeture. Sinon FreeTube pourrait
  recompacter l'ancien fichier et le diff verrait des suppressions.
- **Garde-fou volume** : un diff qui supprime plus de X % d'une collection
  (fichier vide, mauvais dossier, réinstallation) n'est pas poussé
  automatiquement ; l'icône le signale et demande confirmation.
- Détection de FreeTube par nom de processus (`FreeTube.exe`, `FreeTube`,
  `freetube`, Flatpak), configurable.
- **Serveur injoignable** (hors de la maison, panne) : le client continue de
  détecter les changements locaux dans une file persistante, réessaie avec un
  délai croissant, et l'icône affiche « serveur injoignable depuis … ». Rien
  n'est perdu, quelle que soit la durée. (Choix de Claude.)

### Première synchro d'un appareil

Union : les entrées locales absentes du serveur sont poussées, les entrées du
serveur sont appliquées, en cas de conflit le serveur gagne. Pour Vianney, le
NixOS du Desktop est inscrit **en premier** et sert de source de vérité ; les
autres appareils le rejoignent ensuite.

### Serveur

- `POST /v1/changes` (lot, idempotent par `id`), `GET /v1/changes?since=<seq>`
  (séquence monotone par utilisateur ; `since=0` renvoie l'état compacté).
- `GET /v1/config` (non authentifié) : émetteur OIDC et `client_id`, pour que
  l'utilisateur ne tape que l'URL du serveur.
- `GET /healthz`.
- SQLite : une table de changements et une table d'état courant, toutes deux
  filtrées par utilisateur à **chaque** requête.
- Configuration par variables d'environnement : émetteur OIDC, audience,
  adresse d'écoute, chemin de la base, limites.

### Authentification

- OIDC générique (n'importe quel fournisseur), pas de code spécifique à Rauthy.
- Client public : code d'autorisation + PKCE avec redirection loopback
  (`http://127.0.0.1:<port>/callback`, RFC 8252). Le navigateur s'ouvre, on se
  connecte, c'est fini. Jeton de rafraîchissement dans le trousseau de l'OS.
- Serveur : vérifie la signature JWT via le JWKS de l'émetteur, `iss`, `aud`,
  `exp` ; l'identité est `(iss, sub)`.
- **Qui a le droit de synchroniser** : par défaut, tout compte que l'émetteur
  authentifie (suffisant chez VHome : inscription fermée). Option de config
  pour exiger un claim ou un groupe (ex. `groups` contient `freetube`), et la
  doc avertit qu'un IdP à inscription ouverte (Google, etc.) sans cette option
  fait du serveur un service ouvert. (Choix de Claude.)

### Versions et mises à jour

- v1 sans mise à jour automatique : l'icône signale « nouvelle version
  disponible » (dernière release GitHub) avec un lien. NixOS suit le flake.
  (Choix de Claude ; l'auto-update pourra venir plus tard.)
- Conséquence : l'API est versionnée dès le départ (`/v1/…`), le client envoie
  sa version, et le serveur reste compatible avec les anciens clients `v1`.
  Un changement de comportement de la fusion passe par une nouvelle version de
  format, jamais en silence.

### Exposition Internet (durcissement, actif par défaut)

TLS terminé par le reverse proxy ; seuls `/healthz` et `/v1/config` sont
anonymes ; taille de requête maximale ; limitation de débit par utilisateur et
par IP ; quota de stockage par utilisateur ; validation stricte du JSON ; aucun
contenu d'entrée dans les journaux ; image non-root, système de fichiers en
lecture seule sauf `/data`.

### Installation côté utilisateur

Premier lancement : l'utilisateur colle l'URL du serveur, le navigateur s'ouvre
sur la connexion, le client s'inscrit au démarrage de session (clé `Run` sous
Windows, LaunchAgent sous macOS, autostart XDG sous Linux ; module home-manager
sous NixOS). Icône : état, dernière synchro, « Synchroniser maintenant »,
« Quitter ». Avertissements SmartScreen / Gatekeeper documentés avec captures.

### Déploiement VHome (dans `vhome-infrastructure`, après la v1)

Rôle `freetube_homesync` sur le Dell, réseau d'ingress partagé, image GHCR
épinglée, données dans un volume couvert par la sauvegarde restic existante.
Proxy NPM `freetube.thevhome.com` (nom : choix de Claude) avec la liste d'accès
LAN & WG, comme `budget.thevhome.com` : chez VHome, tout le monde synchronise
depuis la maison (décision de Vianney). Le durcissement Internet reste actif
pour les autres opérateurs et comme seconde ligne ici. Hors de la maison, le
client met en file d'attente et rattrape au retour. Client OIDC public créé dans l'Admin UI
de Rauthy LAN (redirection loopback), comme les autres clients.

## Laissé au constructeur

- Choix des crates (HTTP, OIDC/JWT, icône système, trousseau, détection de
  processus), structure interne des modules.
- Intervalle de sondage, valeurs de X % et de N sauvegardes, limites et quotas.
- Format exact de l'API et schéma SQLite, dans le cadre ci-dessus.
- Vérifier sur de vrais fichiers FreeTube : ordre des vidéos de playlist,
  forme d'`MAIN_PROFILE_ID`, comportement d'un profil supprimé alors que ses
  abonnements sont modifiés ailleurs.
- Vérifier que Rauthy accepte une redirection loopback à port variable pour un
  client public ; sinon, port fixe.

## Exigences pour le client (plan 2), issues de la revue finale du plan 1

Le serveur et le cœur du plan 1 imposent ces règles au client ; elles sont
contractuelles.

- **Validation avant envoi** : chaque changement passe `Change::is_valid`
  (limites publiées dans `/v1/config`). Un changement refusé (`rejected` dans
  la réponse) est mis de côté et signalé dans l'icône — jamais renvoyé en
  boucle.
- **Lots** : découper les envois par octets (`max_body_bytes`) et par nombre
  (`max_changes_per_push`). La première synchro de Vianney (≈ 5 200 vidéos)
  est à la limite des 8 MiB par défaut.
- **Première synchro** : `first_sync_changes` (`changed_at = 0`, le serveur
  gagne), puis appliquer `superseded`. Cycle normal : `changes_from_diff`.
- **Ordre du cycle** : appliquer les changements tirés, reconstruire les
  fichiers seulement après un pull complet (`more == false`), écrire les
  fichiers, et seulement ensuite persister la base et le curseur. Les
  changements en attente n'entrent jamais dans la base avant l'écriture.
- **Curseur** : utiliser `PullResponse.next`, jamais `PushResponse.seq`. Si
  l'`epoch` change ou si le serveur répond `409 cursor_ahead`, remettre le
  curseur à 0 et refaire une union façon première synchro.
- **Émetteur** : l'`issuer` de `/v1/config` peut finir par `/` ; ne pas
  concaténer naïvement `/.well-known/…`.
- **401** : réessayer une fois (rotation de clés côté IdP) avant de demander
  une nouvelle connexion.
- **Playlists protégées** : ne jamais supprimer localement une playlist
  `protected` même si une tombstone arrive.

## Retours de l'application de bureau (plan 2b)

- **Texte des boîtes de dialogue** : tinyfiledialogs refuse tout message
  contenant `'` ou `"` (« INVALID MESSAGE WITH QUOTES ») et, sous Linux, passe le
  texte à zenity via un shell. Tout texte affiché, y compris les erreurs venant
  du serveur, passe donc par un unique assainisseur ; le serveur est une
  frontière de confiance.
- **Saisie masquée** : sous Linux, une boîte de saisie au défaut vide est
  masquée comme un mot de passe ; l'adresse du serveur est pré-remplie
  (`https://`).
- **Windows** : la boîte de saisie de l'adresse est une boîte de dialogue Win32
  native, car celle de tinyfiledialogs dépend de VBScript, que Microsoft
  désactive (plan 3). Le démarrage de session s'inscrit pour l'utilisateur courant
  seulement (HKCU), avec le chemin de l'exe : l'installer d'abord dans un
  dossier définitif.
- **Appareil déjà inscrit via le CLI** : l'application reprend sa config et son
  état sans rien redemander, mais ne s'inscrit pas d'elle-même au démarrage de
  session (case à cocher). Vérifié sur le Windows de Vianney le 2026-11-30.
- **NixOS** : le démarrage est géré par le module home-manager ;
  `FTSYNC_AUTOSTART_MANAGED=1` est posé par le paquet lui-même, pour qu'une
  instance lancée depuis le menu ne s'inscrive pas avec un chemin du store.

## Retours de la CI et des releases (plan 3)

- **Robot de release et protection de `main`** : `release.sh` pousse lui-même le
  commit de version avec `GITHUB_TOKEN` ; une règle qui exige un check ou une PR
  sur `main` bloque toutes les releases après la première. La règle est donc
  désactivée ; la CI tourne quand même sur chaque PR et chaque push.
- **Titre de PR** : il devient le sujet du commit de fusion et décide du bump ;
  il est vérifié par le même hook que les messages de commit (`pr-title.yml`).
- **« Latest » seulement avec les binaires** : la release est créée sans être
  « latest » et `binaries.yml` la promeut après l'upload, pour que le lien
  « dernière version » et l'avis de nouvelle version ne pointent jamais vers une
  page vide.
- **macOS** : app universelle (`lipo`) signée ad hoc (`codesign -s -`), sans
  identité ni notarisation : Apple Silicon refuse le code arm64 non signé ;
  Gatekeeper demande toujours « clic droit → Ouvrir ».
- **Wine** : celui de Debian bookworm (8.0) ne lance pas les binaires Rust
  récents (`bcryptprimitives.dll`) ; les tests propres à Windows sont compilés en
  CI mais exécutés seulement en local sous Wine 10.
- **Première release** : v0.1.0, le 2026-12-01, chaîne complète sans
  intervention (CI → Release → Binaries + Image).
