//! ader: minimal coding-agent harness with exactly one tool, `codemode`.

mod args;

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use ader_config::Config;
use ader_core::{Agent, Event, Report, Task};
use ader_engine::QuickJs;
use ader_llm::Anthropic;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::flag;

use args::{Command, Options, USAGE};

/// Exit code of a run that ended on a usage error.
const USAGE_ERROR: u8 = 2;

fn main() -> ExitCode {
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
    eprintln!("ader: {message}");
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
            eprintln!("{e}");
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

    // The first Ctrl-C asks the run to stop; a second one ends the process at once.
    let cancel = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        if flag::register_conditional_shutdown(signal, 130, cancel.clone()).is_err()
            || flag::register(signal, cancel.clone()).is_err()
        {
            return fail("cannot install the signal handler");
        }
    }

    let agent = Agent::new(Box::new(client), Box::new(QuickJs));
    let task = Task { prompt: &prompt, project_root: &root, config: &config, session: options.session };
    let report = agent.run(&task, &cancel, &mut |event| progress(&event));
    finish(&report)
}

fn progress(event: &Event) {
    match event {
        Event::ScriptFinished { index, ok: true, duration, .. } => {
            eprintln!("script {index} ok {:.1}s", duration.as_secs_f64());
        }
        Event::ScriptFinished { index, duration, error, .. } => {
            eprintln!(
                "script {index} failed {:.1}s: {}",
                duration.as_secs_f64(),
                error.as_deref().unwrap_or("unknown error")
            );
        }
        Event::BudgetExceeded { used, limit } => {
            eprintln!("ader: token budget exceeded ({used} of {limit} tokens)");
        }
        Event::SessionError(message) => eprintln!("ader: warning: {message}"),
        Event::TextDelta(_) | Event::ScriptStarted { .. } | Event::Turn { .. } => {}
    }
}

fn finish(report: &Report) -> ExitCode {
    // A closed stdout (broken pipe) must not turn into a panic or change the exit code.
    let mut stdout = io::stdout().lock();
    if !report.final_text.is_empty() {
        let _ = writeln!(stdout, "{}", report.final_text.trim_end());
    }
    let _ = stdout.flush();
    if let Some(error) = &report.error {
        eprintln!("ader: {error}");
    }
    eprintln!("{}", summary(report));
    ExitCode::from(u8::try_from(report.exit.code()).unwrap_or(1))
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
