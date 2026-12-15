//! One readers-writer lock per project root, so that parallel host calls of a script cannot
//! change what another call's policy check has just looked at.
//!
//! A host call checks its policy against the file tree and then acts on the paths it resolved.
//! Without this lock a second call could rename or create entries in between (an ancestor that
//! turns out to be protected, a symlink swapped in) and the body would act on a tree the policy
//! never saw. Calls that change the tree or run programs take the lock exclusively, calls that
//! only read take it shared, and the lock is held from the policy check until the call is done.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often a bounded wait looks at its deadline and cancel flag.
const WAIT_SLICE: Duration = Duration::from_millis(5);

/// Why a bounded wait for the lock gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    /// The deadline passed first.
    Deadline,
    /// The cancel flag was set first.
    Cancelled,
}

#[derive(Debug, Default)]
struct State {
    readers: usize,
    writer: bool,
    /// Exclusive requests waiting. New shared requests queue behind them, so a steady stream of
    /// readers cannot starve a writer.
    waiting_writers: usize,
}

/// A readers-writer lock for one project root. Take it with [`shared`](Self::shared) (many
/// holders at once) or [`exclusive`](Self::exclusive) (one holder, no readers); the guard
/// releases it when dropped. The `_until` forms give up at a deadline or on cancel.
#[derive(Debug, Default)]
pub struct ProjectLock {
    state: Mutex<State>,
    changed: Condvar,
}

/// Released on drop.
#[derive(Debug)]
#[must_use = "the lock is released when the guard is dropped"]
pub struct SharedGuard<'a>(&'a ProjectLock);

/// Released on drop.
#[derive(Debug)]
#[must_use = "the lock is released when the guard is dropped"]
pub struct ExclusiveGuard<'a>(&'a ProjectLock);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Shared,
    Exclusive,
}

impl ProjectLock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits as long as it takes for a shared hold.
    pub fn shared(&self) -> SharedGuard<'_> {
        self.acquire(Mode::Shared, None).map(|()| SharedGuard(self)).unwrap_or_else(|_| unreachable!())
    }

    /// Waits as long as it takes for the exclusive hold.
    pub fn exclusive(&self) -> ExclusiveGuard<'_> {
        self.acquire(Mode::Exclusive, None).map(|()| ExclusiveGuard(self)).unwrap_or_else(|_| unreachable!())
    }

    /// Like [`shared`](Self::shared), giving up at `deadline` or when `cancel` is set.
    pub fn shared_until(&self, deadline: Instant, cancel: &AtomicBool) -> Result<SharedGuard<'_>, LockError> {
        self.acquire(Mode::Shared, Some((deadline, cancel))).map(|()| SharedGuard(self))
    }

    /// Like [`exclusive`](Self::exclusive), giving up at `deadline` or when `cancel` is set.
    pub fn exclusive_until(
        &self,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<ExclusiveGuard<'_>, LockError> {
        self.acquire(Mode::Exclusive, Some((deadline, cancel))).map(|()| ExclusiveGuard(self))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn acquire(&self, mode: Mode, limit: Option<(Instant, &AtomicBool)>) -> Result<(), LockError> {
        let mut state = self.state();
        if mode == Mode::Exclusive {
            state.waiting_writers += 1;
        }
        let result = loop {
            let free = match mode {
                Mode::Shared => !state.writer && state.waiting_writers == 0,
                Mode::Exclusive => !state.writer && state.readers == 0,
            };
            if free {
                break Ok(());
            }
            state = match limit {
                None => self.changed.wait(state).unwrap_or_else(PoisonError::into_inner),
                Some((deadline, cancel)) => {
                    if cancel.load(Ordering::SeqCst) {
                        break Err(LockError::Cancelled);
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break Err(LockError::Deadline);
                    }
                    self.changed
                        .wait_timeout(state, left.min(WAIT_SLICE))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        };
        if mode == Mode::Exclusive {
            state.waiting_writers -= 1;
        }
        match (&result, mode) {
            (Ok(()), Mode::Shared) => state.readers += 1,
            (Ok(()), Mode::Exclusive) => state.writer = true,
            // Readers that queued behind this request may go ahead now.
            (Err(_), Mode::Exclusive) => self.changed.notify_all(),
            (Err(_), Mode::Shared) => {}
        }
        result
    }
}

impl Drop for SharedGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.readers -= 1;
        if state.readers == 0 {
            self.0.changed.notify_all();
        }
    }
}

impl Drop for ExclusiveGuard<'_> {
    fn drop(&mut self) {
        self.0.state().writer = false;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use super::*;

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(50)
    }

    #[test]
    fn shared_holds_coexist() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let _a = lock.shared();
        let _b = lock.shared_until(soon(), &cancel).expect("a second reader");
    }

    #[test]
    fn an_exclusive_hold_excludes_everything_until_dropped() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let held = lock.exclusive();
        assert_eq!(lock.shared_until(soon(), &cancel).unwrap_err(), LockError::Deadline);
        assert_eq!(lock.exclusive_until(soon(), &cancel).unwrap_err(), LockError::Deadline);
        drop(held);
        drop(lock.exclusive_until(soon(), &cancel).expect("free again"));
        drop(lock.shared_until(soon(), &cancel).expect("free again"));
    }

    #[test]
    fn readers_exclude_a_writer() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let reader = lock.shared();
        assert_eq!(lock.exclusive_until(soon(), &cancel).unwrap_err(), LockError::Deadline);
        drop(reader);
        drop(lock.exclusive_until(soon(), &cancel).expect("no reader left"));
    }

    #[test]
    fn a_waiting_writer_is_not_starved_by_new_readers() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let reader = lock.shared();
        let (queued, queue_seen) = mpsc::channel();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                queued.send(()).unwrap();
                drop(lock.exclusive());
            });
            queue_seen.recv().unwrap();
            // Once the writer is waiting, a new reader must queue behind it.
            let mut refused = false;
            for _ in 0..200 {
                if lock.shared_until(Instant::now() + Duration::from_millis(5), &cancel).is_err() {
                    refused = true;
                    break;
                }
            }
            drop(reader);
            writer.join().unwrap();
            assert!(refused, "a reader overtook the waiting writer");
        });
    }

    #[test]
    fn a_wait_ends_on_cancel() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let _held = lock.exclusive();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                cancel.store(true, Ordering::SeqCst);
            });
            let far = Instant::now() + Duration::from_secs(60);
            assert_eq!(lock.shared_until(far, &cancel).unwrap_err(), LockError::Cancelled);
        });
    }

    #[test]
    fn writers_never_overlap_each_other_or_readers() {
        let lock = ProjectLock::new();
        let writers = AtomicUsize::new(0);
        let readers = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let (lock, writers, readers) = (&lock, &writers, &readers);
                scope.spawn(move || {
                    for _ in 0..200 {
                        if n % 2 == 0 {
                            let _guard = lock.exclusive();
                            assert_eq!(writers.fetch_add(1, Ordering::SeqCst), 0, "two writers");
                            assert_eq!(readers.load(Ordering::SeqCst), 0, "a reader beside a writer");
                            writers.fetch_sub(1, Ordering::SeqCst);
                        } else {
                            let _guard = lock.shared();
                            readers.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(writers.load(Ordering::SeqCst), 0, "a writer beside a reader");
                            readers.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
    }
}
