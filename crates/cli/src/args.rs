//! Command line parsing. Pure: no I/O, no config, so `--help` and `--version` stay cheap.

use std::path::PathBuf;

use ader_config::{ModelChoice, CACHE_TTLS, EFFORT_LEVELS};
use lexopt::prelude::*;

pub const USAGE: &str = "\
Usage: ader -p <task> [options]
       ader --mode rpc [options]
       ader [options]                 (on a terminal: one prompt after the other, see docs/repl.md)
       ader trust [-C <dir>] [--yes]  Show what the project's ader.toml asks for beyond your own settings,
                                      and allow it for this project (docs/config.md)

ader runs a coding agent with exactly one tool, `codemode`, in a project directory.

Options:
  -p, --print <task>     Run the task and print the final answer ('-' reads it from stdin)
      --mode <mode>      text (default): final answer on stdout; json: one JSON event per line
                         on stdout; rpc: JSONL commands on stdin, events and responses on stdout
                         (see docs/events.md). rpc takes no -p.
  -C <dir>               Project root (default: current directory)
      --model <p/id>     Model as provider/id, overrides model.use (anthropic/claude-haiku-5-5, openai/<model>,
                         openrouter/<vendor>/<model>, openai-compat/<model>); keys and base URLs
                         come from the environment (README: Providers). A name without a slash is a
                         role of .draht/router.json: a chain of models with fallback (docs/router.md)
      --pick-model       Open the model picker before the first terminal prompt
      --effort <level>   Effort: low, medium, high, xhigh or max
      --cache-ttl <t>    How long Anthropic keeps the cached prompt: 5m (default) or 1h (docs/cache.md)
      --cache-report     Show what the prompt cache read, missed and saved in this project, and exit;
                         with --mode json as one line of JSON
      --no-session       Do not write a session log or a cost log to .ader/
  -V, --version          Print the version
  -h, --help             Print this help

Exit codes: 0 done, 1 error, 2 usage or a project file that loosens the global one,
            3 token or time budget exceeded, 129 hangup, 130 cancelled
Documents:  https://github.com/draht-dev/ader/tree/main/docs";

/// What ader writes to stdout and where the task comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Text,
    Json,
    Rpc,
    /// Text mode without a task, on a terminal: prompts are read line by line.
    Repl,
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Version,
    CacheReport {
        root: Option<PathBuf>,
        json: bool,
    },
    /// `yes`: without a question.
    Trust {
        root: Option<PathBuf>,
        yes: bool,
    },
    Run(Options),
}

#[derive(Debug, PartialEq)]
pub struct Options {
    pub mode: Mode,
    /// `None` when the task is read from stdin, and always in rpc mode and in the REPL.
    pub task: Option<String>,
    pub root: Option<PathBuf>,
    pub model: Option<String>,
    pub pick_model: bool,
    pub effort: Option<String>,
    pub cache_ttl: Option<String>,
    pub session: bool,
}

/// Returns a one-line message for a usage error. `terminal` says whether stdin is one: only then a
/// command line without a task starts the REPL.
pub fn parse(args: impl IntoIterator<Item = std::ffi::OsString>, terminal: bool) -> Result<Command, String> {
    let mut args = args.into_iter().peekable();
    if args.next_if(|arg| arg == "trust").is_some() {
        return trust(lexopt::Parser::from_args(args));
    }
    let mut parser = lexopt::Parser::from_args(args);
    let mut task: Option<Option<String>> = None;
    let mut mode = Mode::Text;
    let mut root = None;
    let mut model = None;
    let mut pick_model = false;
    let mut effort = None;
    let mut cache_ttl = None;
    let mut cache_report = false;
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
            Long("mode") => {
                let value = parser.value().map_err(err)?.string().map_err(err)?;
                mode = match value.as_str() {
                    "text" => Mode::Text,
                    "json" => Mode::Json,
                    "rpc" => Mode::Rpc,
                    _ => return Err(format!("--mode expects text, json or rpc, got `{value}`")),
                };
            }
            Short('C') => root = Some(PathBuf::from(parser.value().map_err(err)?)),
            Long("pick-model") => pick_model = true,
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
            Long("cache-ttl") => {
                let ttl = parser.value().map_err(err)?.string().map_err(err)?;
                if !CACHE_TTLS.contains(&ttl.as_str()) {
                    return Err(format!("--cache-ttl expects {}, got `{ttl}`", CACHE_TTLS.join(" or ")));
                }
                cache_ttl = Some(ttl);
            }
            Long("cache-report") => cache_report = true,
            Long("no-session") => session = false,
            other => return Err(other.unexpected().to_string()),
        }
    }
    if cache_report {
        return match (mode, task) {
            (Mode::Rpc, _) => Err("--cache-report has no rpc mode".into()),
            (_, Some(_)) => Err("--cache-report runs no task, so it takes no -p".into()),
            (mode, None) => Ok(Command::CacheReport { root, json: mode == Mode::Json }),
        };
    }
    let task = match (mode, task) {
        (Mode::Rpc, Some(_)) => return Err("--mode rpc takes its tasks as prompt commands, not -p".into()),
        (Mode::Rpc, None) => None,
        (_, Some(task)) => task,
        (Mode::Text, None) if terminal => {
            mode = Mode::Repl;
            None
        }
        (_, None) => return Err("missing task: use -p \"<task>\"".into()),
    };
    if let Some(m) = &model {
        if ModelChoice::parse(m).is_none() {
            return Err(format!("--model expects provider/model or a role name, got `{m}`"));
        }
    }
    if pick_model && (mode != Mode::Repl || model.is_some()) {
        return Err("--pick-model requires a terminal session without --model".into());
    }
    Ok(Command::Run(Options { mode, task, root, model, pick_model, effort, cache_ttl, session }))
}

/// What follows `trust`.
fn trust(mut parser: lexopt::Parser) -> Result<Command, String> {
    let err = |e: lexopt::Error| e.to_string();
    let (mut root, mut yes) = (None, false);
    while let Some(arg) = parser.next().map_err(err)? {
        match arg {
            Short('h') | Long("help") => return Ok(Command::Help),
            Short('C') => root = Some(PathBuf::from(parser.value().map_err(err)?)),
            Long("yes") => yes = true,
            other => return Err(other.unexpected().to_string()),
        }
    }
    Ok(Command::Trust { root, yes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(std::ffi::OsString::from), false)
    }

    #[test]
    fn only_text_mode_without_a_task_on_a_terminal_is_the_repl() {
        let mode = |args: &[&str], terminal| match parse(args.iter().map(std::ffi::OsString::from), terminal)
        {
            Ok(Command::Run(o)) => Some((o.mode, o.task)),
            _ => None,
        };
        assert_eq!(mode(&["--model", "a/b"], true), Some((Mode::Repl, None)));
        assert_eq!(mode(&["--pick-model"], true), Some((Mode::Repl, None)));
        assert_eq!(mode(&["--pick-model", "-p", "hi"], true), None);
        assert_eq!(mode(&["--pick-model", "--mode", "rpc"], true), None);
        assert_eq!(mode(&["--pick-model", "--model", "a/b"], true), None);
        assert_eq!(mode(&["--model", "a/b"], false), None);
        assert_eq!(mode(&["--mode", "json"], true), None);
        assert_eq!(mode(&["-p", "-"], true), Some((Mode::Text, None)));
        assert_eq!(mode(&["--mode", "rpc"], true), Some((Mode::Rpc, None)));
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
            (o.mode, o.root, o.model, o.effort, o.session),
            (Mode::Text, Some("/p".into()), Some("anthropic/x".into()), Some("high".into()), false)
        );
    }

    #[test]
    fn parses_the_modes() {
        for (value, mode) in [("text", Mode::Text), ("json", Mode::Json)] {
            let Ok(Command::Run(o)) = parse_str(&["--mode", value, "-p", "t"]) else {
                panic!("expected a run")
            };
            assert_eq!((o.mode, o.task.as_deref()), (mode, Some("t")));
        }
        let Ok(Command::Run(o)) = parse_str(&["--mode", "rpc"]) else { panic!("expected a run") };
        assert_eq!((o.mode, o.task), (Mode::Rpc, None));
    }

    #[test]
    fn rpc_takes_no_task_and_other_modes_need_one() {
        for args in
            [&["--mode", "rpc", "-p", "t"][..], &["--mode", "json"][..], &["--mode", "tui", "-p", "t"][..]]
        {
            assert!(parse_str(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn the_cache_options() {
        let Ok(Command::Run(o)) = parse_str(&["-p", "t", "--cache-ttl", "1h"]) else {
            panic!("expected a run")
        };
        assert_eq!(o.cache_ttl.as_deref(), Some("1h"));
        let report = |args: &[&str]| parse_str(args);
        assert_eq!(report(&["--cache-report"]), Ok(Command::CacheReport { root: None, json: false }));
        assert_eq!(
            report(&["-C", "/p", "--mode", "json", "--cache-report"]),
            Ok(Command::CacheReport { root: Some("/p".into()), json: true })
        );
        for args in [
            &["-p", "t", "--cache-ttl", "2h"][..],
            &["--cache-report", "-p", "t"][..],
            &["--cache-report", "--mode", "rpc"][..],
        ] {
            assert!(report(args).is_err(), "{args:?}");
        }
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
            &["-p", "t", "--model", "openai/"][..],
            &["-p", "t", "--model", "no model"][..],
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
