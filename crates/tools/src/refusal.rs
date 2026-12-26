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

/// `native`: the program wrote in place, under Landlock.
pub fn hint(native: bool, code: Option<i32>, stderr: &[u8]) -> Option<String> {
    if code == Some(0) {
        return None;
    }
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    let mut hints: Vec<&str> = Vec::new();
    // Go reports a socket it does not get as "not permitted", and git a `.git` it cannot read as "denied". Neither
    // is about a change; `offline` and `outer_repository` speak of them.
    let other = |line: &str| misses_network(line) || line.starts_with("fatal: error opening '");
    let denied = |line: &&str| DENIAL_WORDS.iter().any(|word| line.contains(word)) && !other(line);
    for line in text.lines().filter(denied) {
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
