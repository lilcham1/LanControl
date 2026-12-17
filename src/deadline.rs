//! Waiting with a time limit: joins and locks that give up instead of
//! hanging on a stuck thread. Used on every stop, drop and swap path.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockWriteGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);
/// Lock waits: yield this long first (packet threads hold the flow table
/// for microseconds, so a miss usually clears at once)...
const SPIN_FOR: Duration = Duration::from_micros(100);
/// ...then sleep this much per try...
const SHORT_SLEEP: Duration = Duration::from_micros(250);
/// ...until this long has passed; after that something is stuck and the
/// wait backs off to [`POLL`].
const SHORT_FOR: Duration = Duration::from_millis(10);

/// How to wait before the next try of a busy lock, `waited` into the wait:
/// `None` = just yield the CPU. A plain 5 ms sleep per miss used to delay
/// the engine's decision for a held first packet (budget 15 ms) by a whole
/// sleep whenever a packet thread had the flow table at that instant.
fn lock_pause(waited: Duration) -> Option<Duration> {
    if waited < SPIN_FOR {
        None
    } else if waited < SHORT_FOR {
        Some(SHORT_SLEEP)
    } else {
        Some(POLL)
    }
}

fn pause(started: Instant) {
    match lock_pause(started.elapsed()) {
        None => thread::yield_now(),
        Some(d) => thread::sleep(d),
    }
}

/// Joins `t` if it finishes before `deadline`; otherwise detaches it
/// (drops the handle; the thread keeps running) and returns `None`.
pub fn join_until<T>(t: JoinHandle<T>, deadline: Instant) -> Option<thread::Result<T>> {
    while !t.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(POLL);
    }
    Some(t.join())
}

/// [`join_until`] with a duration.
pub fn join_within<T>(t: JoinHandle<T>, wait: Duration) -> Option<thread::Result<T>> {
    join_until(t, Instant::now() + wait)
}

/// Locks `m` if it becomes free before `deadline` (a poisoned lock is
/// taken anyway); `None` if it stayed held.
pub fn lock_until<T>(m: &Mutex<T>, deadline: Instant) -> Option<MutexGuard<'_, T>> {
    let started = Instant::now();
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => pause(started),
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

/// [`lock_until`] with a duration.
pub fn lock_within<T>(m: &Mutex<T>, wait: Duration) -> Option<MutexGuard<'_, T>> {
    lock_until(m, Instant::now() + wait)
}

/// Write-locks `l` if it becomes free within `wait` (poisoned is taken).
pub fn write_within<T>(l: &RwLock<T>, wait: Duration) -> Option<RwLockWriteGuard<'_, T>> {
    let started = Instant::now();
    let deadline = started + wait;
    loop {
        match l.try_write() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => pause(started),
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A thread blocked forever on a mutex another thread holds.
    fn blocked_thread() -> (MutexGuard<'static, ()>, JoinHandle<()>) {
        let m: &'static Mutex<()> = Box::leak(Box::new(Mutex::new(())));
        let held = m.lock().unwrap();
        let t = thread::spawn(move || {
            let _g = m.lock();
        });
        (held, t)
    }

    #[test]
    fn join_gives_up_on_a_thread_blocked_on_a_held_mutex() {
        let (held, t) = blocked_thread();
        let t0 = Instant::now();
        assert!(join_within(t, Duration::from_millis(100)).is_none());
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(2), "{took:?}");
        drop(held); // the detached thread can now finish
    }

    #[test]
    fn join_returns_a_finished_thread() {
        let t = thread::spawn(|| 42);
        assert_eq!(join_within(t, Duration::from_secs(5)).unwrap().unwrap(), 42);
        let p = thread::spawn(|| panic!("x"));
        assert!(join_within(p, Duration::from_secs(5)).unwrap().is_err());
    }

    #[test]
    fn lock_gives_up_while_held_and_succeeds_when_free() {
        let m = Arc::new(Mutex::new(1));
        let m2 = m.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            let _g = m2.lock().unwrap();
            tx.send(()).unwrap();
            let _ = go_rx.recv();
        });
        rx.recv().unwrap();
        assert!(lock_within(&m, Duration::from_millis(50)).is_none());
        go_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(*lock_within(&m, Duration::from_millis(50)).unwrap(), 1);
    }

    #[test]
    fn write_gives_up_while_read_held() {
        let l = RwLock::new(0);
        let r = l.read().unwrap();
        assert!(write_within(&l, Duration::from_millis(30)).is_none());
        drop(r);
        *write_within(&l, Duration::from_millis(30)).unwrap() = 3;
        assert_eq!(*l.read().unwrap(), 3);
    }

    #[test]
    fn lock_waits_yield_then_sleep_briefly_then_back_off() {
        assert_eq!(lock_pause(Duration::ZERO), None);
        assert_eq!(lock_pause(Duration::from_micros(99)), None);
        assert_eq!(lock_pause(Duration::from_micros(100)), Some(SHORT_SLEEP));
        assert_eq!(lock_pause(Duration::from_millis(9)), Some(SHORT_SLEEP));
        assert_eq!(lock_pause(Duration::from_millis(10)), Some(POLL));
    }

    #[test]
    fn briefly_held_lock_is_taken_well_before_a_poll_period() {
        // A holder that lets go after ~1 ms: the waiter gets in long before
        // the old 5 ms sleep would have ended (generous bound for CI noise).
        let m = Arc::new(Mutex::new(()));
        let m2 = m.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = thread::spawn(move || {
            let g = m2.lock().unwrap();
            tx.send(Instant::now()).unwrap();
            thread::sleep(Duration::from_millis(1));
            drop(g);
        });
        rx.recv().unwrap();
        let t0 = Instant::now();
        assert!(lock_within(&m, Duration::from_secs(1)).is_some());
        holder.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(50), "{:?}", t0.elapsed());
    }

    #[test]
    fn poisoned_lock_is_taken() {
        let m = Arc::new(Mutex::new(5));
        let m2 = m.clone();
        let _ = thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert_eq!(*lock_within(&m, Duration::from_millis(10)).unwrap(), 5);
    }
}
