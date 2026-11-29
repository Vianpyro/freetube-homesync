//! One tick of the `run` loop and the pacing between ticks.
use std::time::Duration;

use crate::datadir::DataDir;
use crate::engine::{Engine, EngineError, Report};
use crate::probe::FreeTubeProbe;
use crate::server::{SyncError, SyncServer};

/// Longest wait between ticks after errors.
const MAX_DELAY: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Running,
    Closed,
}

/// FreeTube open: `observe` only. Closed: `apply`, which also observes first, so the moment
/// it closes the pending changes are written. `_last` is the previous tick's phase, kept for
/// callers that log transitions; the decision itself needs only the current state.
pub async fn tick<D: DataDir, S: SyncServer, P: FreeTubeProbe>(
    engine: &Engine<D, S>,
    probe: &P,
    _last: Option<Phase>,
) -> (Phase, Result<Report, EngineError>) {
    if probe.running() {
        (Phase::Running, engine.observe().await)
    } else {
        (Phase::Closed, engine.apply(probe).await)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Success,
    /// Network, server or local trouble that may pass.
    Transient,
    /// Only a new `ftsync login` helps.
    LoginRequired,
}

/// FreeTube starting between the probe and the write is not a failure.
pub fn classify<T>(result: &Result<T, EngineError>) -> Outcome {
    match result {
        Ok(_) | Err(EngineError::FreeTubeRunning) => Outcome::Success,
        Err(EngineError::Sync(SyncError::Unauthorized | SyncError::Forbidden)) => {
            Outcome::LoginRequired
        }
        Err(_) => Outcome::Transient,
    }
}

/// Success goes back to `poll`; transient errors double the wait up to 15 minutes; a lost
/// login waits the maximum.
pub fn next_delay(current: Duration, outcome: Outcome, poll: Duration) -> Duration {
    match outcome {
        Outcome::Success => poll,
        Outcome::Transient => current.saturating_mul(2).min(MAX_DELAY),
        Outcome::LoginRequired => MAX_DELAY,
    }
}

/// True once per streak of `LoginRequired`; `shown` remembers the streak.
pub fn notice_once(shown: &mut bool, outcome: Outcome) -> bool {
    let first = outcome == Outcome::LoginRequired && !*shown;
    *shown = outcome == Outcome::LoginRequired;
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datadir::DataDirError;
    use crate::state::StateError;

    const POLL: Duration = Duration::from_secs(30);

    #[test]
    fn backoff_doubles_and_resets() {
        let mut d = POLL;
        let mut seen = Vec::new();
        for _ in 0..7 {
            d = next_delay(d, Outcome::Transient, POLL);
            seen.push(d.as_secs());
        }
        assert_eq!(seen, [60, 120, 240, 480, 900, 900, 900]);
        assert_eq!(next_delay(d, Outcome::Success, POLL), POLL);
        assert_eq!(
            next_delay(Duration::MAX, Outcome::Transient, POLL),
            MAX_DELAY
        );
        assert_eq!(next_delay(POLL, Outcome::LoginRequired, POLL), MAX_DELAY);
    }

    #[test]
    fn errors_are_classified() {
        let ok: Result<Report, EngineError> = Ok(Report::default());
        assert_eq!(classify(&ok), Outcome::Success);
        let e = |e: EngineError| classify::<Report>(&Err(e));
        assert_eq!(e(EngineError::FreeTubeRunning), Outcome::Success);
        for s in [SyncError::Unauthorized, SyncError::Forbidden] {
            assert_eq!(e(s.into()), Outcome::LoginRequired);
        }
        for s in [
            SyncError::Unreachable("x".into()),
            SyncError::Server(500),
            SyncError::RateLimited,
            SyncError::Protocol,
        ] {
            assert_eq!(e(s.into()), Outcome::Transient);
        }
        assert_eq!(e(EngineError::EpochChanged), Outcome::Transient);
        assert_eq!(
            e(StateError::Corrupt.into()),
            Outcome::Transient,
            "local trouble is retried too"
        );
        assert_eq!(
            e(DataDirError::Missing("x".into()).into()),
            Outcome::Transient
        );
    }

    #[test]
    fn login_notice_is_shown_once_per_streak() {
        let mut shown = false;
        let seq = [
            Outcome::LoginRequired,
            Outcome::LoginRequired,
            Outcome::Transient,
            Outcome::LoginRequired,
            Outcome::Success,
        ];
        let got: Vec<_> = seq.iter().map(|o| notice_once(&mut shown, *o)).collect();
        assert_eq!(got, [true, false, false, true, false]);
    }
}
