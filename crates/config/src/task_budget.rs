//! The budgets that count over a whole task: `read_mb`, `write_mb`, `exec_max` and `task_min`.
//! docs/budgets.md describes them for users.

use std::time::Duration;

use toml_edit::TableLike;

use crate::{Budget, Config, ConfigError, Source};

pub(crate) const READ_MB: u64 = 50;
pub(crate) const WRITE_MB: u64 = 10;
pub(crate) const EXEC_MAX: u64 = 200;

const MB_LIMIT: u64 = 1_048_576;
const EXEC_LIMIT: u64 = 1_000_000;
/// One week.
const MIN_LIMIT: u64 = 7 * 24 * 60;

impl Source<'_> {
    pub(crate) fn task_budgets(&self, table: &dyn TableLike, out: &mut Budget) -> Result<(), ConfigError> {
        if let Some(item) = table.get("read_mb") {
            out.read_mb = self.bounded(item, "budget.read_mb", MB_LIMIT)?;
        }
        if let Some(item) = table.get("write_mb") {
            out.write_mb = self.bounded(item, "budget.write_mb", MB_LIMIT)?;
        }
        if let Some(item) = table.get("exec_max") {
            out.exec_max = self.bounded(item, "budget.exec_max", EXEC_LIMIT)?;
        }
        if let Some(item) = table.get("task_min") {
            let minutes = self.bounded(item, "budget.task_min", MIN_LIMIT)?;
            out.task_time = Some(Duration::from_secs(minutes * 60));
        }
        Ok(())
    }
}

/// `task_min` is a limit like the others, except that it can be unset.
pub(crate) fn longer(global: &Option<Duration>, project: &Option<Duration>) -> Option<String> {
    let minutes = |d: &Duration| d.as_secs() / 60;
    match (global, project) {
        (Some(g), Some(p)) if p > g => {
            Some(format!("{} is above the global limit {}", minutes(p), minutes(g)))
        }
        _ => None,
    }
}

/// The lines of [`Config::prompt_section`] about these budgets and `hooks.deny`: limits only,
/// never what is used of them.
pub(crate) fn prompt_lines(config: &Config) -> String {
    let budget = &config.budget;
    let mut text = format!(
        "- per task: {} MB read with fs.read, {} MB written with fs.write, {} programs started with exec\n",
        budget.read_mb, budget.write_mb, budget.exec_max
    );
    if let Some(time) = budget.task_time {
        text.push_str(&format!("- time per task: {} min\n", time.as_secs() / 60));
    }
    let mut deny: Vec<String> = config.hooks.deny.iter().map(|rule| format!("\"{rule}\"")).collect();
    deny.sort();
    deny.dedup();
    if !deny.is_empty() {
        text.push_str(&format!(
            "- denied paths and commands, also where allowed above: {}\n",
            deny.join(", ")
        ));
    }
    text.push_str(crate::env_files::prompt_line(config));
    text
}
