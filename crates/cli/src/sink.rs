//! Everything ader writes to stdout and stderr goes through this module, and every line passes the
//! masking here: the credentials are replaced once, at the place where text leaves the process,
//! not at each place that produces text (those are many, and one of them is always forgotten: a
//! tool-call id, a directory name, a request id, an error that quotes the model string).
//! A test reads the sources and fails for a write that bypasses it.

use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;

use ader_hooks::Redactor;
use serde_json::Value;

use crate::sanitize::sanitize;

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
pub fn say(line: impl std::fmt::Display) {
    eprintln!("{}", clean(&line.to_string()));
}

/// Fixed text of ader itself (version, usage), written as it is.
pub fn print_static(text: &str) {
    println!("{text}");
}

/// The usage error: the message quotes what was typed.
pub fn say_usage(message: &str, usage: &str) {
    eprintln!("{}\n{usage}", clean(&format!("ader: {message}")));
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

/// One JSON record on stdout, whole: a line is never interleaved with another. Every string value
/// is masked; field names, numbers and the event `type` and `v` stay (the event names are ader's
/// own and some are longer than a credential can be short). A closed stdout is ignored.
pub fn json_line(record: &Value) {
    let mut record = record.clone();
    if let Some(redactor) = REDACTOR.get() {
        let kind = record.get("type").cloned();
        redactor.redact_strings(&mut record);
        if let (Some(kind), Some(object)) = (kind, record.as_object_mut()) {
            object.insert("type".into(), kind);
        }
    }
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{record}").and_then(|()| stdout.flush());
}
