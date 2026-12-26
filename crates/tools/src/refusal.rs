//! What to tell the model when a program reported that something was refused. Only the program's error output says
//! what it was, so a hint names a way out for the kind of path and action it reads there, line by line.

/// Words, in lower case, that mean "the sandbox said no".
const DENIAL_WORDS: [&str; 3] = ["permission denied", "operation not permitted", "read-only file system"];
const REMOVAL_WORDS: [&str; 4] = ["remove", "unlink", "rmdir", "delete"];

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
    for line in text.lines().filter(|line| DENIAL_WORDS.iter().any(|word| line.contains(word))) {
        let hint = if line.split(|c: char| "/'\"`‘’ :".contains(c)).any(|part| part == ".git") {
            GIT
        } else if !native {
            continue;
        } else if REMOVAL_WORDS.iter().any(|word| line.contains(word)) {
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
