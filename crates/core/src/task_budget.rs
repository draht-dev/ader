//! The budgets of a task as the agent loop sees them: the time a task may take, and the note the
//! model gets once when most of a budget is used. The notes go at the end of the next tool
//! result; nothing here ever reaches the prompt prefix.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ader_engine::{ErrorKind, HostError, Outcome};
use ader_hooks::{BudgetUse, Violation, ViolationKind, HINT_PERCENT};

pub const TOKENS: &str = "budget.tokens";
pub const TASK_MIN: &str = "budget.task_min";

/// How often a running model request learns of a cancel or the end of the time. The provider
/// looks at its flag about as often.
const WATCH_INTERVAL: Duration = Duration::from_millis(20);

/// `budget.task_min`: runs from the start of the task, over model time and script time alike.
pub struct TaskClock {
    started: Instant,
    limit: Option<Duration>,
}

impl TaskClock {
    pub fn new(started: Instant, limit: Option<Duration>) -> Self {
        Self { started, limit }
    }

    /// What is left; `None` without a limit.
    fn left(&self) -> Option<Duration> {
        self.limit.map(|limit| limit.saturating_sub(self.started.elapsed()))
    }

    pub fn expired(&self) -> bool {
        self.left().is_some_and(|left| left.is_zero())
    }

    /// The time a script may take: its own limit, or what is left of the task's.
    pub fn script_time(&self, own: Duration) -> Duration {
        self.left().map_or(own, |left| left.min(own))
    }

    /// In milliseconds.
    fn usage(&self) -> Option<BudgetUse> {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        self.limit.map(|limit| BudgetUse {
            rule: TASK_MIN,
            used: ms(self.started.elapsed()),
            limit: ms(limit),
        })
    }

    /// Whole minutes used and allowed, for the `budget_exceeded` event.
    pub fn minutes(&self) -> (u64, u64) {
        let limit = self.limit.unwrap_or_default().as_secs() / 60;
        (self.started.elapsed().as_secs() / 60, limit)
    }

    /// Runs `request` with a flag that is set when the task is cancelled or its time is over, so
    /// that a model request stops for either. Without a time limit that is `cancel` itself.
    pub fn watch<T>(&self, cancel: &AtomicBool, request: impl FnOnce(&AtomicBool) -> T) -> io::Result<T> {
        if self.limit.is_none() {
            return Ok(request(cancel));
        }
        let over = || cancel.load(Ordering::SeqCst) || self.expired();
        let (stop, done) = (AtomicBool::new(over()), AtomicBool::new(false));
        thread::scope(|scope| {
            let watcher =
                thread::Builder::new().name("ader-task-clock".into()).spawn_scoped(scope, || {
                    while !done.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
                        if over() {
                            stop.store(true, Ordering::SeqCst);
                        } else {
                            thread::park_timeout(WATCH_INTERVAL.min(self.left().unwrap_or(WATCH_INTERVAL)));
                        }
                    }
                })?;
            // Ends the watcher also when `request` panics; the scope waits for it.
            let _end = OnDrop(|| {
                done.store(true, Ordering::SeqCst);
                watcher.thread().unpark();
            });
            Ok(request(&stop))
        })
    }

    /// Names `budget.task_min` in the outcome of a script that was stopped because the task's time
    /// is over. False when it was not, so that the script's own limit is to be named.
    pub fn name_limit(&self, outcome: &mut Outcome) -> bool {
        let Some(error) = outcome.error.as_mut().filter(|e| e.kind == ErrorKind::Timeout) else {
            return false;
        };
        if !self.expired() {
            return false;
        }
        let (used, limit) = self.minutes();
        let violation = HostError::from(Violation {
            kind: ViolationKind::Budget,
            rule: TASK_MIN.into(),
            limit: Some(limit),
            used: Some(used),
            message: format!("the task's time limit of {limit} min was reached while the script ran"),
            hint: "The task ends here. Give the next one less to do, or raise `task_min` under [budget] in \
                   ader.toml."
                .into(),
        });
        error.name = violation.name;
        error.message = violation.message;
        error.fields.extend(violation.fields);
        true
    }
}

struct OnDrop<F: Fn()>(F);

impl<F: Fn()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// The notes the model already got: one per budget and task.
#[derive(Default)]
pub struct Hints {
    told: Vec<&'static str>,
}

impl Hints {
    /// One line, with a line break in front, for each budget that reached [`HINT_PERCENT`] since
    /// the last call.
    pub fn due(
        &mut self,
        tokens: BudgetUse,
        host: impl IntoIterator<Item = BudgetUse>,
        clock: &TaskClock,
    ) -> String {
        let mut text = String::new();
        for budget in [tokens].into_iter().chain(host).chain(clock.usage()) {
            if budget.percent() >= HINT_PERCENT && !self.told.contains(&budget.rule) {
                self.told.push(budget.rule);
                text.push('\n');
                text.push_str(&note(&budget));
            }
        }
        text
    }
}

fn note(budget: &BudgetUse) -> String {
    let BudgetUse { rule, used, limit } = *budget;
    let some_left = used < limit;
    let in_units =
        |one: f64, unit: &str| format!("{:.1} of {:.0} {unit}", used as f64 / one, limit as f64 / one);
    let mb = f64::from(1 << 20);
    let (amount, advice) = match rule {
        "budget.read_mb" if some_left => (in_units(mb, "MB read"), "Read only the parts you still need."),
        "budget.read_mb" => (in_units(mb, "MB read"), "Nothing more can be read. Finish with what you have."),
        "budget.write_mb" if some_left => (in_units(mb, "MB written"), "Write only what is still needed."),
        "budget.write_mb" => (in_units(mb, "MB written"), "Nothing more can be written. Say what is left."),
        "budget.exec_max" => {
            let advice = if some_left {
                "Start only what is still needed."
            } else {
                "No more programs can be started. Say what was not run."
            };
            (format!("{used} of {limit} programs started"), advice)
        }
        TASK_MIN => (in_units(60_000.0, "min"), "Finish the task or say what is left."),
        _ => (format!("{used} of {limit} tokens"), "Print less and finish the task or say what is left."),
    };
    format!("Budget note: {rule} is at {} % for this prompt ({amount}). {advice}", budget.percent())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rule: &'static str, used: u64) -> BudgetUse {
        BudgetUse { rule, used, limit: 1000 }
    }

    #[test]
    fn each_budget_is_noted_once_from_eighty_percent_on() {
        let clock = TaskClock::new(Instant::now(), None);
        let mut hints = Hints::default();
        assert_eq!(hints.due(at(TOKENS, 799), [at("budget.read_mb", 0)], &clock), "");
        let first = hints.due(at(TOKENS, 800), [at("budget.read_mb", 0)], &clock);
        assert_eq!(first.matches('\n').count(), 1, "{first:?}");
        assert!(first.starts_with("\nBudget note: budget.tokens is at 80 %"), "{first:?}");
        let second = hints.due(at(TOKENS, 990), [at("budget.read_mb", 1000)], &clock);
        assert!(!second.contains(TOKENS) && second.contains("budget.read_mb is at 100 %"), "{second:?}");
        assert_eq!(hints.due(at(TOKENS, 1000), [at("budget.read_mb", 1000)], &clock), "");
    }

    #[test]
    fn a_used_up_budget_does_not_say_that_something_is_left() {
        for rule in ["budget.read_mb", "budget.write_mb", "budget.exec_max"] {
            let (left, none) = (note(&at(rule, 999)), note(&at(rule, 1000)));
            assert!(left.contains("still"), "{left}");
            assert!(none.contains("100 %") && !none.contains("still"), "{none}");
        }
    }

    #[test]
    fn a_request_is_told_when_the_time_is_over_or_the_task_is_cancelled() {
        let wait = |stop: &AtomicBool| {
            let since = Instant::now();
            while !stop.load(Ordering::SeqCst) && since.elapsed() < Duration::from_secs(30) {
                thread::sleep(Duration::from_millis(1));
            }
            since.elapsed()
        };
        let cancel = AtomicBool::new(false);
        let short = TaskClock::new(Instant::now(), Some(Duration::from_millis(200)));
        assert!(short.watch(&cancel, wait).unwrap() < Duration::from_secs(10));
        assert!(short.expired() && !cancel.load(Ordering::SeqCst));

        let long = TaskClock::new(Instant::now(), Some(Duration::from_secs(600)));
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::SeqCst);
            });
            assert!(long.watch(&cancel, wait).unwrap() < Duration::from_secs(10));
        });
        assert!(!long.expired());
    }

    /// A long time limit must not hold back a request that is done, also one that panics.
    #[test]
    fn watching_ends_with_the_request() {
        let clock = TaskClock::new(Instant::now(), Some(Duration::from_secs(600)));
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        assert_eq!(clock.watch(&cancel, |_| 7).unwrap(), 7);
        let panicking = std::panic::AssertUnwindSafe(|| clock.watch(&cancel, |_| panic!("a bug")));
        assert!(std::panic::catch_unwind(panicking).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
