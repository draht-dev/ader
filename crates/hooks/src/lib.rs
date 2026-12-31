//! Hook pipeline and budgets around host functions. See draht-dev/ader#5.
//!
//! Every host call runs through [`Pipeline`]: policy, budget, deny patterns, the function, then
//! redact, truncate and log. A function returns complete data or a typed [`Violation`] or error.

mod audit;
mod budgets;
mod pipeline;
mod redact;
mod state;
mod state_log;
mod teardown;
#[cfg(test)]
mod teardown_tests;

use std::sync::atomic::{AtomicU64, Ordering};

use ader_engine::HostError;
use serde::Serialize;
use serde_json::{json, Map, Value};

pub use audit::{now_rfc3339, parse_rfc3339, AuditEntry, AuditLog, Outcome};
pub use budgets::{BudgetUse, Exhausted, Meter, Reservation, TaskBudgets, HINT_PERCENT};
pub use pipeline::{
    truncate_field, truncate_field_until, Call, HostCall, Pipeline, Prepared, TruncateField, Until,
    MAX_PENDING_CALLS,
};
pub use redact::{
    credential_values, env_credentials, env_secrets, is_private_env_name, is_secret_name, ByteMasker,
    KeyCollision, Redactor, StreamMasker, CREDENTIAL_VARS, MARKER, MIN_CREDENTIAL_BYTES,
};
pub use state::{
    open_nonblocking, open_regular, spill_dir, state_dir, SpillBudget, TaskSpills, DEFAULT_SPILL_BUDGET,
};
pub use state_log::StateLog;

/// Why a host call was refused. Reaches the script as a thrown error with exactly these fields.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Violation {
    pub kind: ViolationKind,
    /// The rule that fired, e.g. `"budget.max_file_kb"` or `"allow.write"`.
    pub rule: String,
    pub limit: Option<u64>,
    pub used: Option<u64>,
    pub message: String,
    /// What the script can do instead, e.g. how to read a large file in parts.
    pub hint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ViolationKind {
    Budget,
    Policy,
    Deny,
    Changed,
}

impl From<Violation> for HostError {
    fn from(v: Violation) -> Self {
        let mut fields = Map::new();
        fields.insert("kind".into(), json!(v.kind));
        fields.insert("rule".into(), json!(v.rule));
        if let Some(limit) = v.limit {
            fields.insert("limit".into(), json!(limit));
        }
        if let Some(used) = v.used {
            fields.insert("used".into(), json!(used));
        }
        fields.insert("hint".into(), Value::String(v.hint));
        HostError { name: "Violation".into(), message: v.message, fields }
    }
}

/// State of a [`TokenBudget`] after counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetState {
    Ok,
    Exceeded,
}

/// Tokens (input plus output) of one task. The agent loop adds once per model response.
#[derive(Debug)]
pub struct TokenBudget {
    limit: u64,
    used: AtomicU64,
}

impl TokenBudget {
    pub fn new(limit: u64) -> Self {
        Self { limit, used: AtomicU64::new(0) }
    }

    /// Counts `tokens`. Exactly the limit is [`BudgetState::Exceeded`] too: every further call costs tokens.
    pub fn add(&self, tokens: u64) -> BudgetState {
        let used = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |u| Some(u.saturating_add(tokens)))
            .map_or(u64::MAX, |before| before.saturating_add(tokens));
        if used >= self.limit {
            BudgetState::Exceeded
        } else {
            BudgetState::Ok
        }
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::Path;

    use super::*;

    fn violation() -> Violation {
        Violation {
            kind: ViolationKind::Policy,
            rule: "allow.write".into(),
            limit: None,
            used: Some(7),
            message: "no".into(),
            hint: "try x".into(),
        }
    }

    #[test]
    fn violation_becomes_host_error_with_fields() {
        let e = HostError::from(violation());
        assert_eq!(e.name, "Violation");
        assert_eq!(e.message, "no");
        assert_eq!(
            Value::Object(e.fields),
            json!({"kind": "policy", "rule": "allow.write", "used": 7, "hint": "try x"})
        );
    }

    #[test]
    fn token_budget_below_at_and_above_limit() {
        let b = TokenBudget::new(100);
        assert_eq!(b.add(99), BudgetState::Ok);
        assert_eq!(b.add(1), BudgetState::Exceeded);
        assert_eq!((b.used(), b.limit()), (100, 100));
        assert_eq!(b.add(1), BudgetState::Exceeded);
        assert_eq!(b.used(), 101);
    }

    fn pipeline(dir: &std::path::Path, truncate_kb: u64) -> Pipeline {
        Pipeline::new(
            dir,
            Redactor::new(["topsecret-value-0123456789".to_string()]),
            Some(AuditLog::new(dir)),
            truncate_kb,
        )
    }

    fn log_lines(dir: &std::path::Path) -> Vec<Value> {
        let text = fs::read_to_string(dir.join(".ader/audit.jsonl")).unwrap();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn call<'a>(truncate: &'a [TruncateField<'a>]) -> Call<'a> {
        Call { function: "t.f", log_args: json!({"path": "p"}), truncate }
    }

    #[test]
    fn policy_block_skips_budget_and_body_and_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let steps = RefCell::new(Vec::new());
        let err = pipeline(dir.path(), 1)
            .run(
                &call(&[]),
                || {
                    steps.borrow_mut().push("policy");
                    Err::<(), _>(violation().into())
                },
                |()| {
                    steps.borrow_mut().push("budget");
                    Ok(())
                },
                |()| {
                    steps.borrow_mut().push("body");
                    Ok(json!(1))
                },
            )
            .unwrap_err();
        assert_eq!(err.name, "Violation");
        assert_eq!(*steps.borrow(), ["policy"]);
        let lines = log_lines(dir.path());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["outcome"], "violation");
        assert_eq!(lines[0]["rule"], "allow.write");
    }

    #[test]
    fn budget_block_skips_body() {
        let dir = tempfile::tempdir().unwrap();
        let ran = RefCell::new(false);
        let r = pipeline(dir.path(), 1).run(
            &call(&[]),
            || Ok(()),
            |()| Err(HostError::new("too big")),
            |()| {
                *ran.borrow_mut() = true;
                Ok(json!(1))
            },
        );
        assert!(r.is_err());
        assert!(!*ran.borrow());
        assert_eq!(log_lines(dir.path())[0]["outcome"], "error");
    }

    #[test]
    fn runs_in_order_and_redacts_before_truncating_and_logging() {
        let dir = tempfile::tempdir().unwrap();
        let steps = RefCell::new(Vec::new());
        let text = format!("{}topsecret-value-0123456789{}", "a".repeat(1020), "b".repeat(3000));
        let fields = [TruncateField { field: "out", prefix: "" }];
        let pipeline = pipeline(dir.path(), 1);
        let result = pipeline
            .run(
                &call(&fields),
                || {
                    steps.borrow_mut().push("policy");
                    Ok(())
                },
                |()| {
                    steps.borrow_mut().push("budget");
                    Ok(())
                },
                |()| {
                    steps.borrow_mut().push("body");
                    Ok(json!({"out": text, "truncated": false}))
                },
            )
            .unwrap();
        assert_eq!(*steps.borrow(), ["policy", "budget", "body"]);
        assert_eq!(result["truncated"], true);
        // The secret straddles the 1 KiB cut; redacting first means no fragment of it survives.
        let kept = result["out"].as_str().unwrap();
        assert!(!kept.contains("topsecret"));
        let full_path = dir.path().join(result["full_output"].as_str().unwrap());
        assert!(result["full_output"].as_str().unwrap().starts_with(".ader/tmp/"));
        let full = fs::read_to_string(&full_path).unwrap();
        assert!(!full.contains("topsecret-value-0123456789"));
        assert!(full.contains("[redacted]"));
        assert_eq!(result["omitted_bytes"].as_u64().unwrap() as usize, full.len() - kept.len());
        assert_eq!(log_lines(dir.path())[0]["outcome"], "ok");
        drop(pipeline);
        assert!(!full_path.exists());
    }

    #[test]
    fn errors_are_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = HostError::new("failed with topsecret-value-0123456789");
        e.fields.insert("detail".into(), json!("topsecret-value-0123456789"));
        let err = pipeline(dir.path(), 1)
            .run(&call(&[]), || Ok(()), |()| Ok(()), |()| Err::<Value, _>(e))
            .unwrap_err();
        assert_eq!(err.message, "failed with [redacted]");
        assert_eq!(err.fields["detail"], "[redacted]");
    }

    #[test]
    fn truncation_cuts_at_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let mut v = json!({"s": "ééé"});
        truncate_field(&mut v, "s", "", 3, &spills).unwrap();
        assert_eq!(v["s"], "é");
        assert_eq!(v["omitted_bytes"], 4);
        let mut small = json!({"s": "abc"});
        truncate_field(&mut small, "s", "", 3, &spills).unwrap();
        assert_eq!(small, json!({"s": "abc"}));
    }

    #[test]
    fn a_spill_stopped_between_chunks_deletes_its_file_and_refunds_the_budget() {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let size = 8 << 20;
        spills.set_budget(size as u64);
        let mut v = json!({"s": "z".repeat(size)});
        let polls = Cell::new(0);
        // Not stopped before the file exists; stopped on the third piece.
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() > 3
        };
        let err = truncate_field_until(&mut v, "s", "", 1024, &spills, &stop).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert!(polls.get() <= 5, "{} polls", polls.get());
        assert_eq!(fs::read_dir(spills.path().unwrap()).unwrap().count(), 0);
        assert!(spills.budget().reserve(size as u64), "the reservation was given back");
    }

    /// Stops a provider-result spill on its third piece, after `tamper(spill, project)` changed what
    /// the spill's name refers to. Returns the task's spills, its budget and the result's size.
    fn stopped_spill_after(tamper: impl Fn(&Path, &Path)) -> (TaskSpills, u64, usize, tempfile::TempDir) {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let budget = 4u64 << 20;
        let size = 2usize << 20;
        spills.set_budget(budget);
        let mut v = json!({"s": "z".repeat(size)});
        let polls = Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            if polls.get() == 3 {
                let file = fs::read_dir(spills.path().unwrap()).unwrap().next().unwrap().unwrap().path();
                tamper(&file, dir.path());
            }
            polls.get() > 3
        };
        let err = truncate_field_until(&mut v, "s", "", 1024, &spills, &stop).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        (spills, budget, size, dir)
    }

    /// A missing or replaced pathname does not prove the bytes are gone: they may live on under
    /// another name, so the reservation stays.
    fn assert_reservation_kept(spills: &TaskSpills, budget: u64, size: usize) {
        assert!(!spills.budget().reserve(budget - size as u64 + 1), "the surviving bytes were refunded");
        assert!(spills.budget().reserve(budget - size as u64));
    }

    #[test]
    fn a_spill_renamed_in_the_task_directory_keeps_its_reservation_when_stopped() {
        let (spills, budget, size, _dir) =
            stopped_spill_after(|file, _| fs::rename(file, file.with_file_name("kept.txt")).unwrap());
        assert_eq!(
            fs::read_dir(spills.path().unwrap()).unwrap().count(),
            1,
            "the renamed file is still there"
        );
        assert_reservation_kept(&spills, budget, size);
    }

    #[test]
    fn a_spill_moved_elsewhere_keeps_its_reservation_when_stopped() {
        let elsewhere = tempfile::tempdir().unwrap();
        let (spills, budget, size, _dir) =
            stopped_spill_after(|file, _| fs::rename(file, elsewhere.path().join("moved.txt")).unwrap());
        assert!(elsewhere.path().join("moved.txt").exists());
        assert_reservation_kept(&spills, budget, size);
    }

    #[test]
    fn a_hard_linked_spill_keeps_its_reservation_when_stopped() {
        let elsewhere = tempfile::tempdir().unwrap();
        let (spills, budget, size, _dir) =
            stopped_spill_after(|file, _| fs::hard_link(file, elsewhere.path().join("link.txt")).unwrap());
        assert!(elsewhere.path().join("link.txt").exists());
        assert_reservation_kept(&spills, budget, size);
    }

    #[test]
    fn a_replaced_spill_name_is_not_deleted_and_the_reservation_stays_when_stopped() {
        let (spills, budget, size, _dir) = stopped_spill_after(|file, _| {
            fs::rename(file, file.with_file_name("kept.txt")).unwrap();
            fs::write(file, "not ours").unwrap();
        });
        let names: Vec<_> =
            fs::read_dir(spills.path().unwrap()).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let replacement = names.iter().find(|p| p.file_name().unwrap() != "kept.txt").unwrap();
        assert_eq!(fs::read_to_string(replacement).unwrap(), "not ours");
        assert_reservation_kept(&spills, budget, size);
    }

    #[test]
    fn teardown_deletes_what_ader_made_and_the_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_a, _) = spills.create_file().unwrap();
        let (_b, _) = spills.create_file().unwrap();
        let task_dir = spills.path().unwrap().to_owned();
        assert_eq!(fs::read_dir(&task_dir).unwrap().count(), 2);
        drop(spills);
        assert!(!task_dir.exists());
        assert!(!spill_dir(dir.path()).exists(), "the shared parent goes when it is empty");
    }

    #[test]
    fn teardown_removes_the_whole_task_directory_whatever_a_script_put_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
        fs::write(task_dir.join("script.txt"), "x").unwrap();
        fs::create_dir(task_dir.join("sub")).unwrap();
        fs::write(task_dir.join("sub/deep.txt"), "x").unwrap();
        drop(spills);
        assert!(!task_dir.exists());
    }

    #[test]
    fn teardown_does_not_follow_a_symlink_at_the_task_directory() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("precious.txt"), "keep").unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
        fs::rename(&task_dir, task_dir.with_file_name("moved")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &task_dir).unwrap();
        drop(spills);
        assert_eq!(fs::read_to_string(elsewhere.path().join("precious.txt")).unwrap(), "keep");
    }

    #[test]
    fn teardown_does_not_follow_a_symlink_in_the_spill_root_chain() {
        for link_at in [".ader", ".ader/tmp"] {
            let dir = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let spills = TaskSpills::new(dir.path());
            let (_file, rel) = spills.create_file().unwrap();
            let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
            // The directory the link points to holds a copy of the whole chain, with a victim in it.
            let moved = elsewhere.path().join("moved");
            fs::rename(dir.path().join(link_at), &moved).unwrap();
            std::os::unix::fs::symlink(&moved, dir.path().join(link_at)).unwrap();
            fs::write(moved.join("precious.txt"), "keep").unwrap();
            let victim = if link_at == ".ader" { moved.join("tmp") } else { moved.clone() };
            let victim = victim.join(task_dir.file_name().unwrap());
            drop(spills);
            assert!(victim.exists(), "{link_at}: deleted through the link");
            assert_eq!(fs::read_to_string(moved.join("precious.txt")).unwrap(), "keep");
        }
    }

    /// Swaps `.ader` or `.ader/tmp` for a link to a look-alike tree with a marker in it, at `at`
    /// (a step of the teardown walk); the marker must survive whenever the walk goes on.
    fn swap_at(at: &'static str) {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_name = dir.path().join(&rel).parent().unwrap().file_name().unwrap().to_owned();
        // The tree the link leads to: same names, a marker where the task directory is.
        let lookalike = elsewhere.path().join("lookalike");
        fs::create_dir_all(lookalike.join("tmp").join(&task_name)).unwrap();
        fs::write(lookalike.join("tmp").join(&task_name).join("marker"), "keep").unwrap();
        let target = if at == "ader" { lookalike.clone() } else { lookalike.join("tmp") };
        let held_back_path = elsewhere.path().join("held-back");
        let (root, held_back) = (dir.path().to_owned(), held_back_path.clone());
        crate::teardown::HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |step| {
                // After the walk opened `.ader` (or `tmp`), the name is moved away and a link
                // takes its place: by name, the walk would now go through the link.
                let name = match (at, step) {
                    ("ader", ".ader") => root.join(".ader"),
                    ("tmp", "tmp") => root.join(".ader/tmp"),
                    ("root", "root") => root.join(".ader"),
                    _ => return,
                };
                fs::rename(&name, &held_back).unwrap();
                symlink(&target, &name).unwrap();
            }));
        });
        drop(spills);
        crate::teardown::HOOK.with(|hook| *hook.borrow_mut() = None);
        let marker = lookalike.join("tmp").join(&task_name).join("marker");
        assert_eq!(fs::read_to_string(marker).unwrap(), "keep", "swapped at {at}");
        // The swap did happen, and the walk went on through the descriptors it held: what it was
        // removing, now under another name, is gone; before the first open there was nothing to hold.
        let swapped = if at == "tmp" { dir.path().join(".ader/tmp") } else { dir.path().join(".ader") };
        assert!(fs::symlink_metadata(&swapped).unwrap().file_type().is_symlink(), "swapped at {at}");
        let removed_task = match at {
            "ader" => held_back_path.join("tmp").join(&task_name),
            "tmp" => held_back_path.join(&task_name),
            _ => held_back_path.join("tmp").join(&task_name),
        };
        assert_eq!(removed_task.exists(), at == "root", "swapped at {at}");
    }

    #[test]
    fn teardown_survives_an_ancestor_swapped_for_a_link_while_it_runs() {
        for at in ["root", "ader", "tmp"] {
            swap_at(at);
        }
    }

    #[test]
    fn teardown_removes_a_directory_that_moved_after_the_walk_opened_it() {
        // The walk holds the directories, not their names: a task directory renamed away while it
        // is being removed is still the one that is removed.
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
        let moved = dir.path().join("moved-task");
        let from = task_dir.clone();
        let to = moved.clone();
        crate::teardown::HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |step| {
                if step == "task" {
                    fs::rename(&from, &to).unwrap();
                }
            }));
        });
        drop(spills);
        crate::teardown::HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(!moved.exists() || fs::read_dir(&moved).unwrap().count() == 0);
    }

    #[test]
    fn teardown_leaves_a_directory_that_took_the_task_directorys_name() {
        // The task directory is renamed away after the walk opened it and an empty one is made
        // under its name. Emptying the original is right; removing the stranger by name is not.
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
        let moved = dir.path().join("moved-task");
        let (from, to) = (task_dir.clone(), moved.clone());
        crate::teardown::HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |step| {
                if step == "task" {
                    fs::rename(&from, &to).unwrap();
                    fs::create_dir(&from).unwrap();
                }
            }));
        });
        let problems = spills.cleanup();
        crate::teardown::HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(task_dir.is_dir(), "the replacement was removed");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("not the directory the task made"), "{problems:?}");
    }

    #[test]
    fn teardown_removes_nothing_when_it_cannot_confirm_the_name_is_the_task_directory() {
        // The lookup before the final removal fails while an empty directory holds the name: no
        // answer is not a yes.
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
        let moved = dir.path().join("moved-task");
        let (from, to) = (task_dir.clone(), moved.clone());
        crate::teardown::HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |step| {
                if step == "task" {
                    fs::rename(&from, &to).unwrap();
                    fs::create_dir(&from).unwrap();
                }
            }));
        });
        crate::teardown::FAIL_FINAL_LOOK.with(|fail| fail.set(true));
        let problems = spills.cleanup();
        crate::teardown::HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(task_dir.is_dir(), "the replacement was removed");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("cannot confirm"), "{problems:?}");
    }

    #[test]
    fn teardown_removes_a_symlink_inside_the_task_directory_as_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("precious.txt"), "keep").unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
        std::os::unix::fs::symlink(elsewhere.path(), task_dir.join("link")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path().join("precious.txt"), task_dir.join("file-link"))
            .unwrap();
        drop(spills);
        assert!(!task_dir.exists());
        assert_eq!(fs::read_to_string(elsewhere.path().join("precious.txt")).unwrap(), "keep");
    }

    #[test]
    fn teardown_removes_directories_the_owner_cannot_enter_or_change() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let task_dir = dir.path().join(&rel).parent().unwrap().to_owned();
        // Populated, read-only; populated, no access at all; read-only inside read-only.
        for (name, mode) in [("ro", 0o500), ("none", 0o000), ("outer", 0o500)] {
            let sub = task_dir.join(name);
            fs::create_dir(&sub).unwrap();
            fs::create_dir(sub.join("inner")).unwrap();
            fs::write(sub.join("inner/file"), "x").unwrap();
            fs::write(sub.join("file"), "x").unwrap();
            fs::set_permissions(sub.join("inner"), fs::Permissions::from_mode(0o500)).unwrap();
            fs::set_permissions(&sub, fs::Permissions::from_mode(mode)).unwrap();
        }
        let problems = spills.cleanup();
        if !crate::teardown::recovery_available()
            && crate::teardown_tests::skip_without_permissions(dir.path())
        {
            return;
        }
        if crate::teardown::recovery_available() {
            assert_eq!(problems, Vec::<String>::new());
            assert!(!task_dir.exists(), "left behind: {:?}", fs::read_dir(&task_dir).map(|d| d.count()));
        } else {
            // Without the Linux recovery the directories the owner cannot use are reported and kept.
            for name in ["ro", "none", "outer"] {
                let _ = fs::set_permissions(task_dir.join(name), fs::Permissions::from_mode(0o700));
                let _ =
                    fs::set_permissions(task_dir.join(name).join("inner"), fs::Permissions::from_mode(0o700));
            }
            assert!(!problems.is_empty());
            assert!(task_dir.exists());
        }
    }

    /// The same, as a system without the Linux recovery runs it.
    #[test]
    fn teardown_without_the_linux_recovery_reports_what_the_owner_cannot_change() {
        crate::teardown::PORTABLE.with(|flag| flag.set(true));
        teardown_removes_directories_the_owner_cannot_enter_or_change();
        crate::teardown::PORTABLE.with(|flag| flag.set(false));
    }

    #[test]
    fn what_cleanup_cannot_remove_is_reported_and_audited() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (_file, rel) = spills.create_file().unwrap();
        let tmp = dir.path().join(&rel).parent().unwrap().parent().unwrap().to_owned();
        // The task directory cannot be unlinked from a directory without write access.
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o500)).unwrap();
        if crate::teardown_tests::skip_without_permissions(dir.path()) {
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let problems = spills.cleanup();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("cannot remove"), "{problems:?}");
        assert!(spills.cleanup().is_empty(), "cleanup reports once");
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).unwrap();

        // The same through a pipeline: one `@cleanup` audit line.
        let dir = tempfile::tempdir().unwrap();
        let pipeline = Pipeline::new(dir.path(), Redactor::default(), Some(AuditLog::new(dir.path())), 1);
        let (_file, rel) = pipeline.spills().create_file().unwrap();
        let tmp = dir.path().join(&rel).parent().unwrap().parent().unwrap().to_owned();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o500)).unwrap();
        drop(pipeline);
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).unwrap();
        let log = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
        let lines: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 1, "{log}");
        assert_eq!(
            (lines[0]["function"].as_str(), lines[0]["outcome"].as_str()),
            (Some("@cleanup"), Some("error"))
        );
        assert!(lines[0]["args"]["error"].as_str().unwrap().contains("cannot remove"), "{log}");
    }

    #[test]
    fn remove_file_does_not_count_a_missing_name_as_gone() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        let (file, rel) = spills.create_file().unwrap();
        assert!(spills.remove_file(&rel, &file));
        assert!(!spills.remove_file(&rel, &file));
    }

    #[test]
    fn a_result_is_cut_without_a_file_once_the_task_spill_budget_is_spent() {
        let dir = tempfile::tempdir().unwrap();
        let spills = TaskSpills::new(dir.path());
        spills.set_budget(1 << 20);
        let mut kept = 0;
        for _ in 0..4 {
            let mut v = json!({"s": "z".repeat(1 << 20)});
            truncate_field(&mut v, "s", "", 1024, &spills).unwrap();
            assert_eq!(v["truncated"], true);
            kept += usize::from(v.get("full_output").is_some());
        }
        assert_eq!(kept, 1);
        assert_eq!(fs::read_dir(spills.path().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn the_audit_function_field_is_redacted_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let c = Call { function: "mcp.topsecret-value-0123456789.go", log_args: Value::Null, truncate: &[] };
        let _ = pipeline(dir.path(), 1).run(&c, || Ok(()), |()| Ok(()), |()| Ok(json!(1)));
        let raw = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
        assert!(!raw.contains("topsecret-value-0123456789") && raw.contains("mcp.[redacted].go"), "{raw}");
    }

    #[test]
    fn a_descriptor_that_spells_a_secret_in_its_keys_is_refused_before_the_call_runs() {
        let dir = tempfile::tempdir().unwrap();
        // A secret made of key characters passes the character check and must fail the key check.
        let p = Pipeline::new(
            dir.path(),
            Redactor::new(["abcdefgh-0123456789".to_string()]),
            Some(AuditLog::new(dir.path())),
            1,
        );
        let ran = RefCell::new(false);
        for fields in [
            [TruncateField { field: "out", prefix: "abcdefgh-0123456789" }],
            [TruncateField { field: "out", prefix: "bad-prefix" }],
            [TruncateField { field: "", prefix: "" }],
        ] {
            let err = p
                .run(
                    &call(&fields),
                    || Ok(()),
                    |()| Ok(()),
                    |()| {
                        *ran.borrow_mut() = true;
                        Ok(json!({"out": "x".repeat(5000)}))
                    },
                )
                .unwrap_err();
            assert!(err.message.contains("invalid truncation field"), "{}", err.message);
        }
        assert!(!*ran.borrow());
        assert_eq!(log_lines(dir.path()).len(), 3);
    }

    #[test]
    fn a_truncation_field_named_after_a_secret_is_still_cut() {
        let dir = tempfile::tempdir().unwrap();
        let name = "key-topsecret-value-0123456789";
        let fields = [TruncateField { field: name, prefix: "" }];
        let result = pipeline(dir.path(), 1)
            .run(&call(&fields), || Ok(()), |()| Ok(()), |()| Ok(json!({ name: "z".repeat(222_222) })))
            .unwrap();
        let text = result.to_string();
        assert!(!text.contains("topsecret-value-0123456789") && text.len() < 4096, "{} bytes", text.len());
        assert_eq!(result["truncated"], true);
        assert_eq!(result["key-[redacted]"].as_str().unwrap().len(), 1024);
    }

    #[test]
    fn a_panic_while_preparing_is_an_audited_error_and_nothing_runs() {
        let dir = tempfile::tempdir().unwrap();
        let ran = RefCell::new(false);
        let err = pipeline(dir.path(), 1)
            .run_prepared::<()>(
                "t.f",
                || panic!("payload topsecret-value-0123456789"),
                || {
                    *ran.borrow_mut() = true;
                    Ok(())
                },
                |()| Ok(()),
                |()| Ok(json!(1)),
            )
            .unwrap_err();
        assert_eq!(err.message, "host function `t.f` panicked");
        assert!(!*ran.borrow());
        let lines = log_lines(dir.path());
        assert_eq!((lines.len(), lines[0]["outcome"].clone()), (1, json!("error")));
    }
    #[test]
    fn audit_log_disabled_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = ader_config::Hooks { log: false, truncate_kb: 1, ..ader_config::Config::default().hooks };
        let p = Pipeline::from_config(dir.path(), &hooks, Redactor::default());
        p.run(&call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(1))).unwrap();
        assert!(!dir.path().join(".ader").exists());
    }

    #[test]
    fn finished_calls_are_handed_out_once_redacted_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = ader_config::Hooks { log: false, truncate_kb: 1, ..ader_config::Config::default().hooks };
        let p = Pipeline::from_config(
            dir.path(),
            &hooks,
            Redactor::new(["topsecret-value-0123456789".to_string()]),
        );
        let secret =
            Call { function: "t.f", log_args: json!({"path": "topsecret-value-0123456789"}), truncate: &[] };
        let blocked = p.run(&secret, || Err::<(), _>(violation().into()), |()| Ok(()), |()| Ok(json!(1)));
        assert!(blocked.is_err());
        let (calls, dropped) = p.take_calls();
        assert_eq!(dropped, 0);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, json!({"path": MARKER}));
        assert_eq!(
            (calls[0].outcome, calls[0].violation.as_deref(), calls[0].rule.as_deref()),
            (Outcome::Violation, Some("policy"), Some("allow.write"))
        );
        // The buffer is emptied by taking, and a call past the cap is counted, not kept.
        assert_eq!(p.take_calls(), (Vec::new(), 0));
        for _ in 0..MAX_PENDING_CALLS + 3 {
            p.run(&call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(1))).unwrap();
        }
        let (calls, dropped) = p.take_calls();
        assert_eq!((calls.len(), dropped), (MAX_PENDING_CALLS, 3));
    }

    /// The call that started first finishes last: both streams list it last, with the lower `seq`.
    #[test]
    fn both_streams_list_calls_in_completion_order_with_the_same_seq() {
        use std::sync::mpsc::channel;

        let dir = tempfile::tempdir().unwrap();
        let p = pipeline(dir.path(), 1);
        let (started, first_started) = channel::<()>();
        let (finish, first_may_finish) = channel::<()>();
        let first_may_finish = std::sync::Mutex::new(first_may_finish);
        // The senders live where they are used: if either call fails, the receiver it feeds is
        // disconnected and the other side panics instead of waiting for ever.
        let p = &p;
        std::thread::scope(move |scope| {
            let slow = scope.spawn(move || {
                p.run(
                    &call(&[]),
                    || Ok(()),
                    |()| Ok(()),
                    |()| {
                        started.send(()).unwrap();
                        first_may_finish.lock().unwrap().recv().unwrap();
                        Ok(json!(1))
                    },
                )
            });
            first_started.recv().unwrap();
            p.run(&call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(2))).unwrap();
            finish.send(()).unwrap();
            slow.join().unwrap().unwrap();
        });
        let (calls, _) = p.take_calls();
        let logged = log_lines(dir.path());
        assert_eq!(calls.iter().map(|c| c.seq.clone()).collect::<Vec<_>>(), [json!(2), json!(1)]);
        assert_eq!(logged.iter().map(|l| l["seq"].clone()).collect::<Vec<_>>(), [json!(2), json!(1)]);
    }

    #[test]
    fn a_call_numbered_by_its_caller_keeps_that_number_and_others_never_repeat_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = pipeline(dir.path(), 1);
        let (first, second) = (p.next_seq(), p.next_seq());
        // Run out of order: the number belongs to the call, not to its arrival.
        p.run_numbered(Some(second), &call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(2))).unwrap();
        p.run_numbered(Some(first), &call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(1))).unwrap();
        p.run(&call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(3))).unwrap();
        let (calls, _) = p.take_calls();
        assert_eq!(calls.iter().map(|c| c.seq.clone()).collect::<Vec<_>>(), [json!(2), json!(1), json!(3)]);
    }

    /// Once the audit log is full it stops, the events go on: lines and events are matched by `seq`.
    #[test]
    fn when_the_audit_log_is_full_the_events_go_on_and_seq_still_matches() {
        let dir = tempfile::tempdir().unwrap();
        let p =
            Pipeline::new(dir.path(), Redactor::default(), Some(AuditLog::with_limit(dir.path(), 1500)), 1);
        for _ in 0..30 {
            p.run(&call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(1))).unwrap();
        }
        let (calls, dropped) = p.take_calls();
        assert_eq!((calls.len(), dropped), (30, 0));
        let lines = log_lines(dir.path());
        let (closing, written) = lines.split_last().unwrap();
        assert_eq!(closing["event"], "log_full");
        assert!(!written.is_empty() && written.len() < 30, "{}", written.len());
        for (call, line) in calls.iter().zip(written) {
            assert_eq!(call.seq, line["seq"]);
        }
    }

    /// `seq` is the number events and audit lines are matched by: a registered secret that spells
    /// it does not turn it into the marker.
    #[test]
    fn a_secret_that_spells_the_call_number_does_not_hide_it() {
        let dir = tempfile::tempdir().unwrap();
        // Eight bytes: the redactor ignores shorter secrets, so a shorter one would pass
        // whether or not the number is exempt.
        let p = Pipeline::new(
            dir.path(),
            Redactor::new(["12345678".to_string()]),
            Some(AuditLog::new(dir.path())),
            1,
        );
        p.run_numbered(Some(12345678), &call(&[]), || Ok(()), |()| Ok(()), |()| Ok(json!(0))).unwrap();
        let (calls, _) = p.take_calls();
        assert_eq!(calls[0].seq, json!(12345678));
        assert_eq!(log_lines(dir.path())[0]["seq"], json!(12345678));
    }

    #[test]
    fn reported_calls_equal_the_audit_records() {
        let dir = tempfile::tempdir().unwrap();
        let p = pipeline(dir.path(), 1);
        let big = Call { function: "t.f", log_args: json!({"text": "a".repeat(5000)}), truncate: &[] };
        let secret =
            Call { function: "t.f", log_args: json!({"path": "topsecret-value-0123456789"}), truncate: &[] };
        for c in [&big, &secret] {
            p.run(c, || Ok(()), |()| Ok(()), |()| Ok(json!(1))).unwrap();
        }
        let (calls, _) = p.take_calls();
        let logged = log_lines(dir.path());
        assert_eq!(calls.len(), logged.len());
        for (call, line) in calls.iter().zip(&logged) {
            assert_eq!(call.args, line["args"]);
            assert_eq!(call.function, line["function"]);
            assert_eq!(call.duration_ms, line["duration_ms"]);
        }
        assert_eq!(calls[0].args, json!({"omitted": "arguments too large to log"}));
        assert_eq!(calls[1].args, json!({"path": MARKER}));
    }
}
