//! Everything ader writes to stdout and stderr goes through this module, and every line passes the
//! masking here: the credentials are replaced once, at the place where text leaves the process,
//! not at each place that produces text (those are many, and one of them is always forgotten: a
//! tool-call id, a directory name, a request id, an error that quotes the model string).
//! A test reads the sources and fails for a write that bypasses it.

use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, RwLock};

use ader_hooks::{Redactor, StreamMasker};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::{write, Errno};
use rustix::pipe::PIPE_BUF;
use rustix::stdio;
use serde_json::Value;

use crate::sanitize::{self, sanitize};

static REDACTOR: RwLock<Option<Redactor>> = RwLock::new(None);

/// Sets what is masked from now on. Before this, nothing is known to mask: only text that holds
/// no credential (usage text, the refusal of a short key) may be written. Called again once the
/// configuration has named more secrets.
pub fn install(redactor: Redactor) {
    *REDACTOR.write().unwrap_or_else(PoisonError::into_inner) = Some(redactor);
}

/// `text` with every credential replaced.
pub fn mask(text: &str) -> Cow<'_, str> {
    let redactor = REDACTOR.read().unwrap_or_else(PoisonError::into_inner);
    redactor.as_ref().map_or(Cow::Borrowed(text), |r| r.redact_str(text))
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

/// The answers of a session on stdout while they stream in, by the rules of [`answer`]. The filter
/// for a terminal can join the two halves of a credential that a control character separated, also over
/// two pieces, so the masking comes after it and holds the end of the text back while it could be one.
///
/// A write that blocks, because nobody reads the pipe, cannot be cancelled. So it writes only what
/// stdout takes at once, and drops the rest of the answer when `cancel` is set. What completes the part
/// that is out (the end of a character, a line break) then comes before the next answer.
pub struct AnswerStream<'a> {
    /// `None` when stdout is no terminal: it gets the bytes as they are.
    filter: Option<sanitize::Stream>,
    masker: StreamMasker,
    /// Text was written since the last line end.
    open_line: bool,
    /// To be written before anything else: the rest of a character that is partly out, and a line break.
    owed: Vec<u8>,
    cancel: &'a AtomicBool,
    cut: bool,
}

impl<'a> AnswerStream<'a> {
    pub fn new(cancel: &'a AtomicBool) -> Self {
        Self {
            filter: io::stdout().is_terminal().then(sanitize::Stream::default),
            masker: Self::masker(),
            open_line: false,
            owed: Vec::new(),
            cancel,
            cut: false,
        }
    }

    /// Whether a cancel dropped a part of the answer since the last call.
    pub fn take_cut(&mut self) -> bool {
        std::mem::take(&mut self.cut)
    }

    fn masker() -> StreamMasker {
        let redactor = REDACTOR.read().unwrap_or_else(PoisonError::into_inner);
        redactor.as_ref().map_or_else(|| StreamMasker::new(&Redactor::default()), StreamMasker::new)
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
        // Only then: a task that has written nothing must not wait for what an earlier one owes.
        if std::mem::take(&mut self.open_line) {
            self.owed.push(b'\n');
            self.pay(true);
        }
    }

    fn write(&mut self, text: &str) {
        let (bytes, mut at) = (text.as_bytes(), 0);
        while at < bytes.len() {
            // After a cancel nothing new begins, even if there is room.
            let go_on = !self.cancel.load(Ordering::SeqCst) && self.pay(true);
            let Some(n) = go_on.then(|| self.put(&bytes[at..], true)).flatten() else {
                self.cut |= self.cancel.load(Ordering::SeqCst);
                break;
            };
            at += n;
            self.open_line = bytes[at - 1] != b'\n';
        }
        self.owed.extend_from_slice(&bytes[at..text.ceil_char_boundary(at)]);
    }

    /// Writes what is owed, as [`AnswerStream::put`] does. `false` if some of it is left.
    fn pay(&mut self, wait: bool) -> bool {
        while !self.owed.is_empty() {
            let Some(n) = self.put(&self.owed, wait) else { return false };
            self.owed.drain(..n);
        }
        true
    }

    /// Writes the first of these bytes once stdout has room, and says how many. `None` if it has none
    /// right now and the task is cancelled or `wait` is false, or if stdout is closed (ignored, as in
    /// `answer`).
    fn put(&self, bytes: &[u8], wait: bool) -> Option<usize> {
        loop {
            let wait = wait && !self.cancel.load(Ordering::SeqCst);
            let step = Timespec { tv_sec: 0, tv_nsec: if wait { 100_000_000 } else { 0 } };
            match poll(&mut [PollFd::new(&stdio::stdout(), PollFlags::OUT)], Some(&step)) {
                Ok(0) | Err(Errno::INTR) if wait => continue,
                Ok(0) | Err(Errno::INTR) => return None,
                // There is room, or `poll` cannot tell for this kind of file: the write will.
                Ok(_) | Err(_) => {}
            }
            // A pipe that is ready takes this much without blocking.
            match write(stdio::stdout(), &bytes[..bytes.len().min(PIPE_BUF)]) {
                Ok(n @ 1..) => return Some(n),
                Err(Errno::INTR | Errno::AGAIN) if wait => {}
                _ => return None,
            }
        }
    }
}

/// The end of the session, which does not wait for a reader.
impl Drop for AnswerStream<'_> {
    fn drop(&mut self) {
        self.pay(false);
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
    if let Some(redactor) = &*REDACTOR.read().unwrap_or_else(PoisonError::into_inner) {
        redactor.redact_value(&mut record);
    }
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{record}").and_then(|()| stdout.flush());
}
