//! The `ftsync` commands in process: a stub sync server, the mini-IdP, FreeTube's files in
//! memory and an in-memory keychain behind a test `Host`.
mod common;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::{MemDataDir, Stub, idp::*};
use ftsync_client::{
    app::NoDataDir,
    cli::{CliError, Cmd, Host, Paths, execute, exit_status},
    config::Config,
    daemon::{Line, Session, TickError, TickResult, locked_tick},
    datadir::{DataDir, DataDirError},
    engine::Engine,
    lock::lock_instance,
    probe::FreeTubeProbe,
    state::Store,
    sync::Phase,
};
use ftsync_core::{model::FileKind, nedb::Datafile};
use serde_json::json;
use uuid::Uuid;

/// FreeTube's files, shared between the test and the engines a command builds.
#[derive(Clone, Default)]
struct Shared(Arc<MemDataDir>);

impl DataDir for Shared {
    fn read_all(&self) -> Result<BTreeMap<FileKind, Datafile>, DataDirError> {
        self.0.read_all()
    }
    fn write_all(&self, files: &BTreeMap<FileKind, Datafile>) -> Result<(), DataDirError> {
        self.0.write_all(files)
    }
}

struct Fixed(bool);

impl FreeTubeProbe for Fixed {
    fn running(&self) -> bool {
        self.0
    }
}

#[derive(Default)]
struct TestHost {
    secrets: Mem,
    data: Shared,
    /// FreeTube's folder cannot be found.
    no_data: AtomicBool,
    running: bool,
    browser: Page,
    printed: Mutex<Vec<Line>>,
    /// How long `run` lasts (virtual time in paused tests).
    run_for: Duration,
    /// Whether each tick `run` reported was a `Setup` error.
    seen: Mutex<Vec<bool>>,
    /// The delays `run` asked to wait, which return at once; `run` stops after `stop_after` of
    /// them when it is not 0.
    sleeps: Mutex<Vec<Duration>>,
    stop_after: usize,
    wake: Arc<tokio::sync::Notify>,
}

impl TestHost {
    fn printed(&self) -> Vec<Line> {
        self.printed.lock().unwrap().clone()
    }
}

impl Host for TestHost {
    type Secrets = Mem;
    type Data = Shared;
    type Probe = Fixed;

    fn secret_store(&self, _url: &str) -> Mem {
        self.secrets.clone()
    }
    fn data_dir(&self, _config: &Config) -> Result<Shared, NoDataDir> {
        if self.no_data.load(Ordering::SeqCst) {
            return Err(NoDataDir::Missing("/nowhere".into()));
        }
        Ok(self.data.clone())
    }
    fn probe(&self, _config: &Config) -> Fixed {
        Fixed(self.running)
    }
    fn open_browser(&self, url: &str) -> bool {
        browser(&self.browser)(url)
    }
    fn print(&self, line: Line) {
        self.printed.lock().unwrap().push(line);
    }
    fn tick_seen(&self, result: &TickResult) {
        let setup = matches!(result, Err(TickError::Setup(_)));
        self.seen.lock().unwrap().push(setup);
    }
    fn sleep(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        let mut sleeps = self.sleeps.lock().unwrap();
        sleeps.push(delay);
        let last = sleeps.len() == self.stop_after;
        let (stop_after, wake) = (self.stop_after, self.wake.clone());
        async move {
            if stop_after == 0 {
                tokio::time::sleep(delay).await;
                return;
            }
            if last {
                wake.notify_one();
            }
            // Lets the task that turns the shutdown into a stop signal run.
            tokio::task::yield_now().await;
        }
    }
    fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static {
        let (run_for, wake, by_sleeps) = (self.run_for, self.wake.clone(), self.stop_after > 0);
        async move {
            if by_sleeps {
                wake.notified().await;
            } else {
                tokio::time::sleep(run_for).await;
            }
        }
    }
}

struct Dirs {
    _t: tempfile::TempDir,
    paths: Paths,
}

fn dirs(config: &str) -> Dirs {
    let t = tempfile::tempdir().unwrap();
    let (c, s) = (t.path().join("config"), t.path().join("state"));
    std::fs::create_dir_all(&c).unwrap();
    std::fs::write(c.join("config.toml"), config).unwrap();
    Dirs {
        paths: Paths::new(&c, &s, Duration::from_millis(50)),
        _t: t,
    }
}

/// Parses as a push response and as a pull response: the stub answers by path only.
const CHANGES: &str = r#"{"seq":1,"superseded":[],"changes":[],"next":0,"more":false}"#;

/// A sync server whose identity provider is the mini-IdP.
async fn server(issuer: &str) -> (Stub, String) {
    let stub = Stub::default();
    let info = json!({"issuer": issuer, "client_id": "ftsync", "api_version": 1});
    stub.reply("/v1/config", 200, &info.to_string());
    stub.reply("/v1/changes", 200, CHANGES);
    let url = stub.serve().await;
    (stub, url)
}

async fn run(cmd: Cmd, d: &Dirs, host: &TestHost) -> Result<String, CliError> {
    execute(cmd, &d.paths, host).await
}

/// `ftsync login`, on a callback port free right now: logins run in parallel tests.
async fn login(url: &str, d: &Dirs, host: &TestHost) -> Result<String, CliError> {
    let text = std::fs::read_to_string(&d.paths.config).unwrap();
    let mut table: toml::Table = toml::from_str(&text).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    table.insert("callback_port".into(), i64::from(port).into());
    std::fs::write(&d.paths.config, toml::to_string(&table).unwrap()).unwrap();
    let cmd = Cmd::Login {
        server_url: url.into(),
    };
    run(cmd, d, host).await
}

#[tokio::test]
async fn one_shot_commands_give_up_when_the_lock_stays_held() {
    let d = dirs("server_url = \"http://127.0.0.1:9\"");
    let _held = lock_instance(&d.paths.state).unwrap();
    let host = TestHost::default();
    for cmd in [
        Cmd::Sync,
        Cmd::ConfirmDeletions,
        Cmd::Logout,
        Cmd::Login {
            server_url: "http://127.0.0.1:9".into(),
        },
    ] {
        let code = exit_status(&run(cmd.clone(), &d, &host).await).0;
        assert_eq!(code, 2, "{cmd:?}");
    }
    let status = run(Cmd::Status, &d, &host).await.unwrap();
    assert!(status.contains("Serveur : http://127.0.0.1:9"), "{status}");
}

#[tokio::test]
async fn a_one_shot_command_waits_for_the_lock() {
    let mut d = dirs("");
    d.paths.lock_wait = Duration::from_secs(20);
    let held = lock_instance(&d.paths.state).unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    let out = run(Cmd::ConfirmDeletions, &d, &TestHost::default()).await;
    releaser.join().unwrap();
    assert_eq!(out.unwrap(), "Aucune suppression bloquée.");
}

#[tokio::test]
async fn login_then_sync_then_logout() {
    let (_idp, info) = idp().await;
    let (stub, url) = server(&info.issuer).await;
    let d = dirs("poll_secs = 7\n");
    let host = TestHost::default();

    let out = login(&format!("{url}/"), &d, &host).await;
    assert_eq!(out.unwrap(), format!("Connecté à {url}."));
    assert!(
        matches!(&host.printed()[..], [Line::Out(l)] if l.starts_with("Ouvrez ce lien pour vous connecter : http")),
        "{:?}",
        host.printed()
    );
    let config = Config::load(&d.paths.config).unwrap();
    assert_eq!(
        (config.server_url.as_deref(), config.poll_secs),
        (Some(&*url), 7)
    );
    assert_eq!(host.secrets.value().as_deref(), Some("rt-1"));

    host.data.0.put(
        FileKind::Settings,
        json!({"_id": "baseTheme", "value": "dark"}),
    );
    let out = run(Cmd::Sync, &d, &host).await.unwrap();
    assert_eq!(out, "Envoyés : 1, reçus : 0, écartés : 0.");
    let pushed = &stub.requests("/v1/changes")[0];
    assert_eq!(pushed.auth.as_deref(), Some("Bearer at-1"));
    assert!(pushed.body.contains("baseTheme"), "{}", pushed.body);
    let status = run(Cmd::Status, &d, &host).await.unwrap();
    assert!(!status.contains("Dernière synchro : jamais"), "{status}");

    let out = run(Cmd::Logout, &d, &host).await.unwrap();
    assert_eq!(out, "Déconnecté. L'état local est conservé.");
    assert_eq!(host.secrets.value(), None);
    let err = run(Cmd::Sync, &d, &host).await.unwrap_err();
    assert_eq!(err.to_string(), "not authorized, log in again");
}

#[tokio::test]
async fn a_taken_callback_port_says_how_to_fix_it() {
    let (_idp, info) = idp().await;
    let (_stub, url) = server(&info.issuer).await;
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let d = dirs(&format!("callback_port = {port}\n"));
    let err = run(Cmd::Login { server_url: url }, &d, &TestHost::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("changez `callback_port`"), "{err}");
}

#[tokio::test]
async fn commands_need_a_server_and_a_valid_url() {
    let d = dirs("");
    let host = TestHost::default();
    for cmd in [Cmd::Sync, Cmd::Logout] {
        let err = run(cmd.clone(), &d, &host).await.unwrap_err();
        assert!(err.to_string().contains("ftsync login"), "{cmd:?}: {err}");
    }
    let bad = Cmd::Login {
        server_url: "http://example.com".into(),
    };
    let err = run(bad, &d, &host).await.unwrap_err();
    assert!(err.to_string().contains("server_url"), "{err}");
}

#[tokio::test]
async fn sync_while_freetube_runs_writes_nothing() {
    let (_idp, info) = idp().await;
    let (_stub, url) = server(&info.issuer).await;
    let d = dirs(&format!("server_url = \"{url}\"\n"));
    let host = TestHost {
        secrets: Mem::with("rt-0"),
        running: true,
        ..TestHost::default()
    };
    let out = run(Cmd::Sync, &d, &host).await.unwrap();
    assert_eq!(out, "Envoyés : 0, reçus : 0, écartés : 0.");
    host.no_data.store(true, Ordering::SeqCst);
    let err = run(Cmd::Sync, &d, &host).await.unwrap_err();
    assert!(err.to_string().contains("/nowhere"), "{err}");
}

#[tokio::test]
async fn confirm_deletions_names_the_blocked_collections() {
    let d = dirs("");
    let store = d.paths.store();
    let (mut st, base) = store.load().unwrap();
    st.blocked.push(ftsync_core::model::Collection::Playlists);
    store.save(&st, &base).unwrap();
    let out = run(Cmd::ConfirmDeletions, &d, &TestHost::default()).await;
    assert_eq!(
        out.unwrap(),
        "La prochaine synchro supprimera dans : playlists."
    );
    let out = run(Cmd::Restore, &d, &TestHost::default()).await;
    assert_eq!(
        out.unwrap(),
        "La prochaine synchro récupère du serveur : playlists."
    );
    let out = run(Cmd::Restore, &d, &TestHost::default()).await;
    assert_eq!(out.unwrap(), "Aucune suppression bloquée.");
}

#[tokio::test(start_paused = true)]
async fn run_waits_for_a_server_and_stops_on_shutdown() {
    let d = dirs("");
    let host = TestHost {
        run_for: Duration::from_secs(3600),
        ..TestHost::default()
    };
    assert_eq!(run(Cmd::Run, &d, &host).await.unwrap(), "");
    assert_eq!(
        host.printed(),
        [Line::Err(
            "En attente : Aucun serveur configuré : lancez `ftsync login <url>`.".into()
        )],
        "once, though retried all along"
    );
}

#[tokio::test(start_paused = true)]
async fn run_waits_for_freetube_folder() {
    let d = dirs("server_url = \"http://127.0.0.1:9\"\n");
    let host = TestHost {
        run_for: Duration::from_secs(3600),
        no_data: AtomicBool::new(true),
        ..TestHost::default()
    };
    run(Cmd::Run, &d, &host).await.unwrap();
    let printed = host.printed();
    assert!(
        matches!(&printed[..], [Line::Err(l)] if l.contains("Dossier de données FreeTube introuvable")),
        "{printed:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn run_reports_every_tick_to_the_host() {
    let d = dirs("");
    let host = TestHost {
        run_for: Duration::from_secs(100),
        ..TestHost::default()
    };
    run(Cmd::Run, &d, &host).await.unwrap();
    assert_eq!(*host.seen.lock().unwrap(), [true, true]);
}

#[tokio::test(start_paused = true)]
async fn run_waits_through_the_host() {
    let d = dirs("");
    let host = TestHost {
        stop_after: 3,
        ..TestHost::default()
    };
    run(Cmd::Run, &d, &host).await.unwrap();
    let secs = |s| Duration::from_secs(s);
    assert_eq!(
        *host.sleeps.lock().unwrap(),
        [secs(60), secs(120), secs(240)]
    );
}

fn session(dir: &Path) -> Session<MemDataDir, common::StoreServer, Fixed> {
    Session {
        engine: Engine {
            data: MemDataDir::default(),
            server: common::StoreServer::new(Uuid::from_u128(1)),
            store: Store {
                dir: dir.to_owned(),
            },
            clock: || 1,
        },
        probe: Fixed(false),
    }
}

#[tokio::test]
async fn locked_tick_connects_once_and_skips_while_locked() {
    let t = tempfile::tempdir().unwrap();
    let (mut slot, mut last) = (None, None);
    let connects = Mutex::new(0);
    let failing = async || -> Result<_, TickError> {
        *connects.lock().unwrap() += 1;
        Err(TickError::Setup("not yet".into()))
    };
    let r = locked_tick(t.path(), &mut slot, &mut last, failing).await;
    assert!(matches!(r, Err(TickError::Setup(_))) && slot.is_none());

    let connect = async || {
        *connects.lock().unwrap() += 1;
        Ok(session(t.path()))
    };
    let r = locked_tick(t.path(), &mut slot, &mut last, connect).await;
    assert!(matches!(r, Ok(Some((Phase::Closed, _)))), "{r:?}");
    assert_eq!(last, Some(Phase::Closed));
    slot.as_ref()
        .unwrap()
        .engine
        .server
        .down
        .store(true, Ordering::SeqCst);
    let r = locked_tick(t.path(), &mut slot, &mut last, connect).await;
    assert!(
        r.is_err() && slot.is_some(),
        "a failed tick keeps the session"
    );
    assert_eq!(*connects.lock().unwrap(), 2);

    let _held = lock_instance(t.path()).unwrap();
    let r = locked_tick(t.path(), &mut slot, &mut last, connect).await;
    assert!(matches!(r, Ok(None)));
    assert_eq!(*connects.lock().unwrap(), 2);

    let file = t.path().join("f");
    std::fs::write(&file, "").unwrap();
    let r = locked_tick(&file, &mut slot, &mut last, connect).await;
    assert!(matches!(r, Err(TickError::Engine(_))));
}

#[tokio::test]
async fn logging_in_to_another_server_starts_over() {
    let (_idp, info) = idp().await;
    let (_a, a) = server(&info.issuer).await;
    let (_b, b) = server(&info.issuer).await;
    let d = dirs("");
    let host = TestHost::default();
    host.data.0.put(
        FileKind::Settings,
        json!({"_id": "baseTheme", "value": "dark"}),
    );
    login(&a, &d, &host).await.unwrap();
    run(Cmd::Sync, &d, &host).await.unwrap();
    let synced = || {
        let (state, base) = d.paths.store().load().unwrap();
        (state.first_sync_done, base.len())
    };
    assert_eq!(synced(), (true, 1));

    login(&a, &d, &host).await.unwrap();
    assert_eq!(synced(), (true, 1), "the same server keeps the state");
    login(&b, &d, &host).await.unwrap();
    assert_eq!(synced(), (false, 0));
    assert_eq!(d.paths.store().load().unwrap().0.cursor, 0);
}

#[tokio::test]
async fn login_checks_the_keychain_before_the_browser() {
    let (idp, info) = idp().await;
    let (_stub, url) = server(&info.issuer).await;
    let d = dirs("");
    let host = TestHost::default();
    host.secrets.read_only.store(true, Ordering::SeqCst);
    let err = login(&url, &d, &host).await.unwrap_err();
    assert_eq!(err.to_string(), "secret store: no keychain");
    assert!(host.printed().is_empty() && host.browser.lock().unwrap().is_none());
    assert!(idp.authorize_queries.lock().unwrap().is_empty());
    assert!(Config::load(&d.paths.config).unwrap().server_url.is_none());
}
