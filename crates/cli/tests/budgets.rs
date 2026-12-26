//! Budgets and deny patterns of the real binary: the global file, the project file, the event
//! stream. The provider is a local mock.

mod common;

use std::fs;
use std::path::Path;
use std::process::Output;

use common::task::{self, events};
use serde_json::{json, Value};

fn run(dir: &Path, global: &Path, scripts: &[&str]) -> Output {
    task::run(dir, global, scripts, |_| {})
}

fn project(config: &str) -> (tempfile::TempDir, tempfile::TempDir) {
    let (dir, global) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(dir.path().join("ader.toml"), config).unwrap();
    (dir, global)
}

/// A program can print what the sandbox prints when it cannot start one. It must not get its
/// start back for that.
#[test]
fn a_program_that_looks_like_a_failed_sandbox_still_counts() {
    common::each_backend(|backend| {
        let dir = tempfile::tempdir().unwrap();
        let h = common::host(dir.path(), backend, |c| c.budget.exec_max = 1);
        let first = common::sh(&h, "echo 'ader-sandbox: no such thing' >&2; exit 125");
        assert!(first["violation"].as_str().unwrap().contains("could not start"), "{first}");
        assert_eq!(common::sh(&h, "exit 0")["rule"], "budget.exec_max");
    });
}

#[test]
fn the_event_names_the_budget_that_ended_the_task() {
    let (dir, global) = project("[budget]\ntokens = 50\n");
    let out = run(dir.path(), global.path(), &["return 1"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let exceeded = events(&out, "budget_exceeded");
    assert_eq!(exceeded.len(), 1);
    assert_eq!(
        (&exceeded[0]["rule"], &exceeded[0]["used"], &exceeded[0]["limit"]),
        (&json!("budget.tokens"), &json!(120), &json!(50))
    );
}

#[test]
fn a_project_cannot_lift_what_the_global_file_denies() {
    let (dir, global) = project("[hooks]\ndeny = []\n");
    fs::write(global.path().join("ader.toml"), "[hooks]\ndeny = [\"**/.env*\"]\n[budget]\nwrite_mb = 1\n")
        .unwrap();
    fs::write(dir.path().join(".env"), "TOKEN=abc").unwrap();
    let write = "await tools.fs.write({ path: 'big', content: 'x'.repeat(700000) }); ";
    let out = run(
        dir.path(),
        global.path(),
        &["return await tools.fs.read({ path: './.env' })", &format!("{write}{write}")],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let calls: Vec<_> = events(&out, "host_call")
        .iter()
        .map(|e| (e["outcome"].clone(), e["violation"].clone(), e["rule"].clone()))
        .collect();
    assert_eq!(
        calls,
        [
            (json!("violation"), json!("deny"), json!("hooks.deny")),
            (json!("ok"), Value::Null, Value::Null),
            (json!("violation"), json!("budget"), json!("budget.write_mb")),
        ]
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("TOKEN=abc"));

    fs::write(dir.path().join("ader.toml"), "[budget]\nwrite_mb = 2\n").unwrap();
    let out = run(dir.path(), global.path(), &[]);
    assert_eq!(out.status.code(), Some(2));
    let error = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(error.starts_with("ader.toml:2: budget.write_mb: loosens the global rule"), "{error}");
}
