//! Blocking work that has no timeout of its own (a stat or read on a stalled
//! filesystem, such as a hard NFS mount) run on a helper thread, waited for
//! only until a deadline. The work can't be cancelled: a stuck helper runs on
//! past its caller, so callers keep later helpers from piling up behind it,
//! for example with `OneAtATime`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Instant;

/// Why `run_until` has no answer.
#[derive(Debug)]
pub enum HelperError {
    /// The deadline passed first.
    TimedOut,
    /// The helper thread could not be started.
    Spawn(std::io::Error),
    /// The work panicked.
    Panicked,
}

/// `work`'s result, run on a helper thread named `name` and waited for until
/// `deadline`. The helper holds `hold` (a slot that refuses later helpers
/// while this one runs) and drops it once `work` returns or panics, before it
/// answers, so a caller that has its answer may start the next helper at once.
/// A helper that starts at or past `deadline` runs nothing.
pub fn run_until<T: Send + 'static>(
    name: &str,
    deadline: Instant,
    hold: impl Send + 'static,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, HelperError> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            // A local, so a panic in `work` drops it before `tx`: the caller
            // sees the helper gone only once `hold` is let go.
            let hold = hold;
            // The caller gave up before this thread ran: start nothing nobody waits for.
            let result = (Instant::now() < deadline).then(work);
            drop(hold);
            let _ = tx.send(result);
        })
        .map_err(HelperError::Spawn)?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Some(result)) => Ok(result),
        Ok(None) | Err(RecvTimeoutError::Timeout) => Err(HelperError::TimedOut),
        // The helper ended without an answer: it panicked, which is no timeout.
        Err(RecvTimeoutError::Disconnected) => Err(HelperError::Panicked),
    }
}

/// A slot one helper at a time may hold, for work that would get stuck the
/// same way again: while a stuck helper holds it, later ones are refused
/// instead of adding another stuck thread each.
pub struct OneAtATime(AtomicBool);

impl OneAtATime {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// The slot, or `None` while another helper holds it.
    pub fn claim(&'static self) -> Option<Turn> {
        // `then`, not `then_some`: a Turn built for a refused claim would let go of
        // the holder's slot when dropped.
        (!self.0.swap(true, Ordering::AcqRel)).then(|| Turn(&self.0))
    }

    /// Whether a helper holds the slot.
    pub fn is_held(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Default for OneAtATime {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for OneAtATime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneAtATime").field("held", &self.is_held()).finish()
    }
}

/// A held `OneAtATime` slot, let go when dropped.
pub struct Turn(&'static AtomicBool);

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{promptly, wait_until};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn stalled_work_times_out_by_its_deadline() {
        static SLOT: OneAtATime = OneAtATime::new();
        // The work blocks until `release` is dropped, as a stat on a hung mount blocks.
        let (release, stalled) = mpsc::channel::<()>();
        let budget = Duration::from_millis(300);
        let (result, elapsed) = promptly(move || {
            let start = Instant::now();
            let result = run_until("test", start + budget, SLOT.claim().unwrap(), move || stalled.recv());
            (result, start.elapsed())
        });
        assert!(matches!(result, Err(HelperError::TimedOut)), "{result:?}");
        assert!(elapsed >= budget && elapsed < budget + Duration::from_millis(500), "took {elapsed:?}");
        drop(release);
        assert!(wait_until(100, || !SLOT.is_held()), "the stalled helper never let go");
    }

    #[test]
    fn a_stuck_helper_holds_its_slot_until_it_ends() {
        static SLOT: OneAtATime = OneAtATime::new();
        let (entered_tx, entered) = mpsc::channel::<()>();
        let (release, stalled) = mpsc::channel::<()>();
        let first = std::thread::spawn(move || {
            run_until("test", Instant::now() + Duration::from_secs(60), SLOT.claim().unwrap(), move || {
                let _ = entered_tx.send(());
                let _ = stalled.recv();
                1
            })
        });
        entered.recv_timeout(Duration::from_secs(5)).expect("the first helper never started");
        assert!(SLOT.claim().is_none(), "claimed while the first helper is stuck");
        assert!(SLOT.is_held(), "a refused claim let go of the stuck helper's slot");

        // Once it answers, the slot is already free.
        drop(release);
        assert_eq!(first.join().unwrap().unwrap(), 1);
        assert!(!SLOT.is_held(), "the slot outlived the answer");
        let turn = SLOT.claim().expect("free once the first helper answered");
        assert_eq!(run_until("test", Instant::now() + Duration::from_secs(60), turn, || 2).unwrap(), 2);
        assert!(!SLOT.is_held());
    }

    #[test]
    fn a_helper_past_its_deadline_runs_nothing() {
        static SLOT: OneAtATime = OneAtATime::new();
        let ran = Arc::new(AtomicBool::new(false));
        let result = run_until("test", Instant::now(), SLOT.claim().unwrap(), {
            let ran = ran.clone();
            move || ran.store(true, Ordering::SeqCst)
        });
        assert!(matches!(result, Err(HelperError::TimedOut)), "{result:?}");
        assert!(wait_until(100, || !SLOT.is_held()), "the helper never let go");
        assert!(!ran.load(Ordering::SeqCst), "the work ran past its deadline");
    }

    #[test]
    fn work_that_panics_is_no_timeout_and_lets_go() {
        static SLOT: OneAtATime = OneAtATime::new();
        let result = promptly(|| {
            run_until("test", Instant::now() + Duration::from_secs(60), SLOT.claim().unwrap(), || -> () {
                panic!("work")
            })
        });
        assert!(matches!(result, Err(HelperError::Panicked)), "{result:?}");
        assert!(!SLOT.is_held(), "the slot outlived the answer");
    }

    #[test]
    fn one_at_a_time_refuses_a_second_claim_until_the_first_is_dropped() {
        static SLOT: OneAtATime = OneAtATime::new();
        let turn = SLOT.claim().expect("free at first");
        for _ in 0..3 {
            assert!(SLOT.claim().is_none(), "claimed twice");
            assert!(SLOT.is_held(), "a refused claim let go of the holder's slot");
        }
        drop(turn);
        assert!(!SLOT.is_held() && SLOT.claim().is_some());
    }
}
