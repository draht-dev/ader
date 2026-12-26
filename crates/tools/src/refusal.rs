//! What to tell the model when a program reported that something was refused. Only the program's error output says
//! what it was, so a hint names a way out for the kind of path and action it reads there, line by line.

use crate::offline::misses_network;

/// Words, in lower case, that mean "the sandbox said no".
const DENIAL_WORDS: [&str; 3] = ["permission denied", "operation not permitted", "read-only file system"];
/// How words begin that say what was tried. The first such word of a line counts.
const REMOVAL_WORDS: [&str; 4] = ["remov", "unlink", "rmdir", "delet"];
const CREATION_WORDS: [&str; 6] = ["creat", "mkdir", "touch", "open", "writ", "renam"];

const GIT: &str =
    "`.git` is read-only for programs, so staging, committing and merging do not work here. Leave the \
                   changes in the working tree and say so.";
const REMOVE: &str = "Under the native sandbox a program cannot remove entries directly in a directory that holds a \
                      protected entry (the project root, a nested repository): remove them with tools.fs.remove.";
const CREATE: &str = "The program was refused somewhere. Under the native sandbox a program cannot create, rename or \
                      remove entries directly in a directory that holds a protected entry (the project root, a \
                      nested repository): create the directory once with tools.fs.write (for example \
                      `target/.keep`) and run again, and remove entries with tools.fs.remove.";

/// How much is kept of one line. No further line is kept once all together have as much.
const KEPT_BYTES: usize = 2048;

/// The lines a program that runs on wrote about something refused. It writes much else, which must not push them
/// out, and what was refused during an earlier request is no reason for a later one to fail.
#[derive(Debug, Default)]
pub struct Refusals {
    lines: Vec<u8>,
    /// The line it is writing.
    line: Vec<u8>,
}

impl Refusals {
    pub fn read(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            let whole = part.strip_suffix(b"\n");
            let text = whole.unwrap_or(part);
            let room = KEPT_BYTES.saturating_sub(self.line.len()).min(text.len());
            self.line.extend_from_slice(&text[..room]);
            if whole.is_some() {
                let line = std::mem::take(&mut self.line);
                if self.lines.len() < KEPT_BYTES && denied(&String::from_utf8_lossy(&line).to_lowercase()) {
                    self.lines.extend(line);
                    self.lines.push(b'\n');
                }
            }
        }
    }

    /// For [`hint`].
    pub fn text(&self) -> Vec<u8> {
        [&self.lines[..], &self.line].concat()
    }
}

/// Whether `line`, in lower case, says that a change was refused. Go reports a socket it does not get as "not
/// permitted", and git a `.git` it cannot read as "denied": `offline` and `outer_repository` speak of those.
fn denied(line: &str) -> bool {
    let other = || misses_network(line) || line.starts_with("fatal: error opening '");
    DENIAL_WORDS.iter().any(|word| line.contains(word)) && !other()
}

/// `native`: the program wrote in place, under Landlock.
pub fn hint(native: bool, code: Option<i32>, stderr: &[u8]) -> Option<String> {
    if code == Some(0) {
        return None;
    }
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    let mut hints: Vec<&str> = Vec::new();
    for line in text.lines().filter(|line| denied(line)) {
        let hint = if line.split(|c: char| "/'\"`‘’ :".contains(c)).any(|part| part == ".git") {
            GIT
        } else if !native {
            continue;
        } else if is_removal(line) {
            REMOVE
        } else {
            CREATE
        };
        if !hints.contains(&hint) {
            hints.push(hint);
        }
    }
    (!hints.is_empty()).then(|| hints.join(" "))
}

/// Whether `line`, in lower case, reports a removal: `rm: cannot remove 'x'`, but not `mkdir: cannot create directory
/// 'remove-me'` nor `sh: line 1: delete: permission denied`. A name in quotes is no word, nor is one with more than
/// letters or one before a colon, unless it is the program at the start.
fn is_removal(line: &str) -> bool {
    let mut words = String::new();
    let mut quote = None;
    let mut before = ' ';
    for c in line.chars() {
        match quote {
            Some(end) if c == end => quote = None,
            Some(_) => {}
            None => match c {
                // Not the one in `can't`.
                '\'' | '"' | '`' if !before.is_alphanumeric() => quote = Some(c),
                '‘' => quote = Some('’'),
                _ => words.push(c),
            },
        }
        before = c;
    }
    let starts = |word: &str, with: &[&str]| with.iter().any(|start| word.starts_with(start));
    words
        .split_whitespace()
        .enumerate()
        .filter_map(|(at, word)| match word.strip_suffix(':') {
            Some(name) => (at == 0).then_some(name),
            None => Some(word.trim_end_matches(',')),
        })
        .filter(|word| word.chars().all(char::is_alphabetic))
        .find(|word| *word == "rm" || starts(word, &REMOVAL_WORDS) || starts(word, &CREATION_WORDS))
        .is_some_and(|word| !starts(word, &CREATION_WORDS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_outlives_what_is_written_after_it_and_the_kept_text_stays_small() {
        let refused = b"EACCES: Permission denied, mkdir '/home/x'\n";
        let mut refusals = Refusals::default();
        refusals.read(b"starting\nEACCES: Permission den");
        refusals.read(b"ied, mkdir '/home/x'\n");
        for _ in 0..1000 {
            refusals.read(b"[info] still working\n");
        }
        assert_eq!(refusals.text(), refused);
        refusals.read(b"no line end: operation not permitted");
        assert_eq!(refusals.text(), [&refused[..], b"no line end: operation not permitted"].concat());

        let mut long = Refusals::default();
        for _ in 0..1000 {
            long.read(b"permission denied");
            long.read(&[b'x'; 5000]);
            long.read(b"\n");
        }
        assert!(long.text().starts_with(b"permission denied") && long.text().len() <= 2 * KEPT_BYTES);
    }
}
