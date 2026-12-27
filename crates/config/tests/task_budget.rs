//! `read_mb`, `write_mb`, `exec_max` and `task_min`: defaults and accepted values.

use std::path::Path;
use std::time::Duration;

use ader_config::{Budget, Config, ConfigError};

fn budget(line: &str) -> Result<Budget, ConfigError> {
    Config::parse(&format!("[budget]\n{line}\n"), Path::new("ader.toml")).map(|c| c.budget)
}

#[test]
fn defaults() {
    let b = Config::default().budget;
    assert_eq!((b.read_mb, b.write_mb, b.exec_max, b.task_time), (50, 10, 200, None));
}

#[test]
fn values_are_positive_whole_numbers_up_to_a_bound() {
    for (key, max) in
        [("read_mb", 1_048_576), ("write_mb", 1_048_576), ("exec_max", 1_000_000), ("task_min", 10_080)]
    {
        for good in [1, max] {
            budget(&format!("{key} = {good}")).unwrap_or_else(|e| panic!("{key} = {good}: {e}"));
        }
        for bad in
            ["0".to_owned(), "-1".to_owned(), "1.5".to_owned(), "\"1\"".to_owned(), (max + 1).to_string()]
        {
            let e = budget(&format!("{key} = {bad}")).expect_err(&bad);
            let field = format!("budget.{key}");
            assert_eq!((e.line, e.field), (Some(2), Some(field)), "{key} = {bad}");
        }
    }
    assert_eq!(budget("task_min = 3").unwrap().task_time, Some(Duration::from_secs(180)));
}
