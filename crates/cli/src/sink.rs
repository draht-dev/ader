//! Everything ader writes to stdout and stderr goes through this module, and every line passes the
//! masking here: the credentials are replaced once, at the place where text leaves the process,
//! not at each place that produces text (those are many, and one of them is always forgotten: a
//! tool-call id, a directory name, a request id, an error that quotes the model string).
//! A test reads the sources and fails for a write that bypasses it.

use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use ader_hooks::{Redactor, StreamMasker};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::{write, Errno};
use rustix::pipe::PIPE_BUF;
use rustix::stdio;
use serde_json::Value;

use crate::sanitize::{self, sanitize};

static REDACTOR: OnceLock<Redactor> = OnceLock::new();

/// Sets what is masked from now on. Before this, nothing is known to mask: only text that holds
/// no credential (usage text, the refusal of a short key) may be written.
pub fn install(redactor: Redactor) {
    let _ = REDACTOR.set(redactor);
}

/// `text` with every credential replaced.
pub fn mask(text: &str) -> Cow<'_, str> {
    REDACTOR.get().map_or(Cow::Borrowed(text), |r| r.redact_str(text))
}

/// Terminal output without control sequences, masked. The filter can join the two halves of a
/// credential that a control character separated, so the text is masked again after it.
fn clean(text: &str) -> String {
    mask(&sanitize(&mask(text))).into_owned()
}

/// One line on stderr. Whatever it quotes (script errors, provider messages, paths) may carry
/// terminal control sequences, so every line passes the filter, terminal or not.
/// A failed write is ignored: `eprintln!` panics when the terminal was closed, and ader still has
/// programs to end.
pub fn say(line: impl std::fmt::Display) {
    let _ = writeln!(io::stderr().lock(), "{}", clean(&line.to_string()));
}

/// Fixed text of ader itself (version, usage), written as it is.
pub fn print_static(text: &str) {
    let _ = writeln!(io::stdout().lock(), "{text}");
}

/// The usage error: the message quotes what was typed.
pub fn say_usage(message: &str, usage: &str) {
    let _ = writeln!(io::stderr().lock(), "{}\n{usage}", clean(&format!("ader: {message}")));
}

/// The final answer on stdout. A terminal gets text without control sequences; a pipe consumer
/// gets the exact bytes. A closed stdout (broken pipe) must not turn into a panic.
pub fn answer(text: &str) {
    let mut stdout = io::stdout().lock();
    let text = mask(text);
    let _ =
        if stdout.is_terminal() { writeln!(stdout, "{}", clean(&text)) } else { writeln!(stdout, "{text}") };
    let _ = stdout.flush();
}

/// The answer on stdout while it streams in, by the rules of [`answer`]. The filter for a terminal
/// can join the two halves of a credential that a control character separated, also over two
/// pieces, so the masking comes after it and holds the end of the text back while it could be one.
///
/// A write that blocks, because nobody reads the pipe, cannot be cancelled. So it writes only what
/// stdout takes at once, and drops the rest of the answer when `cancel` is set.
pub struct AnswerStream<'a> {
    /// `None` when stdout is no terminal: it gets the bytes as they are.
    filter: Option<sanitize::Stream>,
    masker: StreamMasker,
    /// Text was written since the last line end.
    open_line: bool,
    cancel: &'a AtomicBool,
    cut: bool,
}

impl<'a> AnswerStream<'a> {
    pub fn new(cancel: &'a AtomicBool) -> Self {
        Self {
            filter: io::stdout().is_terminal().then(sanitize::Stream::default),
            masker: Self::masker(),
            open_line: false,
            cancel,
            cut: false,
        }
    }

    /// Whether a cancel dropped a part of the answer.
    pub fn is_cut(&self) -> bool {
        self.cut
    }

    fn masker() -> StreamMasker {
        REDACTOR.get().map_or_else(|| StreamMasker::new(&Redactor::default()), StreamMasker::new)
    }

    pub fn push(&mut self, text: &str) {
        let text = match &mut self.filter {
            Some(filter) => filter.push(text),
            None => text.to_owned(),
        };
        let text = self.masker.push(&text);
        self.write(&text);
    }

    /// Writes what is held back and ends the line. The next [`AnswerStream::push`] starts a new text.
    pub fn end(&mut self) {
        let rest = self.filter.as_mut().map(sanitize::Stream::finish).unwrap_or_default();
        let mut text = self.masker.push(&rest);
        text.push_str(&self.masker.finish());
        self.masker = Self::masker();
        self.write(&text);
        // What is out already gets its line end after a cancel too, if there is room for it.
        if std::mem::take(&mut self.open_line) && self.wait() {
            let _ = write(stdio::stdout(), b"\n");
        }
    }

    fn write(&mut self, text: &str) {
        let mut rest = text.as_bytes();
        while !rest.is_empty() {
            if self.cancel.load(Ordering::SeqCst) || !self.wait() {
                self.cut = true;
                return;
            }
            // A pipe that is ready takes this much without blocking.
            match write(stdio::stdout(), &rest[..rest.len().min(PIPE_BUF)]) {
                Ok(n @ 1..) => {
                    self.open_line = rest[n - 1] != b'\n';
                    rest = &rest[n..];
                }
                Err(Errno::INTR | Errno::AGAIN) => {}
                // A closed stdout is ignored, as in `answer`.
                _ => return,
            }
        }
    }

    /// Waits until stdout takes more, or for the cancel: then `false`, unless there is room right now.
    fn wait(&self) -> bool {
        loop {
            let cancelled = self.cancel.load(Ordering::SeqCst);
            let step = Timespec { tv_sec: 0, tv_nsec: if cancelled { 0 } else { 100_000_000 } };
            match poll(&mut [PollFd::new(&stdio::stdout(), PollFlags::OUT)], Some(&step)) {
                Ok(0) | Err(Errno::INTR) if cancelled => return false,
                Ok(0) | Err(Errno::INTR) => {}
                // There is room, or `poll` cannot tell for this kind of file: the write will.
                Ok(_) | Err(_) => return true,
            }
        }
    }
}

/// The REPL's prompt on stderr: ader's own fixed text, without a line end.
pub fn prompt(text: &str) {
    let mut stderr = io::stderr().lock();
    let _ = write!(stderr, "{text}").and_then(|()| stderr.flush());
}

/// One JSON record on stdout, whole: a line is never interleaved with another. Every string, key
/// and number is masked by the one rule (ader's own words, the event `type`s included, are shorter
/// than a credential or listed as protocol words, so they stay). A closed stdout is ignored.
pub fn json_line(record: &Value) {
    let mut record = record.clone();
    if let Some(redactor) = REDACTOR.get() {
        redactor.redact_value(&mut record);
    }
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{record}").and_then(|()| stdout.flush());
}
