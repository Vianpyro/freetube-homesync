//! The `run` loop: one tick under the instance lock, connecting first when needed, the
//! notices it shows once per streak, and the wait before the next tick.
use std::{future::Future, path::Path, time::Duration};

use ftsync_core::model::Collection;
use tokio::sync::watch;

use crate::app::{format_blocked, format_report, has_news};
use crate::datadir::DataDir;
use crate::engine::{Engine, EngineError, Report};
use crate::lock::{LockError, lock_instance};
use crate::probe::FreeTubeProbe;
use crate::server::SyncServer;
use crate::state::StateError;
use crate::sync::{Outcome, Phase, classify, next_delay, notice_once, tick};

/// What a tick produced; `None` when it was skipped.
pub type TickResult = Result<Option<(Phase, Report)>, TickError>;

#[derive(thiserror::Error, Debug)]
pub enum TickError {
    /// Not set up yet (no server configured, no FreeTube data directory): retried like a
    /// transient error, so `run` can start before `ftsync login` or FreeTube's first launch.
    #[error("{0}")]
    Setup(String),
    #[error(transparent)]
    Engine(#[from] EngineError),
}

/// A line for the user: standard output or standard error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Out(String),
    Err(String),
}

impl Line {
    /// On the terminal.
    pub fn show(self) {
        match self {
            Self::Out(text) => println!("{text}"),
            Self::Err(text) => eprintln!("{text}"),
        }
    }
}

/// What a connected `run` keeps between ticks.
pub struct Session<D: DataDir, S: SyncServer, P: FreeTubeProbe> {
    pub engine: Engine<D, S>,
    pub probe: P,
}

/// One tick of `run`, and the server it last tried (for the login notice).
pub trait Ticker {
    fn tick(&mut self) -> impl Future<Output = TickResult>;
    fn server(&self) -> Option<&str>;
}

/// Ticks until `stop` turns true (or its sender is gone), waiting `sleep(delay)` between
/// ticks: `poll` after a success, doubling after errors (see `next_delay`).
pub async fn run<F: Future<Output = ()>>(
    ticker: &mut impl Ticker,
    poll: Duration,
    mut stop: watch::Receiver<bool>,
    sleep: impl Fn(Duration) -> F,
    out: impl Fn(Line),
) {
    let (mut delay, mut notices) = (poll, Notices::default());
    while !*stop.borrow() {
        let result = ticker.tick().await;
        let outcome = outcome(&result);
        for line in announce(&mut notices, ticker.server(), &result, outcome) {
            out(line);
        }
        delay = next_delay(delay, outcome, poll);
        tokio::select! {
            () = sleep(delay) => {}
            changed = stop.changed() => if changed.is_err() { return },
        }
    }
}

/// How `run` treats a tick: the delay before the next one and the notices.
pub fn outcome(result: &TickResult) -> Outcome {
    match result {
        Ok(_) => Outcome::Success,
        Err(TickError::Setup(_)) => Outcome::Transient,
        Err(TickError::Engine(e)) => classify(e),
    }
}

/// One tick under the instance lock, connecting first if the previous attempts could not;
/// a failed tick keeps the session. `Ok(None)` when a one-shot command holds the lock.
///
/// # Errors
/// What `connect` or the tick returns; `Io` when the lock file cannot be used.
pub async fn locked_tick<D: DataDir, S: SyncServer, P: FreeTubeProbe>(
    lock_dir: &Path,
    session: &mut Option<Session<D, S, P>>,
    last: &mut Option<Phase>,
    connect: impl AsyncFnOnce() -> Result<Session<D, S, P>, TickError>,
) -> TickResult {
    let _lock = match lock_instance(lock_dir) {
        Ok(lock) => lock,
        Err(LockError::Busy) => {
            tracing::debug!("une autre commande ftsync est en cours : tick ignoré");
            return Ok(None);
        }
        Err(LockError::Io(e)) => return Err(EngineError::from(StateError::Io(e)).into()),
    };
    let ready = match session.take() {
        Some(s) => s,
        None => connect().await?,
    };
    let s = session.insert(ready);
    let (phase, report) = tick(&s.engine, &s.probe, *last).await;
    *last = Some(phase);
    Ok(Some((phase, report?)))
}

/// Which notices are on screen, so each shows once per streak.
#[derive(Default)]
pub struct Notices {
    setup: bool,
    login: bool,
    blocked: bool,
}

/// The lines a tick shows. A skipped tick shows nothing and leaves the streaks as they are:
/// it says nothing about the server or the files.
pub fn announce(
    notices: &mut Notices,
    server: Option<&str>,
    result: &TickResult,
    outcome: Outcome,
) -> Vec<Line> {
    if matches!(result, Ok(None)) {
        return Vec::new();
    }
    let mut lines: Vec<Line> = tick_line(result).map(Line::Out).into_iter().collect();
    lines.extend(setup_notice(notices, result));
    if let Err(TickError::Engine(e)) = result {
        tracing::warn!("synchronisation échouée : {e}");
    }
    if notice_once(&mut notices.login, outcome == Outcome::LoginRequired) {
        let url = server.unwrap_or("<adresse du serveur>");
        lines.push(Line::Err(format!(
            "Reconnexion requise : lancez `ftsync login {url}`."
        )));
    }
    let blocked = blocked_in(result);
    if notice_once(&mut notices.blocked, !blocked.is_empty()) {
        lines.push(Line::Out(format_blocked(blocked)));
    }
    lines
}

fn setup_notice(notices: &mut Notices, result: &TickResult) -> Option<Line> {
    let missing = match result {
        Err(TickError::Setup(why)) => Some(why),
        _ => None,
    };
    let first = notice_once(&mut notices.setup, missing.is_some());
    missing
        .filter(|_| first)
        .map(|why| Line::Err(format!("En attente : {why}")))
}

/// The line `run` prints for a tick, if it did anything.
pub fn tick_line(result: &TickResult) -> Option<String> {
    match result {
        Ok(Some((phase, report))) if has_news(report) => Some(format_report(*phase, report)),
        _ => None,
    }
}

/// The collections a tick found blocked.
pub fn blocked_in(result: &TickResult) -> &[Collection] {
    match result {
        Ok(Some((_, report))) => &report.blocked,
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque};

    use super::*;
    use crate::server::SyncError;

    const POLL: Duration = Duration::from_secs(30);

    /// Plays `script`, then stops `run`.
    struct Script {
        results: VecDeque<TickResult>,
        stop: watch::Sender<bool>,
    }

    impl Ticker for Script {
        async fn tick(&mut self) -> TickResult {
            let r = self.results.pop_front().unwrap();
            if self.results.is_empty() {
                self.stop.send(true).unwrap();
            }
            r
        }
        fn server(&self) -> Option<&str> {
            Some("https://s")
        }
    }

    fn lost_login() -> TickResult {
        Err(EngineError::Sync(SyncError::Unauthorized).into())
    }

    fn blocked() -> TickResult {
        let report = Report {
            blocked: vec![Collection::History],
            ..Report::default()
        };
        Ok(Some((Phase::Closed, report)))
    }

    fn quiet() -> TickResult {
        Ok(Some((Phase::Running, Report::default())))
    }

    async fn play(script: Vec<TickResult>) -> (Vec<u64>, Vec<Line>) {
        let (stop, rx) = watch::channel(false);
        let mut ticker = Script {
            results: script.into(),
            stop,
        };
        let delays = RefCell::new(Vec::new());
        let lines = RefCell::new(Vec::new());
        let sleep = |d: Duration| {
            delays.borrow_mut().push(d.as_secs());
            tokio::time::sleep(d)
        };
        run(&mut ticker, POLL, rx, sleep, |l| lines.borrow_mut().push(l)).await;
        (delays.into_inner(), lines.into_inner())
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_and_notices_once_per_streak() {
        let unreachable = || Err(EngineError::Sync(SyncError::Unreachable("x".into())).into());
        let setup = || Err(TickError::Setup("Aucun serveur".into()));
        let (delays, lines) = play(vec![
            setup(),
            setup(),
            unreachable(),
            quiet(),
            lost_login(),
            Ok(None),
            lost_login(),
            quiet(),
            lost_login(),
            blocked(),
            blocked(),
        ])
        .await;
        assert_eq!(
            delays,
            [60, 120, 240, 30, 900, 30, 900, 30, 900, 30, 30],
            "a skipped tick resets the wait like a success"
        );
        let login = Line::Err("Reconnexion requise : lancez `ftsync login https://s`.".into());
        let blocked = Line::Out(format_blocked(&[Collection::History]));
        assert_eq!(
            lines,
            [
                Line::Err("En attente : Aucun serveur".into()),
                login.clone(),
                login,
                blocked,
            ],
            "a skipped tick keeps the login streak; a quiet one ends it"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_tick_prints_its_report() {
        let report = Report {
            pulled: 2,
            ..Report::default()
        };
        let (_, lines) = play(vec![Ok(Some((Phase::Closed, report)))]).await;
        assert_eq!(
            lines,
            [Line::Out("Envoyés : 0, reçus : 2, écartés : 0.".into())]
        );
    }

    struct Forever;

    impl Ticker for Forever {
        async fn tick(&mut self) -> TickResult {
            Ok(None)
        }
        fn server(&self) -> Option<&str> {
            None
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stops_when_the_stop_sender_is_gone_or_already_stopped() {
        let (stop, rx) = watch::channel(false);
        drop(stop);
        run(&mut Forever, POLL, rx, tokio::time::sleep, drop).await;
        let (_stop, rx) = watch::channel(true);
        let ticks = RefCell::new(0);
        run(
            &mut Forever,
            POLL,
            rx,
            |_| async { *ticks.borrow_mut() += 1 },
            drop,
        )
        .await;
        assert_eq!(*ticks.borrow(), 0);
    }

    #[test]
    fn lines_show_on_their_stream() {
        Line::Out("out".into()).show();
        Line::Err("err".into()).show();
    }

    #[test]
    fn the_login_notice_names_a_placeholder_without_a_server() {
        let mut notices = Notices::default();
        let lines = announce(&mut notices, None, &lost_login(), Outcome::LoginRequired);
        assert_eq!(
            lines,
            [Line::Err(
                "Reconnexion requise : lancez `ftsync login <adresse du serveur>`.".into()
            )]
        );
    }

    #[test]
    fn tick_lines_and_blocked_lists() {
        let busy: TickResult = Ok(None);
        assert!(tick_line(&busy).is_none() && blocked_in(&busy).is_empty());
        let failed: TickResult = Err(EngineError::EpochChanged.into());
        assert!(tick_line(&failed).is_none() && blocked_in(&failed).is_empty());
        let idle: TickResult = Ok(Some((Phase::Closed, Report::default())));
        assert!(tick_line(&idle).is_none());
        let busy_day = Report {
            pushed: 1,
            blocked: vec![Collection::History],
            ..Report::default()
        };
        let result: TickResult = Ok(Some((Phase::Closed, busy_day)));
        assert_eq!(
            tick_line(&result).unwrap(),
            "Envoyés : 1, reçus : 0, écartés : 0."
        );
        assert_eq!(blocked_in(&result), [Collection::History]);
    }
}
