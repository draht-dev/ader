//! What the host calls of one task use up together: bytes read, bytes written, programs started.
//!
//! A call reserves what it is about to use before it does anything, and is charged for what it
//! really used when it is over. What is reserved counts as used in the meantime, so calls that
//! run in parallel cannot pass a limit together.

use std::sync::{Mutex, PoisonError};

use ader_config::Budget;

use crate::{Violation, ViolationKind};

const MB: u64 = 1 << 20;

/// The share of a budget, in percent, from which the model is told about it.
pub const HINT_PERCENT: u64 = 80;

/// The budgets of one task that count host calls.
#[derive(Debug)]
pub struct TaskBudgets {
    pub read: Meter,
    pub write: Meter,
    pub exec: Meter,
}

impl TaskBudgets {
    pub fn new(budget: &Budget) -> Self {
        Self {
            read: Meter::new("budget.read_mb", budget.read_mb, MB),
            write: Meter::new("budget.write_mb", budget.write_mb, MB),
            exec: Meter::new("budget.exec_max", budget.exec_max, 1),
        }
    }

    pub fn usage(&self) -> [BudgetUse; 3] {
        [self.read.usage(), self.write.usage(), self.exec.usage()]
    }
}

/// How much of a budget is used, both in the same unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetUse {
    /// e.g. `budget.read_mb`.
    pub rule: &'static str,
    pub used: u64,
    pub limit: u64,
}

impl BudgetUse {
    /// Whole percent, rounded down: 80 means at least 80 %.
    pub fn percent(&self) -> u64 {
        let percent = u128::from(self.used) * 100 / u128::from(self.limit.max(1));
        u64::try_from(percent).unwrap_or(u64::MAX)
    }
}

/// Counts one budget.
#[derive(Debug)]
pub struct Meter {
    rule: &'static str,
    /// As configured, in the unit the rule names.
    limit: u64,
    /// What one of that unit is: bytes per MB, or 1.
    unit: u64,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    used: u64,
    /// Reserved by calls that are still running.
    held: u64,
}

impl Meter {
    fn new(rule: &'static str, limit: u64, unit: u64) -> Self {
        Self { rule, limit, unit, state: Mutex::default() }
    }

    fn total(&self) -> u64 {
        self.limit.saturating_mul(self.unit)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserves `amount` (bytes or programs) if the budget has room for all of it. Reaching the
    /// limit exactly is allowed.
    pub fn reserve(&self, amount: u64) -> Result<Reservation<'_>, Exhausted> {
        self.take(amount, amount)?;
        Ok(Reservation { meter: self, held: amount, spent: 0 })
    }

    /// Holds as much of `want` as there is room for, but at least `least`; returns how much.
    fn take(&self, least: u64, want: u64) -> Result<u64, Exhausted> {
        let mut state = self.state();
        let taken = state.used.saturating_add(state.held);
        let left = self.total().saturating_sub(taken);
        if least > left {
            return Err(Exhausted {
                rule: self.rule,
                limit: self.limit,
                used: taken.saturating_add(least).div_ceil(self.unit),
                left,
            });
        }
        let got = want.min(left);
        state.held += got;
        Ok(got)
    }

    pub fn usage(&self) -> BudgetUse {
        BudgetUse { rule: self.rule, used: self.state().used, limit: self.total() }
    }
}

/// A running call's hold on a budget. When it is dropped, however the call ended, the budget is
/// charged what was [`spend`](Reservation::spend)ed and gets the rest back.
#[derive(Debug)]
pub struct Reservation<'m> {
    meter: &'m Meter,
    held: u64,
    spent: u64,
}

impl Reservation<'_> {
    pub fn held(&self) -> u64 {
        self.held
    }

    /// What the call has used so far, in total. It must not be more than [`Reservation::held`].
    pub fn spend(&mut self, total: u64) {
        debug_assert!(total <= self.held, "used {total} of {} reserved", self.held);
        self.spent = total;
    }

    /// Reserves up to `want` more, as much as is left; an error when nothing is.
    pub fn grow(&mut self, want: u64) -> Result<(), Exhausted> {
        self.held += self.meter.take(want.min(1), want)?;
        Ok(())
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut state = self.meter.state();
        state.held -= self.held;
        state.used = state.used.saturating_add(self.spent);
    }
}

/// A budget has no room for a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exhausted {
    pub rule: &'static str,
    /// In the unit the rule names.
    pub limit: u64,
    /// What the task would have used with this call, in that unit and rounded up, so it is always
    /// above `limit`.
    pub used: u64,
    /// Bytes or programs that are left.
    pub left: u64,
}

impl Exhausted {
    pub fn violation(self, message: String, hint: String) -> Violation {
        Violation {
            kind: ViolationKind::Budget,
            rule: self.rule.into(),
            limit: Some(self.limit),
            used: Some(self.used),
            message,
            hint,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    fn exec(limit: u64) -> Meter {
        Meter::new("budget.exec_max", limit, 1)
    }

    #[test]
    fn a_budget_holds_exactly_at_its_limit() {
        let meter = Meter::new("budget.read_mb", 2, MB);
        let mut all = meter.reserve(2 * MB).expect("the limit itself fits");
        all.spend(2 * MB);
        drop(all);
        assert_eq!(meter.usage(), BudgetUse { rule: "budget.read_mb", used: 2 * MB, limit: 2 * MB });
        meter.reserve(0).expect("a call that uses nothing always fits");
        let full = meter.reserve(1).unwrap_err();
        assert_eq!(full, Exhausted { rule: "budget.read_mb", limit: 2, used: 3, left: 0 });
    }

    #[test]
    fn a_call_is_charged_what_it_used_and_gives_back_the_rest() {
        let meter = exec(10);
        let mut call = meter.reserve(8).unwrap();
        // While it runs, all it reserved counts.
        assert_eq!(meter.reserve(3).unwrap_err().left, 2);
        call.spend(3);
        drop(call);
        drop(meter.reserve(7).expect("5 of 8 came back"));
        // That call used nothing.
        assert_eq!(meter.usage().used, 3);
    }

    #[test]
    fn growing_takes_what_is_left_and_fails_when_nothing_is() {
        let meter = exec(10);
        let mut call = meter.reserve(4).unwrap();
        call.grow(100).unwrap();
        assert_eq!(call.held(), 10);
        assert_eq!(call.grow(1).unwrap_err().used, 11);
        assert_eq!(call.held(), 10);
    }

    #[test]
    fn a_call_that_panics_is_charged_what_it_used() {
        let meter = exec(10);
        let run = std::panic::AssertUnwindSafe(|| {
            let mut call = meter.reserve(5).unwrap();
            call.spend(2);
            panic!("a bug in the call");
        });
        assert!(std::panic::catch_unwind(run).is_err());
        assert_eq!(meter.usage().used, 2);
        assert!(meter.reserve(8).is_ok());
    }

    #[test]
    fn parallel_calls_cannot_pass_a_limit_together() {
        let meter = exec(50);
        let start = Barrier::new(8);
        let done: u64 = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        (0..100)
                            .filter(|_| match meter.reserve(1) {
                                Ok(mut call) => {
                                    std::thread::yield_now();
                                    call.spend(1);
                                    true
                                }
                                Err(_) => false,
                            })
                            .count() as u64
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).sum()
        });
        assert_eq!((done, meter.usage().used), (50, 50));
    }

    #[test]
    fn percent_is_rounded_down() {
        let at = |used, limit| BudgetUse { rule: "x", used, limit }.percent();
        assert_eq!((at(799, 1000), at(800, 1000), at(1000, 1000)), (79, 80, 100));
        assert_eq!(at(u64::MAX, u64::MAX), 100);
    }
}
