//! The line mode: prompts typed on a terminal, one after the other, in one conversation.
//! Documented in docs/repl.md.
//!
//! The terminal stays in its own line mode, which does the editing and turns Ctrl+C into a
//! SIGINT. SIGINT only ever ends the running task (or discards the typed line), however often
//! it comes: a second one must not end ader while it is still killing the task's programs.

mod picker;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ader_config::{Config, McpServer, McpTransport, SandboxBackend};
use ader_core::{Agent, Conversation, Event, Exit, Task};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::{read, Errno};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;

use crate::sink::{self, AnswerStream};
use crate::{fail, progress, say, summary, Mode, EXIT_CANCELLED, EXIT_HANGUP};

const PROMPT: &str = "> ";
const BLOCK_PROMPT: &str = ". ";
/// What a terminal in line mode passes on of one line. It drops the rest without a word, so a line
/// that is this long may have lost its end.
const MAX_LINE_BYTES: usize = if cfg!(target_os = "linux") { 4095 } else { 1023 };
/// Longest prompt written as a block.
const MAX_PROMPT_BYTES: usize = 1 << 20;
/// How long a wait for input goes without a look at the signals. They also interrupt it; this
/// covers one that comes just before the wait begins.
const POLL: Timespec = Timespec { tv_sec: 0, tv_nsec: 100_000_000 };

const HELP: &str = "\
Type a prompt and press Enter. All prompts to a model share one conversation; budgets count per prompt.
  /model      choose a model, or use /model provider/id or /model role
  /new        start a fresh conversation with the current model
  /help       show this help
  /exit       end ader (or /quit, or Ctrl+D)
  <<END       start a prompt of several lines; a line with only END sends it (any word will do)
Ctrl+C stops the running task, or discards what you typed. Details: docs/repl.md";

struct Signals {
    /// Set by every signal: stop the running task.
    cancel: Arc<AtomicBool>,
    /// Set by SIGTERM and SIGHUP: end ader.
    leave: Arc<AtomicBool>,
    hangup: Arc<AtomicBool>,
}

impl Signals {
    fn install() -> std::io::Result<Self> {
        let new = || Arc::new(AtomicBool::new(false));
        let signals = Self { cancel: new(), leave: new(), hangup: new() };
        flag::register(SIGHUP, signals.hangup.clone())?;
        // As in the other modes, a second SIGTERM ends the process at once, a second SIGHUP does not.
        flag::register_conditional_shutdown(SIGTERM, EXIT_CANCELLED, signals.leave.clone())?;
        for signal in [SIGTERM, SIGHUP] {
            // Before `cancel`: see `take_interrupt`.
            flag::register(signal, signals.leave.clone())?;
            flag::register(signal, signals.cancel.clone())?;
        }
        flag::register(SIGINT, signals.cancel.clone())?;
        Ok(signals)
    }

    /// Whether a signal came since the last call. A SIGTERM or SIGHUP is not lost with it: its `leave`
    /// is set before its `cancel`, so whoever looks at `leaving` next sees it.
    fn take_interrupt(&self) -> bool {
        self.cancel.swap(false, Ordering::SeqCst)
    }

    /// The terminal is gone, as if its SIGHUP had come already.
    fn hang_up(&self) {
        self.hangup.store(true, Ordering::SeqCst);
        self.leave.store(true, Ordering::SeqCst);
    }

    /// The exit code, once a signal asked ader to end.
    fn leaving(&self) -> Option<ExitCode> {
        let code = if self.hangup.load(Ordering::SeqCst) { EXIT_HANGUP } else { EXIT_CANCELLED };
        self.leave.load(Ordering::SeqCst).then(|| ExitCode::from(u8::try_from(code).unwrap_or(1)))
    }
}

/// Runs the session to its end. The exit code is 0 however the last task ended, unless a signal
/// ended ader.
pub fn start(
    mut config: Config,
    root: &Path,
    session: bool,
    pick: bool,
    make_agent: impl Fn(&mut Config) -> Result<Agent, String>,
) -> ExitCode {
    let Ok(signals) = Signals::install() else {
        return fail(Mode::Repl, "cannot install the signal handler");
    };
    let mut input = Input { signals: &signals, pending: Vec::new() };
    let (agent, mut active) = loop {
        let mut next = config.clone();
        if pick {
            match input.pick(root, &config.model.use_, &[], true) {
                Entered::Model(choice) => next.model.use_ = choice,
                Entered::Refused(why) => {
                    say(format_args!("ader: {why}"));
                    continue;
                }
                _ => return signals.leaving().unwrap_or(ExitCode::SUCCESS),
            }
        }
        let choice = next.model.use_.clone();
        match make_agent(&mut next) {
            Ok(agent) => {
                config = next;
                break (agent, choice);
            }
            Err(error) if pick => say(format_args!("ader: {error}")),
            Err(error) => return fail(Mode::Repl, error),
        }
    };
    let project = match crate::load_project(Mode::Repl, root, &config) {
        Ok(project) => project,
        Err(code) => return code,
    };
    let role = agent.role().map(|role| format!(" (role {role})")).unwrap_or_default();
    let model = &config.model.use_;
    say(format_args!("ader {}, {model}{role}, {}", env!("CARGO_PKG_VERSION"), root.display()));
    if let Some(bytes) = project.instructions_bytes() {
        say(format_args!("AGENTS.md is part of the prompt ({bytes} bytes)"));
    }
    if !project.skills().is_empty() {
        let names: Vec<&str> = project.skills().iter().map(|s| s.name.as_str()).collect();
        say(format_args!("skills: {}", names.join(", ")));
    }
    let servers: Vec<String> = config.mcp.enabled().map(|server| shown(server, &config)).collect();
    if !servers.is_empty() {
        say(format_args!("MCP servers: {}", servers.join(", ")));
    }
    say("/help lists the commands, /model chooses a model, Ctrl+D ends ader");

    let attach = |agent: Agent| {
        agent.with_project(project.clone()).with_own_sessions().with_hangup(signals.hangup.clone())
    };
    let mut agent = attach(agent);
    let mut conversation = Conversation::new();
    // The conversations of the models that were switched away from. A provider's cache belongs to one model and
    // to an unchanged history, so going on with the old one is what lets it be read again.
    let mut kept: BTreeMap<String, Kept> = BTreeMap::new();
    let mut prompts = 0u64;
    let mut answer = AnswerStream::new(&signals.cancel);
    let mut log_named = false;
    loop {
        let entered = match input.next() {
            Entered::Model(choice) if choice.is_empty() => {
                let names: Vec<&str> = kept.keys().map(String::as_str).collect();
                input.pick(root, &active, &names, false)
            }
            other => other,
        };
        let prompt = match entered {
            Entered::Model(choice) => {
                if choice == active {
                    say(format_args!("Already using {active}"));
                    continue;
                }
                let mut next = config.clone();
                next.model.use_ = choice.clone();
                match make_agent(&mut next) {
                    Ok(replacement) => {
                        agent = attach(replacement);
                        config = next;
                        let left = std::mem::take(&mut conversation);
                        if left.messages() > 0 {
                            kept.insert(active, Kept { conversation: left, prompts });
                        }
                        active = choice;
                        match kept.remove(&active) {
                            Some(mut back) => {
                                if back.prompts < prompts {
                                    back.conversation.was_away();
                                }
                                conversation = back.conversation;
                                say(format_args!(
                                    "Using {active} · back in its conversation ({} messages)",
                                    conversation.messages()
                                ));
                            }
                            None => say(format_args!("Using {active} · started a fresh conversation")),
                        }
                    }
                    Err(error) => {
                        say(format_args!("ader: {error}"));
                        say(format_args!("Still using {active}"));
                    }
                }
                continue;
            }
            Entered::Prompt(text) => text,
            Entered::New => {
                conversation = Conversation::new();
                say("started a fresh conversation");
                continue;
            }
            Entered::Refused(why) => {
                say(format_args!("ader: {why}"));
                continue;
            }
            Entered::Nothing => continue,
            Entered::End => return signals.leaving().unwrap_or(ExitCode::SUCCESS),
        };
        let task = Task { prompt: &prompt, project_root: root, config: &config, session };
        prompts += 1;
        run(&agent, &mut conversation, &mut answer, &task, &signals, &mut log_named);
        // A Ctrl+C that ended the task, or came just after it, is not meant for the next line.
        signals.take_interrupt();
        if let Some(code) = signals.leaving() {
            return code;
        }
    }
}

/// The conversation of a model that is not in use.
struct Kept {
    conversation: Conversation,
    /// How many prompts the session had when it was left.
    prompts: u64,
}

/// The name of a server, with a mark if it is a program that no sandbox holds.
fn shown((name, server, transport): (&str, &McpServer, &McpTransport), config: &Config) -> String {
    let confined = server.sandbox && config.sandbox.backend != SandboxBackend::Off;
    match transport {
        McpTransport::Stdio { .. } if !confined => format!("{name} (no sandbox)"),
        _ => name.to_owned(),
    }
}

/// Runs one prompt: its text streams to stdout, everything else goes to stderr.
fn run(
    agent: &Agent,
    conversation: &mut Conversation,
    answer: &mut AnswerStream,
    task: &Task,
    signals: &Signals,
    log_named: &mut bool,
) {
    let before = conversation.messages();
    let mut report = agent.run_in(conversation, task, &signals.cancel, &mut |event| match event {
        Event::TextDelta(text) => answer.push(&text),
        other => {
            answer.end();
            progress(&other);
        }
    });
    answer.end();
    let cut = answer.take_cut();
    if matches!(report.exit, Exit::Cancelled | Exit::HungUp) {
        // The terminal left the cursor behind its `^C`.
        say("");
    } else if cut {
        say(
            "ader: the answer was complete, but its output was interrupted before stdout had taken all of it",
        );
    }
    if let Some(error) = &report.error {
        say(format_args!("ader: {error}"));
    }
    if matches!(report.exit, Exit::Error | Exit::BudgetExceeded) {
        let after = conversation.messages();
        if after == before {
            say("ader: the prompt got no answer and is not part of the conversation; send it again to retry");
        }
        if after > 0 {
            say("ader: every request repeats the whole conversation; /new starts a fresh one");
        }
    }
    // Every prompt has a log of its own. The path of the first is enough: the others are next to it.
    if *log_named {
        report.session_path = None;
    }
    *log_named |= report.session_path.is_some();
    say(summary(&report));
}

enum Entered {
    Prompt(String),
    Model(String),
    New,
    /// Not sent, for this reason.
    Refused(String),
    /// A blank or discarded line, or a command that is done.
    Nothing,
    End,
}

enum Line {
    Text(Vec<u8>),
    /// Ctrl+C: what was typed is gone.
    Discarded,
    /// Ctrl+D, a closed terminal, or a signal that ends ader.
    End,
}

struct Input<'a> {
    signals: &'a Signals,
    /// The beginning of a line that has not ended yet.
    pending: Vec<u8>,
}

impl Input<'_> {
    /// Reads one prompt or command.
    fn next(&mut self) -> Entered {
        let first = match self.line(PROMPT) {
            Line::Text(line) => line,
            Line::Discarded => return Entered::Nothing,
            Line::End => return Entered::End,
        };
        let first = match text(first) {
            Ok(line) => line,
            Err(why) => return Entered::Refused(why),
        };
        let line = first.trim();
        if let Some(end) = block_end(line) {
            return self.block(end);
        }
        if line.is_empty() {
            return Entered::Nothing;
        }
        if !is_command(line) {
            return Entered::Prompt(first);
        }
        match line {
            "/help" => {
                say(HELP);
                Entered::Nothing
            }
            "/model" => Entered::Model(String::new()),
            _ if line.split_whitespace().next() == Some("/model") => picker::choice(line[6..].trim()),
            "/new" => Entered::New,
            "/exit" | "/quit" => Entered::End,
            _ => Entered::Refused(format!(
                "unknown command `{line}`; /help lists them. A prompt that starts with `/` can be sent as a \
                 block (<<END)"
            )),
        }
    }

    /// Reads the lines up to one that is `end`. A line that cannot be taken refuses the whole block, but
    /// only at its end: what follows it must not be taken for prompts of their own.
    fn block(&mut self, end: &str) -> Entered {
        let mut prompt = String::new();
        let mut refused = None;
        loop {
            let line = match self.line(BLOCK_PROMPT) {
                Line::Text(line) => line,
                Line::Discarded => return Entered::Nothing,
                Line::End => return Entered::End,
            };
            // A line that may have lost its end is not the end word, even if the rest looks like it.
            if line.len() < MAX_LINE_BYTES && line.trim_ascii_end() == end.as_bytes() {
                break;
            }
            match text(line) {
                Ok(line) if prompt.len() + line.len() < MAX_PROMPT_BYTES => {
                    prompt.push_str(&line);
                    prompt.push('\n');
                }
                Ok(_) => {
                    refused.get_or_insert(format!(
                        "a prompt may have at most {MAX_PROMPT_BYTES} bytes; it was not sent"
                    ));
                }
                Err(why) => {
                    refused.get_or_insert(why);
                }
            }
        }
        match refused {
            Some(why) => Entered::Refused(why),
            None if prompt.trim().is_empty() => Entered::Nothing,
            None => Entered::Prompt(prompt.trim_end_matches('\n').to_owned()),
        }
    }

    /// Shows `prompt` and waits for a line. It is read through the descriptor, without a buffer of its
    /// own, so nothing typed ahead is taken from the terminal before it is needed: Ctrl+C discards it there.
    fn line(&mut self, prompt: &str) -> Line {
        sink::prompt(prompt);
        let stdin = rustix::stdio::stdin();
        let mut buf = [0u8; 8192];
        loop {
            if self.signals.take_interrupt() {
                self.pending.clear();
                say("");
                return if self.signals.leaving().is_some() { Line::End } else { Line::Discarded };
            }
            if let Some(at) = self.pending.iter().position(|b| *b == b'\n') {
                let rest = self.pending.split_off(at + 1);
                let mut line = std::mem::replace(&mut self.pending, rest);
                line.pop();
                return Line::Text(line);
            }
            let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
            match poll(&mut fds, Some(&POLL)) {
                Ok(0) | Err(Errno::INTR) => continue,
                // A read tells what is wrong, if anything is.
                Ok(_) | Err(_) => {}
            }
            let closed = fds[0].revents().contains(PollFlags::HUP);
            match read(stdin, &mut buf) {
                Ok(n) if n > 0 => self.pending.extend_from_slice(&buf[..n]),
                Err(Errno::INTR | Errno::AGAIN) => {}
                // Ctrl+D, or the terminal is gone.
                _ => {
                    if closed {
                        self.signals.hang_up();
                    }
                    say("");
                    return Line::End;
                }
            }
        }
    }
}

/// The text of a typed line, or why it cannot be sent as it is.
fn text(line: Vec<u8>) -> Result<String, String> {
    if line.len() >= MAX_LINE_BYTES {
        return Err(format!(
            "the line was not sent: a terminal passes on only {MAX_LINE_BYTES} bytes of a line, so its end \
             may be missing. Break it into shorter lines in a block (<<END), or put the text in a file and \
             name the file"
        ));
    }
    let text = String::from_utf8(line).map_err(|_| "the line was not sent: it is not valid UTF-8")?;
    if text.chars().any(|c| c.is_control() && c != '\t') {
        let why = "the line was not sent: it has control characters (arrow keys do not work here; \
                   Backspace, Ctrl+W and Ctrl+U do)";
        return Err(why.into());
    }
    Ok(text)
}

/// The end word of a line that starts a block: `<<` and a word, nothing else.
fn block_end(line: &str) -> Option<&str> {
    let word = line.strip_prefix("<<")?;
    (!word.is_empty() && word.chars().all(|c| c.is_alphanumeric() || c == '_')).then_some(word)
}

/// Whether the line starts with `/word`. A path (`/etc/hosts is wrong`) does not.
fn is_command(line: &str) -> bool {
    let word = line.split_whitespace().next().unwrap_or_default();
    word.strip_prefix('/').is_some_and(|w| w.chars().all(|c| c.is_ascii_alphabetic()))
}
