//! ader: minimal coding-agent harness with exactly one tool, `codemode`.

mod args;
mod sanitize;

use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ader_config::Config;
use ader_core::{Agent, Event, Report, Task};
use ader_engine::QuickJs;
use ader_llm::Anthropic;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;

use args::{Command, Options, USAGE};
use sanitize::{one_line, sanitize};

/// Exit code of a run that ended on a usage error.
const USAGE_ERROR: u8 = 2;
/// Exit codes of a run stopped by a signal: 128 + SIGINT's number is kept for SIGTERM as well.
const EXIT_CANCELLED: i32 = 130;
const EXIT_HANGUP: i32 = 129;
/// Longest script error on a stderr line.
const MAX_ERROR_LINE_CHARS: usize = 300;

fn main() -> ExitCode {
    // The sandbox helper roles are this binary started again; they must not see the normal
    // argument parsing, config or signal handling.
    if let Some(code) = ader_sandbox::dispatch(std::env::args_os()) {
        return code;
    }
    // Nothing but argument parsing happens before this match, so `--version` and `--help`
    // never touch config, TLS or the script engine.
    let options = match args::parse(std::env::args_os().skip(1)) {
        Ok(Command::Version) => {
            println!("ader {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Command::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Run(options)) => options,
        Err(message) => return usage_error(&message),
    };
    make_non_dumpable();
    run(options)
}

/// A process that is not dumpable cannot be read through `/proc/<pid>/` by its own children
/// (the kernel then owns those files as root). Without this, any allowed program can read
/// ader's `environ` and so the API key. Best effort; other systems have no such file.
fn make_non_dumpable() {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{set_dumpable_behavior, DumpableBehavior};
        let _ = set_dumpable_behavior(DumpableBehavior::NotDumpable);
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("ader: {message}\n{USAGE}");
    ExitCode::from(USAGE_ERROR)
}

fn fail(message: impl std::fmt::Display) -> ExitCode {
    say(format_args!("ader: {message}"));
    ExitCode::from(1)
}

fn run(options: Options) -> ExitCode {
    let prompt = match options.task {
        Some(task) => task,
        None => {
            let mut text = String::new();
            if let Err(e) = io::stdin().read_to_string(&mut text) {
                return fail(format!("cannot read the task from stdin: {e}"));
            }
            text
        }
    };
    if prompt.trim().is_empty() {
        return usage_error("missing task: the task is empty");
    }

    let root = options.root.unwrap_or_else(|| PathBuf::from("."));
    let root = std::path::absolute(&root).unwrap_or(root);
    let mut config = match Config::load(&root) {
        Ok(config) => config,
        Err(e) => {
            say(e);
            return ExitCode::from(1);
        }
    };
    if let Some(model) = options.model {
        config.model.use_ = model;
    }
    if options.effort.is_some() {
        config.model.effort = options.effort;
    }
    let provider = config.model.use_.split_once('/').map_or("", |(p, _)| p);
    if provider != "anthropic" {
        return fail(format!(
            "unknown provider `{provider}` in `{}`; only `anthropic` is available",
            config.model.use_
        ));
    }
    let client = match Anthropic::from_env() {
        Ok(client) => client,
        Err(e) => return fail(e),
    };

    // The first signal asks the run to stop (children killed, temp files removed, summary
    // written); a second one ends the process at once. Ctrl-C and SIGTERM exit 130, a lost
    // terminal (SIGHUP) 129.
    let cancel = Arc::new(AtomicBool::new(false));
    let hangup = Arc::new(AtomicBool::new(false));
    for (signal, code) in [(SIGINT, EXIT_CANCELLED), (SIGTERM, EXIT_CANCELLED), (SIGHUP, EXIT_HANGUP)] {
        if flag::register_conditional_shutdown(signal, code, cancel.clone()).is_err()
            || flag::register(signal, cancel.clone()).is_err()
        {
            return fail("cannot install the signal handler");
        }
    }
    if flag::register(SIGHUP, hangup.clone()).is_err() {
        return fail("cannot install the signal handler");
    }

    let agent = Agent::new(Box::new(client), Box::new(QuickJs));
    let task = Task { prompt: &prompt, project_root: &root, config: &config, session: options.session };
    let report = agent.run(&task, &cancel, &mut |event| progress(&event));
    finish(&report, hangup.load(Ordering::Relaxed))
}

/// One line on stderr. Whatever it quotes (script errors, provider messages, paths) may carry
/// terminal control sequences, so every line passes the filter, terminal or not.
fn say(line: impl std::fmt::Display) {
    eprintln!("{}", sanitize(&line.to_string()));
}

fn progress(event: &Event) {
    match event {
        Event::ScriptFinished { index, ok: true, duration, .. } => {
            say(format_args!("script {index} ok {:.1}s", duration.as_secs_f64()));
        }
        Event::ScriptFinished { index, duration, error, .. } => {
            say(format_args!(
                "script {index} failed {:.1}s: {}",
                duration.as_secs_f64(),
                one_line(error.as_deref().unwrap_or("unknown error"), MAX_ERROR_LINE_CHARS)
            ));
        }
        Event::BudgetExceeded { used, limit } => {
            say(format_args!("ader: token budget exceeded ({used} of {limit} tokens)"));
        }
        Event::SessionError(message) => say(format_args!("ader: warning: {message}")),
        Event::TextDelta(_) | Event::ScriptStarted { .. } | Event::Turn { .. } => {}
    }
}

fn finish(report: &Report, hangup: bool) -> ExitCode {
    // A closed stdout (broken pipe) must not turn into a panic or change the exit code.
    let mut stdout = io::stdout().lock();
    if !report.final_text.is_empty() {
        // A terminal gets text without control sequences; a pipe consumer gets the exact bytes.
        let text = report.final_text.trim_end();
        let _ = if stdout.is_terminal() {
            writeln!(stdout, "{}", sanitize(text))
        } else {
            writeln!(stdout, "{text}")
        };
    }
    let _ = stdout.flush();
    if let Some(error) = &report.error {
        say(format_args!("ader: {error}"));
    }
    say(summary(report));
    let code = match (report.exit.code(), hangup) {
        (EXIT_CANCELLED, true) => EXIT_HANGUP,
        (code, _) => code,
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn summary(report: &Report) -> String {
    let u = &report.usage;
    let mut line = format!(
        "{} turns, {} scripts ({} failed), tokens: input {} cache read {} cache write {} output {}",
        report.turns, report.scripts, report.scripts_failed, u.input, u.cache_read, u.cache_write, u.output
    );
    if let Some(rate) = report.cache_hit_rate {
        line.push_str(&format!(", cache hit {:.0}%", rate * 100.0));
    }
    if let Some(cost) = report.cost_usd {
        line.push_str(&format!(", cost ${cost:.4}"));
    }
    if let Some(path) = &report.session_path {
        line.push_str(&format!(", session {}", path.display()));
    }
    line
}
