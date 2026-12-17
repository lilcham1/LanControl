//! One blocking call (such as a native file dialog) on its own thread, with
//! a result the UI polls each frame.

use crate::log_error;
use crossbeam_channel::{Receiver, TryRecvError, bounded};

/// A call in progress. Dropping it abandons the result; the thread ends when
/// the call does.
pub struct Background<T>(Receiver<T>);

impl<T: Send + 'static> Background<T> {
    /// Runs `work` on a new thread, then `done` (e.g. to ask for a repaint).
    /// `None` if the thread cannot be started (logged).
    pub fn start(
        name: &str,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce() + Send + 'static,
    ) -> Option<Background<T>> {
        let (tx, rx) = bounded(1);
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            let _ = tx.send(work());
            done();
        });
        match spawned {
            Ok(_) => Some(Background(rx)),
            Err(e) => {
                log_error!("cannot start the {name} thread: {e}");
                None
            }
        }
    }

    /// `None` while the call runs, then once `Some(Some(result))`.
    /// `Some(None)`: it ended without a result (it panicked).
    pub fn poll(&self) -> Option<Option<T>> {
        match self.0.try_recv() {
            Ok(v) => Some(Some(v)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn polling_does_not_wait_and_then_gives_the_result() {
        let (go, wait) = bounded::<()>(1);
        let (done_tx, done) = bounded::<()>(1);
        let b = Background::start(
            "test",
            move || {
                let _ = wait.recv();
                7
            },
            move || {
                let _ = done_tx.send(());
            },
        )
        .unwrap();
        assert_eq!(b.poll(), None, "still running: no wait, no result");
        go.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(b.poll(), Some(Some(7)));
    }

    #[test]
    fn a_call_that_ends_without_a_result_is_reported() {
        let (tx, rx) = bounded::<u8>(1);
        drop(tx);
        assert_eq!(Background(rx).poll(), Some(None));
    }
}
