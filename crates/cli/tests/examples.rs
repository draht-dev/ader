//! The workspaces in `examples/`: the script in each README does what the README says, with just the permissions that
//! the `ader.toml` beside it asks for.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::task;
use tempfile::TempDir;

/// Needs the network.
const ONLINE: &str = "outdated-packages";

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples")
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(Result::unwrap) {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// An example in a folder of its own, after `ader trust`.
struct Workspace {
    dir: TempDir,
    asks: String,
}

impl Workspace {
    fn new(name: &str) -> Self {
        let w = Self { dir: TempDir::new().unwrap(), asks: String::new() };
        copy(&examples().join(name), &w.root());
        fs::create_dir(w.global()).unwrap();
        let bwrap = common::bwrap_path().map_or(String::new(), |p| format!("bwrap_path = {p:?}\n"));
        let off = if common::working_backends().is_empty() { "backend = \"off\"\n" } else { "" };
        fs::write(w.global().join("ader.toml"), format!("[sandbox]\n{off}{bwrap}")).unwrap();
        let mut trust = Command::new(common::HELPER);
        trust.args(["trust", "--yes"]).current_dir(w.root()).env("ADER_CONFIG_HOME", w.global());
        let out = trust.output().unwrap();
        assert!(out.status.success(), "{name}: {out:?}");
        Self { asks: String::from_utf8(out.stdout).unwrap(), ..w }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    fn global(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root().join(path)).unwrap()
    }

    /// Runs the script of the README and gives back the session log, which holds what it returned.
    fn solve(&self) -> String {
        let readme = self.read("README.md");
        let script = readme.split("```js\n").nth(1).unwrap().split("```").next().unwrap();
        // No event holds what a script returns, but the session log does.
        let out = task::run(&self.root(), &self.global(), &[script], |_| {});
        let ends = task::events(&out, "script_end");
        assert!(out.status.success() && ends.len() == 1 && ends[0]["ok"] == true, "{out:?}");
        let sessions = self.root().join(".ader/sessions");
        let logs =
            fs::read_dir(sessions).unwrap().map(|log| fs::read_to_string(log.unwrap().path()).unwrap());
        logs.collect()
    }
}

fn no_node() -> bool {
    let missing = !common::on_path("node");
    if missing {
        eprintln!("SKIPPED: `node` is not on PATH");
    }
    missing
}

#[test]
fn every_example_is_listed_and_has_a_script_and_valid_settings() {
    let list = fs::read_to_string(examples().join("README.md")).unwrap();
    let mut names = Vec::new();
    for entry in fs::read_dir(examples()).unwrap().map(Result::unwrap) {
        if !entry.file_type().unwrap().is_dir() {
            continue;
        }
        let name = entry.file_name().into_string().unwrap();
        let w = Workspace::new(&name);
        let readme = w.read("README.md");
        assert!(list.contains(&format!("]({name})")) && readme.matches("```js\n").count() == 1, "{name}");
        // Who reads it knows whether something has to be allowed first.
        assert_eq!(
            readme.contains("\nader trust"),
            !w.asks.contains("asks for nothing"),
            "{name}: {}",
            w.asks
        );
        names.push(name);
    }
    assert!(names.len() >= 7 && names.iter().any(|name| name == ONLINE), "{names:?}");
}

#[test]
fn the_logs_lead_to_the_deployment() {
    let said = Workspace::new("log-triage").solve();
    for part in ["no free connection in pool", "2.14.0", "09:41", "payments answered 503"] {
        assert!(said.contains(part), "no {part}");
    }
}

#[test]
fn the_report_counts_every_order_once() {
    let w = Workspace::new("sales-report");
    w.solve();
    let report = w.read("out/report.md");
    let sum = |rows: &str| -> f64 {
        let cells = report.lines().filter(|l| l.starts_with("| ") && l.contains(rows));
        cells.filter_map(|l| l.split('|').nth(2)?.trim().parse::<f64>().ok()).sum()
    };
    let all: f64 = report.lines().filter_map(|l| l.split('|').nth(2)?.trim().parse::<f64>().ok()).sum();
    let months = sum("2026-");
    assert!(months > 100_000.0 && (all - 2.0 * months).abs() < 0.1, "{report}");
    assert!(report.contains("- twice: O-") && report.contains("- unknown customer: O-"), "{report}");
}

#[test]
fn the_drift_of_all_places_is_found() {
    let w = Workspace::new("env-drift");
    w.solve();
    let found = w.read("drift.md");
    for line in [
        "production: billing needs INVOICE_BUCKET",
        "production: web needs FEATURE_GIFT_CARDS",
        "production: SENDGRID_KEY is set",
        "staging: search needs INDEX_SHARDS",
        "staging: INDEX_SHARD is set",
        ".env.example of mailer: MAIL_FROM is missing",
        ".env.example of web: ANALYTICS_ID is not read",
    ] {
        assert!(found.contains(line), "no {line} in {found}");
    }
    assert_eq!(found.lines().filter(|line| line.starts_with("- ")).count(), 7, "{found}");
}

#[test]
fn all_callers_change_and_the_tests_still_pass() {
    if no_node() {
        return;
    }
    let w = Workspace::new("api-change");
    let said = w.solve();
    assert!(said.contains("pass 18") && said.contains("fail 0"), "{said}");
    assert!(w.read("src/pages/shipping.mjs").contains("formatPrice(amount, { currency, cents: showCents })"));
    assert!(w.read("src/pages/cart.mjs").contains("// The old page called formatPrice(amount) and"));
}

#[test]
fn the_failures_come_with_the_source() {
    if no_node() {
        return;
    }
    let said = Workspace::new("fix-tests").solve();
    for part in
        ["accents", "anything else throws", "at the end", "a discount is rounded", "export function slug"]
    {
        assert!(said.contains(part), "no {part} in {said}");
    }
}

#[test]
fn comments_of_closed_tickets_go_and_the_others_stay() {
    if no_node() {
        return;
    }
    let w = Workspace::new("ticket-server");
    w.solve();
    let code: String = ["login", "search", "export", "upload", "calendar"]
        .map(|name| w.read(&format!("src/{name}.mjs")))
        .concat();
    for (id, open) in [
        (103, false),
        (118, false),
        (127, false),
        (166, false),
        (109, true),
        (131, true),
        (142, true),
        (155, true),
    ] {
        assert_eq!(code.contains(&format!("TODO(#{id})")), open, "{id}");
    }
}

/// `cargo test -p ader --test examples -- --ignored` with a network.
#[test]
#[ignore = "asks registry.npmjs.org"]
fn the_registry_answers_for_every_package() {
    let w = Workspace::new(ONLINE);
    w.solve();
    let table = w.read("outdated.md");
    assert!(table.lines().count() == 14 && table.contains("| typescript | 4.9.4 |"), "{table}");
}
