//! Command line parsing. Pure: no I/O, no config, so `--help` and `--version` stay cheap.

use std::path::PathBuf;

use ader_config::EFFORT_LEVELS;
use lexopt::prelude::*;

pub const USAGE: &str = "\
Usage: ader -p <task> [options]

ader runs a coding agent with exactly one tool, `codemode`, in a project directory.

Options:
  -p, --print <task>     Run the task and print the final answer ('-' reads it from stdin)
  -C <dir>               Project root (default: current directory)
      --model <p/id>     Model as provider/id, overrides model.use (anthropic/claude-haiku-5-5, openai/<model>,
                         openrouter/<vendor>/<model>, openai-compat/<model>); keys and base URLs
                         come from the environment (README: Providers)
      --effort <level>   Effort: low, medium, high, xhigh or max
      --no-session       Do not write a session log to .ader/sessions/
  -V, --version          Print the version
  -h, --help             Print this help

Exit codes: 0 done, 1 error, 2 usage, 3 token budget exceeded, 130 cancelled.";

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Version,
    Run(Options),
}

#[derive(Debug, PartialEq)]
pub struct Options {
    /// `None` when the task is read from stdin.
    pub task: Option<String>,
    pub root: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session: bool,
}

/// Returns a one-line message for a usage error.
pub fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Command, String> {
    let mut parser = lexopt::Parser::from_args(args);
    let mut task: Option<Option<String>> = None;
    let mut root = None;
    let mut model = None;
    let mut effort = None;
    let mut session = true;
    let err = |e: lexopt::Error| e.to_string();
    while let Some(arg) = parser.next().map_err(err)? {
        match arg {
            Short('h') | Long("help") => return Ok(Command::Help),
            Short('V') | Long("version") => return Ok(Command::Version),
            Short('p') | Long("print") => {
                let value = parser.value().map_err(|_| "missing task: -p needs a value".to_owned())?;
                let text = value.into_string().map_err(|_| "the task is not valid UTF-8".to_owned())?;
                task = Some((text != "-").then_some(text));
            }
            Short('C') => root = Some(PathBuf::from(parser.value().map_err(err)?)),
            Long("model") => model = Some(parser.value().map_err(err)?.string().map_err(err)?),
            Long("effort") => {
                let level = parser.value().map_err(err)?.string().map_err(err)?;
                if !EFFORT_LEVELS.contains(&level.as_str()) {
                    return Err(format!(
                        "--effort expects one of {}, got `{level}`",
                        EFFORT_LEVELS.join(", ")
                    ));
                }
                effort = Some(level);
            }
            Long("no-session") => session = false,
            other => return Err(other.unexpected().to_string()),
        }
    }
    let Some(task) = task else { return Err("missing task: use -p \"<task>\"".into()) };
    if let Some(m) = &model {
        if !m.split_once('/').is_some_and(|(p, id)| !p.is_empty() && !id.is_empty()) {
            return Err(format!("--model expects provider/model, got `{m}`"));
        }
    }
    Ok(Command::Run(Options { task, root, model, effort, session }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(std::ffi::OsString::from))
    }

    #[test]
    fn parses_a_full_command_line() {
        let Ok(Command::Run(o)) = parse_str(&[
            "-C",
            "/p",
            "--print",
            "fix it",
            "--model",
            "anthropic/x",
            "--effort",
            "high",
            "--no-session",
        ]) else {
            panic!("expected a run")
        };
        assert_eq!(o.task.as_deref(), Some("fix it"));
        assert_eq!(
            (o.root, o.model, o.effort, o.session),
            (Some("/p".into()), Some("anthropic/x".into()), Some("high".into()), false)
        );
    }

    #[test]
    fn dash_means_stdin() {
        let Ok(Command::Run(o)) = parse_str(&["-p", "-"]) else { panic!("expected a run") };
        assert_eq!(o.task, None);
    }

    #[test]
    fn rejects_bad_usage() {
        for args in [
            &["--bogus"][..],
            &[][..],
            &["-p"][..],
            &["-p", "t", "extra"][..],
            &["-p", "t", "--effort", "wild"][..],
            &["-p", "t", "--model", "nomodel"][..],
        ] {
            assert!(parse_str(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn help_and_version_win() {
        assert_eq!(parse_str(&["-h"]), Ok(Command::Help));
        assert_eq!(parse_str(&["-p", "t", "--version"]), Ok(Command::Version));
    }
}
