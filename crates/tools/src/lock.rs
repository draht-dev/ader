//! One readers-writer lock per project root, so that parallel host calls of a script cannot
//! change what another call's policy check has just looked at.
//!
//! A host call checks its policy against the file tree and then acts on the paths it resolved.
//! Without this lock a second call could rename or create entries in between (an ancestor that
//! turns out to be protected, a symlink swapped in) and the body would act on a tree the policy
//! never saw. Calls that change the tree or run programs take the lock exclusively, calls that
//! only read take it shared, and the lock is held from the policy check until the call is done.
//!
//! The lock is shared by every [`ProjectLock::for_root`] caller in this process for the same
//! canonical root, so two `ToolHost`s on one project exclude each other. It does not exclude
//! other processes: two `ader` processes (or a user's editor) on the same tree are not covered.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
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

/// When a bounded wait gives up.
#[derive(Clone, Copy)]
struct Limit<'a> {
    deadline: Instant,
    cancel: &'a AtomicBool,
    stop: Option<&'a AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Shared,
    Exclusive,
}

/// The locks of the project roots in use. Entries are weak, so a root's lock is dropped with its
/// last holder.
static REGISTRY: Mutex<Option<HashMap<PathBuf, Weak<ProjectLock>>>> = Mutex::new(None);

impl ProjectLock {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lock for the project at `root`, the same one for every caller in this process whose
    /// root resolves to the same canonical path.
    pub fn for_root(root: &Path) -> Arc<Self> {
        let key = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut registry = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
        let locks = registry.get_or_insert_with(HashMap::new);
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(Self::new());
        locks.insert(key, Arc::downgrade(&lock));
        lock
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
        self.shared_until_or(deadline, cancel, None)
    }

    /// Like [`exclusive`](Self::exclusive), giving up at `deadline` or when `cancel` is set.
    pub fn exclusive_until(
        &self,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<ExclusiveGuard<'_>, LockError> {
        self.exclusive_until_or(deadline, cancel, None)
    }

    /// [`shared_until`](Self::shared_until) that also gives up when `stop` is set.
    pub fn shared_until_or(
        &self,
        deadline: Instant,
        cancel: &AtomicBool,
        stop: Option<&AtomicBool>,
    ) -> Result<SharedGuard<'_>, LockError> {
        self.acquire(Mode::Shared, Some(Limit { deadline, cancel, stop })).map(|()| SharedGuard(self))
    }

    /// [`exclusive_until`](Self::exclusive_until) that also gives up when `stop` is set.
    pub fn exclusive_until_or(
        &self,
        deadline: Instant,
        cancel: &AtomicBool,
        stop: Option<&AtomicBool>,
    ) -> Result<ExclusiveGuard<'_>, LockError> {
        self.acquire(Mode::Exclusive, Some(Limit { deadline, cancel, stop })).map(|()| ExclusiveGuard(self))
    }

    /// Exclusive requests currently waiting for the lock.
    pub fn waiting_writers(&self) -> usize {
        self.state().waiting_writers
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn acquire(&self, mode: Mode, limit: Option<Limit<'_>>) -> Result<(), LockError> {
        let mut state = self.state();
        if mode == Mode::Exclusive {
            state.waiting_writers += 1;
        }
        let result = loop {
            let free = match mode {
                Mode::Shared => !state.writer && state.waiting_writers == 0,
                Mode::Exclusive => !state.writer && state.readers == 0,
            };
            // Cancel and deadline come first, on every attempt, so a request that is already
            // cancelled or expired never gets the lock, free or not.
            let left = match limit {
                Some(Limit { deadline, cancel, stop }) => {
                    if cancel.load(Ordering::SeqCst) || stop.is_some_and(|s| s.load(Ordering::SeqCst)) {
                        break Err(LockError::Cancelled);
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break Err(LockError::Deadline);
                    }
                    Some(left)
                }
                None => None,
            };
            if free {
                break Ok(());
            }
            state = match left {
                None => self.changed.wait(state).unwrap_or_else(PoisonError::into_inner),
                Some(left) => {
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

    use super::*;

    /// For requests that must be refused: the deadline is what ends them.
    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(50)
    }

    /// For requests that must succeed: only a hang can reach it.
    fn generous() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[test]
    fn a_cancelled_or_expired_request_gets_no_lock_even_when_it_is_free() {
        let lock = ProjectLock::new();
        let cancelled = AtomicBool::new(true);
        let live = AtomicBool::new(false);
        let far = Instant::now() + Duration::from_secs(60);
        assert_eq!(lock.shared_until(far, &cancelled).unwrap_err(), LockError::Cancelled);
        assert_eq!(lock.exclusive_until(far, &cancelled).unwrap_err(), LockError::Cancelled);
        assert_eq!(lock.shared_until(Instant::now(), &live).unwrap_err(), LockError::Deadline);
        assert_eq!(lock.exclusive_until(Instant::now(), &live).unwrap_err(), LockError::Deadline);
        // Nothing was left held by the refusals.
        drop(lock.exclusive_until(far, &live).expect("free"));
    }

    #[test]
    fn a_waiter_cancelled_while_the_lock_is_released_does_not_get_it() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let far = Instant::now() + Duration::from_secs(60);
        for _ in 0..20 {
            let held = lock.exclusive();
            std::thread::scope(|scope| {
                let waiter = scope.spawn(|| lock.exclusive_until(far, &cancel).map(drop));
                while lock.waiting_writers() == 0 {
                    std::thread::yield_now();
                }
                cancel.store(true, Ordering::SeqCst);
                drop(held);
                assert_eq!(waiter.join().unwrap(), Err(LockError::Cancelled));
            });
            cancel.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn locks_for_the_same_root_are_one_lock() {
        let dir = tempfile::tempdir().unwrap();
        let link =
            dir.path().with_file_name(format!("{}-link", dir.path().file_name().unwrap().to_string_lossy()));
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        let a = ProjectLock::for_root(dir.path());
        let b = ProjectLock::for_root(&link);
        std::fs::remove_file(&link).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let other = tempfile::tempdir().unwrap();
        assert!(!Arc::ptr_eq(&a, &ProjectLock::for_root(other.path())));
        let weak = Arc::downgrade(&a);
        drop((a, b));
        // The registry does not keep a lock alive for roots no host uses.
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn shared_holds_coexist() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let _a = lock.shared();
        let _b = lock.shared_until(generous(), &cancel).expect("a second reader");
    }

    #[test]
    fn an_exclusive_hold_excludes_everything_until_dropped() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let held = lock.exclusive();
        assert_eq!(lock.shared_until(soon(), &cancel).unwrap_err(), LockError::Deadline);
        assert_eq!(lock.exclusive_until(soon(), &cancel).unwrap_err(), LockError::Deadline);
        drop(held);
        drop(lock.exclusive_until(generous(), &cancel).expect("free again"));
        drop(lock.shared_until(generous(), &cancel).expect("free again"));
    }

    #[test]
    fn readers_exclude_a_writer() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let reader = lock.shared();
        assert_eq!(lock.exclusive_until(soon(), &cancel).unwrap_err(), LockError::Deadline);
        drop(reader);
        drop(lock.exclusive_until(generous(), &cancel).expect("no reader left"));
    }

    #[test]
    fn a_waiting_writer_is_not_starved_by_new_readers() {
        let lock = ProjectLock::new();
        let cancel = AtomicBool::new(false);
        let reader = lock.shared();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| drop(lock.exclusive()));
            // The writer is registered as waiting only once this count says so.
            while lock.waiting_writers() == 0 {
                std::thread::yield_now();
            }
            // A new reader must queue behind it, so only its deadline ends the request.
            let overtook = lock.shared_until(soon(), &cancel).is_ok();
            drop(reader);
            writer.join().unwrap();
            assert!(!overtook, "a reader overtook the waiting writer");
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
