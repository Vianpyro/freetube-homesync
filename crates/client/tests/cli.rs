//! The `ftsync` binary end to end, against an isolated config directory and a dead server.
//! Unix only: it relies on `XDG_CONFIG_HOME` and `kill`, and elsewhere would touch the real
//! user configuration.
#![cfg(unix)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
    time::Duration,
};

use ftsync_client::{lock::lock_instance, state::Store};
use ftsync_core::model::Collection;

/// A home where nothing exists; `server` is written to config.toml when given.
fn home(server: Option<&str>) -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("cfg/freetube-homesync");
    fs::create_dir_all(&dir).unwrap();
    let mut conf = format!("data_dir = {:?}\npoll_secs = 1\n", t.path().join("ft"));
    if let Some(url) = server {
        conf.push_str(&format!("server_url = \"{url}\"\n"));
    }
    fs::write(dir.join("config.toml"), conf).unwrap();
    fs::create_dir_all(t.path().join("ft")).unwrap();
    t
}

fn ftsync(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ftsync"));
    c.env("XDG_CONFIG_HOME", home.join("cfg"))
        .env("HOME", home)
        .env("FTSYNC_LOCK_WAIT_MS", "300")
        .env_remove("RUST_LOG");
    c
}

fn run(home: &Path, args: &[&str]) -> Output {
    ftsync(home).args(args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Nothing listens there.
const DEAD: &str = "http://127.0.0.1:9";

#[test]
fn status_reads_without_a_server() {
    let t = home(Some(DEAD));
    let out = run(t.path(), &["status"]);
    assert!(out.status.success());
    let out = text(&out.stdout);
    assert!(out.contains("Serveur : http://127.0.0.1:9"), "{out}");
    assert!(out.contains("Dernière synchro : jamais"), "{out}");
}

fn config_dir(home: &Path) -> std::path::PathBuf {
    home.join("cfg/freetube-homesync")
}

#[test]
fn one_shot_commands_give_up_with_2_when_the_lock_stays_held() {
    let t = home(Some(DEAD));
    let _held = lock_instance(&config_dir(t.path())).unwrap();
    for args in [
        &["sync"][..],
        &["confirm-deletions"],
        &["logout"],
        &["login", DEAD],
    ] {
        let out = run(t.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            text(&out.stderr).contains("Une autre instance de ftsync est déjà en cours."),
            "{args:?}"
        );
    }
    assert!(
        run(t.path(), &["status"]).status.success(),
        "status never locks"
    );
}

#[test]
fn a_one_shot_command_waits_for_the_lock_and_then_succeeds() {
    let t = home(None);
    let held = lock_instance(&config_dir(t.path())).unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        drop(held);
    });
    let out = ftsync(t.path())
        .env("FTSYNC_LOCK_WAIT_MS", "20000")
        .arg("confirm-deletions")
        .output()
        .unwrap();
    releaser.join().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[test]
fn confirm_deletions_with_nothing_blocked_does_nothing() {
    let t = home(None);
    let out = run(t.path(), &["confirm-deletions"]);
    assert!(out.status.success());
    assert!(text(&out.stdout).contains("Aucune suppression bloquée."));
    assert!(!config_dir(t.path()).join("state.json").exists());
}

#[test]
fn confirm_deletions_names_the_blocked_collections() {
    let t = home(None);
    let store = Store {
        dir: config_dir(t.path()),
    };
    let (mut st, base) = store.load().unwrap();
    st.blocked.push(Collection::Playlists);
    store.save(&st, &base).unwrap();
    let out = run(t.path(), &["confirm-deletions"]);
    assert!(out.status.success());
    assert!(text(&out.stdout).contains("playlists"));
    assert!(store.load().unwrap().0.allow_deletions_once);
}

#[test]
fn commands_need_a_server() {
    let t = home(None);
    for cmd in ["sync", "run", "logout"] {
        let out = run(t.path(), &[cmd]);
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        assert!(text(&out.stderr).contains("ftsync login"), "{cmd}");
    }
}

#[test]
fn unreachable_server_is_an_error_for_sync_and_login() {
    let t = home(Some(DEAD));
    let out = run(t.path(), &["sync"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("unreachable"));
    let out = run(t.path(), &["login", DEAD]);
    assert_eq!(out.status.code(), Some(1));
    let out = run(t.path(), &["login", "http://example.com"]);
    assert!(text(&out.stderr).contains("server_url"));
}

#[test]
fn run_retries_and_stops_cleanly_on_sigterm() {
    let t = home(Some(DEAD));
    let child = ftsync(t.path())
        .arg("run")
        .env("RUST_LOG", "warn")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert!(text(&out.stderr).contains("synchronisation échouée"));
}

#[test]
fn run_skips_ticks_while_a_one_shot_command_holds_the_lock() {
    let t = home(Some(DEAD));
    let _held = lock_instance(&config_dir(t.path())).unwrap();
    let child = ftsync(t.path())
        .arg("run")
        .env("RUST_LOG", "debug")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    let err = text(&out.stderr);
    assert!(err.contains("tick ignoré"), "{err}");
    assert!(!err.contains("synchronisation échouée"), "{err}");
}
