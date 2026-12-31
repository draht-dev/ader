//! `ader --cache-report`: what the prompt cache did in a project (docs/cache.md).

use std::path::PathBuf;
use std::process::ExitCode;

use ader_core::{CacheReport, CacheTotals, Misses};

use crate::sanitize::one_line;
use crate::{events, root_fault, say, sink, USAGE_ERROR};

/// The text report shows this many of the last tasks; the JSON one has all.
const TASKS: usize = 10;
const MAX_NAME_CHARS: usize = 60;

pub fn report(root: Option<PathBuf>, json: bool) -> ExitCode {
    let root = root.unwrap_or_else(|| PathBuf::from("."));
    if let Some(why) = root_fault(&root) {
        // Not the path: a credential of the handover, which was not read, would not be masked in it.
        say(format_args!("ader: the project folder {why}"));
        return ExitCode::from(USAGE_ERROR);
    }
    let report = match CacheReport::load(&root) {
        Ok(Some(report)) => report,
        // Nothing measured yet is a result, not a failure.
        Ok(None) => CacheReport::default(),
        Err(e) => {
            say(format_args!("ader: cannot read .ader/costs.jsonl: {e}"));
            return ExitCode::FAILURE;
        }
    };
    if json {
        events::write_line(&report.json());
    } else {
        sink::answer(&text(&report));
    }
    ExitCode::SUCCESS
}

fn text(report: &CacheReport) -> String {
    if report.total.requests == 0 {
        return "No request to a model is in .ader/costs.jsonl yet.".into();
    }
    let mut out = String::from("Prompt cache, from .ader/costs.jsonl\n\n");
    let row = |out: &mut String, name: &str, cells: [String; 7]| {
        let [requests, rate, later, read, write, uncached, saved] = cells;
        out.push_str(&format!(
            "{name:<36} {requests:>8} {rate:>8} {later:>8} {read:>12} {write:>11} {uncached:>10}  {saved}\n"
        ));
    };
    let header =
        ["requests", "hit rate", "turn 2+", "read", "written", "uncached", "saved"].map(str::to_owned);
    row(&mut out, "", header);
    let mut group = |title: &str, rows: &mut dyn Iterator<Item = (&String, &CacheTotals)>| {
        let mut rows = rows.peekable();
        if rows.peek().is_none() {
            return;
        }
        out.push_str(&format!("{title}\n"));
        for (name, totals) in rows {
            row(&mut out, &format!("  {}", one_line(name, MAX_NAME_CHARS)), cells(totals));
        }
    };
    group("all", &mut std::iter::once((&"total".to_owned(), &report.total)));
    group("by provider", &mut report.providers.iter());
    group("by model", &mut report.models.iter());
    group("by role", &mut report.roles.iter());
    let hidden = report.tasks.len().saturating_sub(TASKS);
    let title = if hidden > 0 {
        format!("by task, the last {TASKS} of {}", report.tasks.len())
    } else {
        "by task".into()
    };
    group(&title, &mut report.tasks[hidden..].iter().map(|(run, totals)| (run, totals)));
    out.push('\n');
    if report.misses.is_empty() {
        out.push_str("No cache miss.\n");
    } else {
        out.push_str("Tokens the provider had to process again\n");
        for miss in &report.misses {
            out.push_str(&format!("  {:>10} in {:>4} × {}\n", miss.tokens, miss.requests, why(miss)));
        }
    }
    if report.total.unreported > 0 {
        out.push_str(&format!(
            "{} requests without a cache count are in no rate.\n",
            report.total.unreported
        ));
    }
    if report.total.unpriced > 0 {
        out.push_str(&format!(
            "{} requests without a known price are not in \"saved\".\n",
            report.total.unpriced
        ));
    }
    if report.skipped > 0 {
        out.push_str(&format!("{} lines of the log could not be read.\n", report.skipped));
    }
    out
}

fn cells(t: &CacheTotals) -> [String; 7] {
    let percent = |rate: Option<f64>| rate.map_or("-".into(), |r| format!("{:.1}%", r * 100.0));
    let saved = t.saved_usd().map_or("-".into(), |saved| {
        let sign = if saved < 0.0 { "-" } else { "" };
        let share = if t.uncached_cost_usd > 0.0 {
            format!(" ({:.0}%)", saved / t.uncached_cost_usd * 100.0)
        } else {
            String::new()
        };
        format!("{sign}${:.4}{share}", saved.abs())
    });
    [
        t.requests.to_string(),
        percent(t.hit_rate()),
        percent(t.later_hit_rate()),
        t.read.to_string(),
        t.write.to_string(),
        t.uncached.to_string(),
        saved,
    ]
}

/// What changed, for a miss that ader did not expect ([`ader_core::CacheMiss::is_regression`]).
pub fn what_changed(reason: &str) -> &'static str {
    if reason == "prefix_changed" {
        "the tools or the system prompt"
    } else {
        "an earlier message"
    }
}

fn why(miss: &Misses) -> String {
    match (miss.reason.as_str(), miss.between_tasks) {
        ("first_request", _) => "first request to a model, nothing was cached yet".into(),
        ("expired", _) => "the cache had expired; model.cache_ttl = \"1h\" bridges pauses of up to an hour".into(),
        ("model_changed", _) => "another model of the role took over".into(),
        ("prefix_changed", true) => {
            "the prompt prefix changed since the task before (ader version, ader.toml, AGENTS.md, skills or tools)".into()
        }
        (reason @ ("prefix_changed" | "history_changed"), false) => {
            format!("{} changed during a conversation: a defect, please report it", what_changed(reason))
        }
        ("unexplained", _) => "the same bytes were sent in time, but the provider did not have them".into(),
        (other, _) => one_line(other, MAX_NAME_CHARS),
    }
}
