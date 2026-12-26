//! ader: minimal coding-agent harness with exactly one tool, `codemode`.

mod args;
mod events;
mod repl;
mod route;
mod rpc;
mod sanitize;
mod sink;

use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ader_config::Config;
use ader_core::{Event, ProjectContext, Report, Task};
use ader_hooks::{env_credentials, env_secrets, Redactor};
use ader_mcp::Servers;
use ader_tools::ToolHost;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;

use args::{Command, Mode, Options, USAGE};
use sanitize::{one_line, sanitize};

/// Exit code of a run that ended on a usage error or a project file that loosens the global one.
const USAGE_ERROR: u8 = 2;
/// Last stderr line of every run that ended before its task started (see `die`): no provider call was
/// made, so nothing was billed.
const NO_REQUEST_LINE: &str = "ader: the task did not start, so no request was sent";
/// Exit codes of a run stopped by a signal: 128 + SIGINT's number is kept for SIGTERM as well.
const EXIT_CANCELLED: i32 = 130;
const EXIT_HANGUP: i32 = 129;
/// Longest script error on a stderr line.
const MAX_ERROR_LINE_CHARS: usize = 300;

fn main() -> ExitCode {
    // First, before any argument is read: from here on the process cannot be read through /proc.
    make_non_dumpable();
    // The sandbox helper roles are this binary started again; they must not see the normal
    // argument parsing, config or signal handling (nor any credential: they start with an empty
    // environment, and the descriptor is not named in it).
    if let Some(code) = ader_sandbox::dispatch(std::env::args_os()) {
        return code;
    }
    if let Some(code) = ader_tools::code_parse_dispatch(std::env::args_os()) {
        return code;
    }
    // Nothing but argument parsing happens before this match, so `--version` and `--help`
    // never touch config, TLS, the script engine or the credential handover (they print ader's own
    // static text and would otherwise wait for the launcher to close its end of the pipe). The
    // startup rule for the handover covers every command that runs a task.
    let parsed = args::parse(std::env::args_os().skip(1), io::stdin().is_terminal());
    if matches!(parsed, Ok(Command::Version | Command::Help)) {
        sink::install(Redactor::with_credentials(env_secrets(), env_credentials()));
        sink::print_static(&match parsed {
            Ok(Command::Version) => format!("ader {}", env!("CARGO_PKG_VERSION")),
            _ => USAGE.to_owned(),
        });
        return ExitCode::SUCCESS;
    }
    let handover = take_credentials();
    sink::install(Redactor::with_credentials(env_secrets(), env_credentials()));
    let options = match parsed {
        Ok(Command::Run(options)) => options,
        // Answered above, before the handover.
        Ok(Command::Version | Command::Help) => return ExitCode::SUCCESS,
        Err(message) => {
            // A refused handover leaves the credentials it carried out of the redactor, and the message
            // quotes what was typed (a value, a flag): with a refused handover nothing typed is shown.
            return match handover.and_then(|()| ader_credentials::check_lengths(&ader_credentials::var)) {
                Ok(()) => usage_error(&message),
                Err(why) => usage_error(&format!(
                    "the command line is invalid (not shown: the credential handover is refused, {why})"
                )),
            };
        }
    };
    // A partial handover, or a key too short to be masked, ends the run before it starts.
    if let Err(message) = handover.and_then(|()| ader_credentials::check_lengths(&ader_credentials::var)) {
        return fail(options.mode, message);
    }
    run(options)
}

/// Takes the credentials a launcher handed over on the descriptor `ADER_CREDENTIALS_FD` names.
/// They are held in memory and never enter the environment of this process or of its children.
fn take_credentials() -> Result<(), String> {
    let Some(fd) = std::env::var_os(ader_credentials::FD_VAR) else { return Ok(()) };
    let name = ader_credentials::FD_VAR;
    let fd = fd.to_str().and_then(|v| v.parse::<i32>().ok()).filter(|fd| *fd > 2);
    let fd = fd.ok_or_else(|| format!("{name} must be the number of a descriptor above 2"))?;
    ader_credentials::install_from_fd(fd).map_err(|e| format!("{name}: {e}"))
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
    sink::say_usage(message, USAGE);
    ExitCode::from(USAGE_ERROR)
}

/// Ends the process before a task ran: the human line on stderr and, outside text mode, an
/// `error` event on stdout.
fn die(mode: Mode, code: u8, line: impl std::fmt::Display, message: impl std::fmt::Display) -> ExitCode {
    say(line);
    // The eval kit reads this line: a run without a session log is a known zero cost only if it can
    // show that no request was sent.
    say(NO_REQUEST_LINE);
    if matches!(mode, Mode::Json | Mode::Rpc) {
        events::write_line(&events::error(&sanitize(&message.to_string()), i32::from(code)));
    }
    ExitCode::from(code)
}

fn fail(mode: Mode, message: impl std::fmt::Display) -> ExitCode {
    die(mode, 1, format_args!("ader: {message}"), &message)
}

fn run(options: Options) -> ExitCode {
    let mode = options.mode;
    let prompt = match options.task {
        Some(task) => task,
        None if matches!(mode, Mode::Rpc | Mode::Repl) => String::new(),
        None => {
            let mut text = String::new();
            if let Err(e) = io::stdin().read_to_string(&mut text) {
                return fail(mode, format!("cannot read the task from stdin: {e}"));
            }
            text
        }
    };
    if prompt.trim().is_empty() && matches!(mode, Mode::Text | Mode::Json) {
        let message = "missing task: the task is empty";
        if mode == Mode::Json {
            events::write_line(&events::error(message, i32::from(USAGE_ERROR)));
        }
        return usage_error(message);
    }

    let root = options.root.unwrap_or_else(|| PathBuf::from("."));
    let root = std::path::absolute(&root).unwrap_or(root);
    let global = match ader_config::global_config_file(|name| std::env::var_os(name)) {
        Ok(global) => global,
        Err(e) => return die(mode, USAGE_ERROR, &e, &e),
    };
    let mut config = match Config::load_layered(global.as_deref(), &root) {
        Ok(config) => config,
        // A project file that loosens the global one, or a global file that cannot be looked up, is a
        // usage error; one that cannot be read or parsed keeps exit 1.
        Err(e) => return die(mode, if e.loosens || e.global_lookup { USAGE_ERROR } else { 1 }, &e, &e),
    };
    // The merge compared names; this compares the paths they resolve to (symlinks).
    if let Err(message) = ToolHost::check_floor(&root, &config) {
        return die(mode, USAGE_ERROR, format_args!("ader.toml: {message}"), &message);
    }
    if let Some(model) = options.model {
        config.model.use_ = model;
    }
    if options.effort.is_some() {
        config.model.effort = options.effort;
    }
    // Before anything runs or is sent: from here on the secrets of the MCP servers are masked too.
    let servers = match Servers::resolve(&config.mcp, &ader_credentials::var) {
        Ok(servers) => servers,
        Err(e) => return die(mode, 1, &e, &e),
    };
    sink::install(Redactor::with_credentials(env_secrets(), env_credentials()).plus(servers.secrets()));
    let agent = match route::agent(mode, &mut config, &root) {
        Ok(agent) => agent.with_mcp(servers),
        Err(code) => return code,
    };
    let agent = match agent.with_code_graph(&root, &config) {
        Ok(agent) => agent,
        Err(e) => return fail(mode, format!("cannot register the code graph: {e}")),
    };

    let (project, notices) = match ProjectContext::load(&root, &config) {
        Ok(loaded) => loaded,
        Err(message) => return fail(mode, message),
    };
    for notice in notices {
        say(format_args!("ader: {notice}"));
    }
    if mode == Mode::Repl {
        return repl::start(agent, &config, &root, options.session, project);
    }

    // The first signal asks the run to stop (children killed, temp files removed, summary
    // written); a second SIGINT or SIGTERM ends the process at once. A second SIGHUP does not: a
    // terminal that closes sends one through the shell and one more when the shell ends. Ctrl-C and
    // SIGTERM exit 130, a lost terminal (SIGHUP) 129.
    let cancel = Arc::new(AtomicBool::new(false));
    let hangup = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        let at_once = signal != SIGHUP;
        if (at_once && flag::register_conditional_shutdown(signal, EXIT_CANCELLED, cancel.clone()).is_err())
            || flag::register(signal, cancel.clone()).is_err()
        {
            return fail(mode, "cannot install the signal handler");
        }
    }
    if flag::register(SIGHUP, hangup.clone()).is_err() {
        return fail(mode, "cannot install the signal handler");
    }

    let agent = agent.with_project(project).with_own_sessions();
    if mode == Mode::Rpc {
        let settings = rpc::Settings {
            agent: &agent,
            config: &config,
            root: &root,
            session: options.session,
            signalled: &cancel,
            hangup: &hangup,
        };
        return rpc::serve(&settings);
    }
    let task = Task { prompt: &prompt, project_root: &root, config: &config, session: options.session };
    let report = if mode == Mode::Json {
        events::run(&agent, &task, &cancel, &mut |event| progress(event), &mut |record| {
            events::write_line(&record);
        })
    } else {
        agent.run(&task, &cancel, &mut |event| progress(&event))
    };
    finish(&report, hangup.load(Ordering::Relaxed), mode == Mode::Text)
}

/// One line on stderr, through the sink.
fn say(line: impl std::fmt::Display) {
    sink::say(line);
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
        Event::BudgetExceeded { rule: "budget.task_min", used, limit } => {
            say(format_args!("ader: time budget used up ({used} of {limit} min)"));
        }
        Event::BudgetExceeded { used, limit, .. } => {
            say(format_args!("ader: token budget exceeded ({used} of {limit} tokens)"));
        }
        Event::SessionError(message) => say(format_args!("ader: warning: {message}")),
        Event::ModelFallback(fallback) => say(route::fallback_line(fallback)),
        Event::TaskStarted { .. }
        | Event::TextDelta(_)
        | Event::ScriptStarted { .. }
        | Event::HostCall { .. }
        | Event::HostCallsDropped { .. }
        | Event::EventsTruncated { .. }
        | Event::Turn { .. } => {}
    }
}

/// `print_answer`: text mode prints the final answer; in json mode it is a `final_answer` event.
fn finish(report: &Report, hangup: bool, print_answer: bool) -> ExitCode {
    if print_answer && !report.final_text.is_empty() {
        sink::answer(report.final_text.trim_end());
    }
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
    let (u, k) = (&report.usage, &report.usage_known);
    // A count the provider did not report is shown as ?, not as 0.
    let n = |known: bool, v: u64| if known { v.to_string() } else { "?".to_owned() };
    let mut line = format!(
        "{} turns, {} scripts ({} failed), tokens: input {} cache read {} cache write {} output {}",
        report.turns,
        report.scripts,
        report.scripts_failed,
        n(k.input, u.input),
        n(k.cache_read, u.cache_read),
        n(k.cache_write, u.cache_write),
        n(k.output, u.output)
    );
    if let Some(rate) = report.cache_hit_rate {
        line.push_str(&format!(", cache hit {:.0}%", rate * 100.0));
    }
    if let Some(cost) = report.cost_usd {
        line.push_str(&format!(", cost ${cost:.4}"));
    }
    line.push_str(&route::summary(report));
    if let Some(path) = &report.session_path {
        line.push_str(&format!(", session {}", path.display()));
    }
    line
}
