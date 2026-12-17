//! Test-only stall hook (cargo feature `stall-test`, never in default
//! features). Once armed, the first outbound packet after the given time
//! makes `divert-out` block forever inside its busy window, as a deadlocked
//! router thread would, so the watchdog and fail-open can be exercised live.

use super::Shared;
use crate::log_error;
use std::sync::OnceLock;
use std::thread;
use std::time::Instant;

/// How the stalled thread blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Holds no lock and parks: only `divert-out` is stuck; the other
    /// router threads stay healthy.
    Park,
    /// Holds the flow table and parks (the field deadlock): `divert-in` and
    /// `divert-hold` then block on it too.
    HoldFlows,
}

static ARMED: OnceLock<(Instant, Mode)> = OnceLock::new();
static BEGAN: OnceLock<Instant> = OnceLock::new();

/// Arms the stall for the first outbound packet at or after `at`. Once only.
pub fn arm(at: Instant, mode: Mode) {
    let _ = ARMED.set((at, mode));
}

/// When `divert-out` stalled, if it did.
pub fn began_at() -> Option<Instant> {
    BEGAN.get().copied()
}

/// Called by `divert-out` for each packet, inside its busy window.
pub(super) fn maybe_stall(shared: &Shared) {
    let Some(&(at, mode)) = ARMED.get() else { return };
    let now = Instant::now();
    if now < at || BEGAN.set(now).is_err() {
        return;
    }
    // Write this (and anything deferred) now: the deferred lines of a thread
    // that never ends its batch are never written.
    crate::logging::defer_end();
    log_error!("STALL TEST: divert-out stall begins ({mode:?}); blocking forever inside its busy window");
    let _flows = (mode == Mode::HoldFlows).then(|| shared.flows());
    loop {
        thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn armed_stall_blocks_holding_flows_and_records_its_start() {
        let shared = std::sync::Arc::new(Shared::new(Vec::new()));
        maybe_stall(&shared); // not armed yet: returns
        assert_eq!(began_at(), None);
        arm(Instant::now(), Mode::HoldFlows);
        let s = shared.clone();
        let t = thread::spawn(move || maybe_stall(&s));
        let t0 = Instant::now();
        while began_at().is_none() && t0.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(began_at().is_some());
        thread::sleep(Duration::from_millis(50));
        assert!(shared.flows.try_lock().is_err(), "stalled thread holds flows");
        assert!(!t.is_finished(), "blocked forever (detached at test end)");
        maybe_stall(&shared); // once only: a second packet passes
    }
}
