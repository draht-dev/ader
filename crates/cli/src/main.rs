//! ader: minimal coding-agent harness with exactly one tool, `codemode`.

mod args;
mod cache;
mod events;
mod repl;
mod route;
mod rpc;
mod sanitize;
mod sink;
mod trust;

use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use ader_config::Config;
use ader_core::{Conversation, Event, ProjectContext, Report, Task};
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
    // All helper roles start with `__`. None takes credentials, even when invoked directly.
    let helper = std::env::args_os().nth(1).is_some_and(|arg| arg.as_encoded_bytes().starts_with(b"__"));
    let credential = credential_fd();
    let keep = match &credential {
        Ok(fd) if !helper => *fd,
        _ => None,
    };
    let closed = ader_sandbox::close_inherited(keep);
    if helper {
        if let Err(why) = &closed {
            sink::say(format_args!("{} {why}", ader_sandbox::SETUP_FAILED));
            return ExitCode::from(ader_sandbox::SETUP_EXIT);
        }
        // Helpers bypass normal argument parsing, config and signal handling.
        if let Some(code) = ader_sandbox::dispatch(std::env::args_os()) {
            return code;
        }
        if let Some(code) = ader_tools::code_parse_dispatch(std::env::args_os()) {
            return code;
        }
    }
    // Informational commands need no credential and do not wait for the launcher's pipe. The redactor does not know
    // what is in it, so they must not quote what was typed.
    let parsed = args::parse(std::env::args_os().skip(1), io::stdin().is_terminal());
    if matches!(parsed, Ok(Command::Version | Command::Help | Command::CacheReport { .. })) {
        sink::install(Redactor::with_credentials(env_secrets(), env_credentials()));
        sink::print_static(&match parsed {
            Ok(Command::CacheReport { root, json }) => return cache::report(root, json),
            Ok(Command::Version) => format!("ader {}", env!("CARGO_PKG_VERSION")),
            _ => USAGE.to_owned(),
        });
        return ExitCode::SUCCESS;
    }
    // The main process starts the bubblewrap probe directly. It too must fail closed.
    let handover = closed.and(credential).and_then(take_credentials);
    sink::install(Redactor::with_credentials(env_secrets(), env_credentials()));
    let options = match parsed {
        Ok(Command::Run(options)) => options,
        Ok(Command::Trust { root, yes }) => {
            return match handover {
                Ok(()) => trust::run(root, yes),
                Err(message) => fail(Mode::Text, message),
            }
        }
        // Answered above, before the handover.
        Ok(Command::Version | Command::Help | Command::CacheReport { .. }) => return ExitCode::SUCCESS,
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

fn credential_fd() -> Result<Option<i32>, String> {
    let name = ader_credentials::FD_VAR;
    let Some(fd) = std::env::var_os(name) else { return Ok(None) };
    let fd = fd.to_str().and_then(|v| v.parse::<i32>().ok()).filter(|fd| *fd > 2);
    fd.map(Some).ok_or_else(|| format!("{name} must be the number of a descriptor above 2"))
}

/// The credentials stay in memory and never enter the environment. Close the launcher's
/// descriptor even if the handover was refused.
fn take_credentials(fd: Option<i32>) -> Result<(), String> {
    let Some(fd) = fd else { return Ok(()) };
    let result = ader_credentials::install_from_fd(fd);
    ader_sandbox::close_inherited_fd(fd)?;
    result.map_err(|e| format!("{}: {e}", ader_credentials::FD_VAR))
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
    say(format_args!("ader: {message}; see `ader --help`"));
    ExitCode::from(USAGE_ERROR)
}

/// Why `root` cannot be the project folder, if it cannot.
fn root_problem(root: &Path) -> Option<String> {
    root_fault(root).map(|why| format!("the project folder `{}` {why}", root.display()))
}

/// The same without the path.
fn root_fault(root: &Path) -> Option<String> {
    Some(match std::fs::metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "does not exist".to_owned(),
        Err(e) => format!("cannot be opened: {e}"),
        Ok(meta) if !meta.is_dir() => "is not a directory".to_owned(),
        // Looks something up in it. ader needs no more: a folder may be one that cannot be listed.
        Ok(_) => format!("cannot be opened: {}", std::fs::metadata(root.join(".")).err()?),
    })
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

/// A project file that loosens the global one, or a global file that cannot be looked up, is a usage error; one that
/// cannot be read or parsed is not.
fn config_fault(e: &ader_config::ConfigError) -> u8 {
    if e.loosens || e.global_lookup {
        USAGE_ERROR
    } else {
        1
    }
}

fn run(options: Options) -> ExitCode {
    let mode = options.mode;
    let given = options.root.clone();
    let root = options.root.unwrap_or_else(|| PathBuf::from("."));
    if let Some(message) = root_problem(&root) {
        return die(mode, USAGE_ERROR, format_args!("ader: {message}"), &message);
    }
    let root = std::path::absolute(&root).unwrap_or(root);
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

    let global = match ader_config::global_config_file(|name| std::env::var_os(name)) {
        Ok(global) => global,
        Err(e) => return die(mode, USAGE_ERROR, &e, &e),
    };
    let mut config = match Config::load_layered(global.as_deref(), &root) {
        Ok(config) => config,
        Err(e) => {
            let message = trust::named(e.to_string(), given.as_deref());
            return die(mode, config_fault(&e), &message, &message);
        }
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
    if let Some(ttl) = options.cache_ttl {
        config.model.cache_ttl = ttl;
    }
    // Before anything runs or is sent: from here on the secrets of the MCP servers are masked too.
    let servers = match Servers::resolve(&config.mcp, &ader_credentials::var) {
        Ok(servers) => servers,
        Err(e) => return die(mode, 1, &e, &e),
    };
    sink::install(Redactor::with_credentials(env_secrets(), env_credentials()).plus(servers.secrets()));
    let make_agent = |config: &mut Config| {
        route::agent(config, &root)?
            .with_mcp(servers.clone())
            .with_code_graph(&root, config)
            .map_err(|e| format!("cannot register the code graph: {e}"))
    };
    if mode == Mode::Repl {
        return repl::start(config, &root, options.session, options.pick_model, make_agent);
    }
    let agent = match make_agent(&mut config) {
        Ok(agent) => agent,
        Err(error) => return fail(mode, error),
    };
    let project = match load_project(mode, &root, &config) {
        Ok(project) => project,
        Err(code) => return code,
    };

    // The first signal asks the run to stop (children killed, temp files removed, summary
    // written); a second SIGINT or SIGTERM ends the process at once. A second SIGHUP does not: a
    // terminal that closes sends one through the shell and one more when the shell ends. Ctrl-C and
    // SIGTERM exit 130, a lost terminal (SIGHUP) 129.
    let cancel = Arc::new(AtomicBool::new(false));
    let hangup = Arc::new(AtomicBool::new(false));
    // Before `cancel`: a task that sees that it is over has to know why.
    if flag::register(SIGHUP, hangup.clone()).is_err() {
        return fail(mode, "cannot install the signal handler");
    }
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        let at_once = signal != SIGHUP;
        if (at_once && flag::register_conditional_shutdown(signal, EXIT_CANCELLED, cancel.clone()).is_err())
            || flag::register(signal, cancel.clone()).is_err()
        {
            return fail(mode, "cannot install the signal handler");
        }
    }

    let agent = agent.with_project(project).with_own_sessions().with_hangup(hangup.clone());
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
        events::run(
            &agent,
            &mut Conversation::new(),
            &task,
            &cancel,
            &mut |event| progress(event),
            &mut |record| {
                events::write_line(&record);
            },
        )
    } else {
        agent.run(&task, &cancel, &mut |event| progress(&event))
    };
    finish(&report, mode == Mode::Text)
}

fn load_project(mode: Mode, root: &Path, config: &Config) -> Result<ProjectContext, ExitCode> {
    let (project, notices) = ProjectContext::load(root, config).map_err(|message| fail(mode, message))?;
    for notice in notices {
        say(format_args!("ader: {notice}"));
    }
    Ok(project)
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
            say(format_args!("ader: token budget used up ({used} of {limit} tokens)"));
        }
        Event::SessionError(message) => say(format_args!("ader: warning: {message}")),
        Event::ModelFallback(fallback) => say(route::fallback_line(fallback)),
        Event::Retry { model, reason, wait, attempt, attempts, .. } => say(format_args!(
            "ader: {model}: {}; waiting {:.0} s for attempt {attempt} of {attempts}",
            reason.replace('_', " "),
            wait.as_secs_f64()
        )),
        Event::Turn { turn, cache_miss: Some(miss), .. } if miss.is_regression() => say(format_args!(
            "ader: warning: turn {turn} sent {} tokens again that were in the prompt cache, because {} changed \
             (docs/cache.md)",
            miss.expected - miss.read,
            cache::what_changed(miss.reason)
        )),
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
fn finish(report: &Report, print_answer: bool) -> ExitCode {
    if print_answer && !report.final_text.is_empty() {
        sink::answer(report.final_text.trim_end());
    }
    if let Some(error) = &report.error {
        say(format_args!("ader: {error}"));
    }
    say(summary(report));
    ExitCode::from(u8::try_from(report.exit.code()).unwrap_or(1))
}

fn summary(report: &Report) -> String {
    let (u, k) = (&report.usage, &report.usage_known);
    // A count the provider did not report is shown as ?, not as 0.
    let n = |known: bool, v: u64| if known { v.to_string() } else { "?".to_owned() };
    let count = |n: u32, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let mut line = format!(
        "{}, {} ({} failed), tokens: input {} cache read {} cache write {} output {}",
        count(report.turns, "turn"),
        count(report.scripts, "script"),
        report.scripts_failed,
        n(k.input, u.input),
        n(k.cache_read, u.cache_read),
        n(k.cache_write, u.cache_write),
        n(k.output, u.output)
    );
    if let Some(rate) = report.cache_hit_rate {
        line.push_str(&format!(", cache hit {:.0}%", rate * 100.0));
    }
    line.push_str(&match report.cost_usd.map(|cost| (cost, format!("{cost:.4}"))) {
        Some((cost, shown)) if cost > 0.0 && shown == "0.0000" => ", cost <$0.0001".to_owned(),
        Some((_, shown)) => format!(", cost ${shown}"),
        None => ", cost unknown".to_owned(),
    });
    line.push_str(&route::summary(report));
    if let Some(path) = &report.session_path {
        line.push_str(&format!(", session {}", path.display()));
    }
    line
}
