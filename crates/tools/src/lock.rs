//! The project lock: calls that change the project (`fs.write`, `fs.remove`, `fs.rename`, `exec`)
//! hold it exclusively, calls that only look at it share it. `exec` stages its changes and applies
//! them after the program ends, so nothing else may touch the project in between.

use std::sync::atomic::Ordering;
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use ader_engine::{CallContext, HostError};

const POLL: Duration = Duration::from_millis(5);

#[derive(Default)]
pub struct ProjectLock(RwLock<()>);

pub type Shared<'a> = RwLockReadGuard<'a, ()>;
pub type Exclusive<'a> = RwLockWriteGuard<'a, ()>;

impl ProjectLock {
    pub fn shared(&self, ctx: &CallContext<'_>) -> Result<Shared<'_>, HostError> {
        wait(ctx, || self.0.try_read())
    }

    pub fn exclusive(&self, ctx: &CallContext<'_>) -> Result<Exclusive<'_>, HostError> {
        wait(ctx, || self.0.try_write())
    }
}

/// Polls instead of blocking so that the deadline and a cancel still end the wait.
fn wait<G>(
    ctx: &CallContext<'_>,
    mut attempt: impl FnMut() -> Result<G, TryLockError<G>>,
) -> Result<G, HostError> {
    loop {
        match attempt() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(e)) => return Ok(PoisonError::into_inner(e)),
            Err(TryLockError::WouldBlock) => {}
        }
        if ctx.cancel.load(Ordering::SeqCst) {
            return Err(HostError::new("the task was cancelled while waiting for the project"));
        }
        if Instant::now() >= ctx.deadline {
            return Err(HostError::new("timed out waiting for another call to finish with the project"));
        }
        thread::sleep(POLL);
    }
}
