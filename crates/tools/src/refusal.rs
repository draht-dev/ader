//! What to tell the model when a program reported that something was refused. Only the program's error output says
//! what it was, so a hint names a way out for the kind of path and action it reads there, line by line.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Words, in lower case, that mean "the sandbox refused a file". "Operation not permitted" is none of them: that is what
/// the system call filter says, of a socket for example (see `offline`), and never Landlock or a mount.
const DENIAL_WORDS: [&str; 2] = ["permission denied", "read-only file system"];
/// How words begin that say what was tried. The first such word of a line counts.
const REMOVAL_WORDS: [&str; 4] = ["remov", "unlink", "rmdir", "delet"];
const CREATION_WORDS: [&str; 6] = ["creat", "mkdir", "touch", "open", "writ", "renam"];

const GIT: &str =
    "`.git` is read-only for programs, so staging, committing and merging do not work here. Leave the \
                   changes in the working tree and say so.";
const GIT_SETTINGS: &str =
    "Programs can commit here, but the settings, hooks, remotes, packs and other worktrees of the repository are \
                            read-only for them. Leave those as they are and say what is to be changed there.";
/// Git writes a setting or the `.git` file of a submodule again, although nothing in it changes.
const SUBMODULE_WORDS: [&str; 2] = ["could not set 'core.worktree'", "/.git' for writing"];
const GIT_SUBMODULE: &str =
    "`git submodule update` and `--recurse-submodules` do not work here. Switch or merge without that option first, then \
                             use `git -C <submodule> checkout <commit>` with the commit that `git ls-files -s <submodule>` \
                             names.";
/// `git rm` says so of a submodule only, when the files in it are gone already.
const GONE_WORDS: &str = "fatal: could not remove '";
const GIT_GONE: &str =
    "A program cannot remove a submodule, because the `.git` in it stays, but the files in it are gone now. `git -C \
                        <submodule> checkout .` brings back those that Git tracks, not the ignored ones. Say that the user \
                        should run `git rm <submodule>`.";
/// What a program writes first when it stages or commits. In a repository it may commit to, this is never read-only.
const LOCK_WORDS: &str = "index.lock'";
const GIT_OTHER: &str =
    "Programs can commit to the project's repository, but the one that this is about is read-only for them. Leave the \
                         changes in its working tree and say so.";
const GIT_AUTHOR: &str =
    "Git does not know in whose name to commit. The user can say so with `git config --global user.name` and \
                          `user.email` outside of ader. Tell the user, and do not make up an author.";
/// What an overlay says of a folder that was there before the program, and any system of a move to another one.
const MOVE_WORDS: &str = "cross-device link";
const MOVE: &str =
    "This cannot be moved in one step here. `mv` copies it instead, and tools.fs.rename moves files and \
                    folders of the project.";
const GIT_MOVE: &str =
    "`git mv` cannot move a folder here. Use `mv <old> <new>` and then `git add -A <old> <new>`.";
const REMOVE: &str = "Under the native sandbox a program cannot remove entries directly in a directory that holds a \
                      protected entry (the project root, a nested repository): remove them with tools.fs.remove.";
const CREATE: &str = "The program was refused somewhere. Under the native sandbox a program cannot create, rename or \
                      remove entries directly in a directory that holds a protected entry (the project root, a \
                      nested repository): create the directory once with tools.fs.write (for example \
                      `target/.keep`) and run again, and remove entries with tools.fs.remove.";

/// What a program may do in the project's repository.
#[derive(Debug, Clone, Copy)]
pub enum Git<'a> {
    Read,
    Commit,
    /// Why it cannot commit although the user allows it.
    NoCommit(&'a str),
}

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
                let text = String::from_utf8_lossy(&line).to_lowercase();
                if self.lines.len() < KEPT_BYTES && (denied(&text) || text.contains(MOVE_WORDS)) {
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

/// Why programs cannot commit although the user allows it.
pub fn no_commit(why: &str) -> String {
    format!("The user lets programs commit, but that is not possible here: {why}.")
}

/// Whether `line`, in lower case, says that a change was refused. git reports a `.git` it cannot read as "denied":
/// `outer_repository` speaks of that.
fn denied(line: &str) -> bool {
    DENIAL_WORDS.iter().any(|word| line.contains(word)) && !line.starts_with("fatal: error opening '")
}

/// What ends a path in the text of a program.
fn ends_word(c: char) -> bool {
    c.is_whitespace() || "'\"`‘’“”()[]{}<>:;,=|".contains(c)
}

/// The one of the `hidden` files and folders that a program named when it failed. It started in `cwd`.
pub fn denied_file<'a>(
    hidden: &'a BTreeSet<PathBuf>,
    cwd: &Path,
    code: Option<i32>,
    stderr: &[u8],
) -> Option<&'a Path> {
    if code == Some(0) || hidden.is_empty() {
        return None;
    }
    named(hidden, cwd, &String::from_utf8_lossy(stderr))
}

/// The one of the `hidden` files that Git wanted to replace and could not. By then it has written other files, and it does
/// not put them back.
pub fn half_done<'a>(hidden: &'a BTreeSet<PathBuf>, cwd: &Path, stderr: &[u8]) -> Option<&'a Path> {
    const WORDS: [&str; 2] = ["error: unable to unlink old '", "error: unable to create file "];
    if hidden.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(stderr);
    let mut lines = text.lines().filter(|line| WORDS.iter().any(|words| line.starts_with(words)));
    lines.find_map(|line| named(hidden, cwd, line))
}

fn named<'a>(hidden: &'a BTreeSet<PathBuf>, cwd: &Path, text: &str) -> Option<&'a Path> {
    let mut by_name: HashMap<&OsStr, Vec<&Path>> = HashMap::new();
    for path in hidden {
        by_name.entry(path.file_name().unwrap_or_default()).or_default().push(path);
    }
    // Something in a denied folder is named with the folder.
    // A full stop can end the name or the sentence.
    let single = without_quoted(text);
    let words = single.split(ends_word).flat_map(|word| {
        let trimmed = word.trim_end_matches('.');
        [Some(word), Some(trimmed).filter(|trimmed| *trimmed != word)].into_iter().flatten()
    });
    let named = words.flat_map(|word| {
        let ends = word.match_indices('/').map(|(at, _)| at).chain([word.len()]);
        ends.filter_map(|end| {
            Some((Path::new(&word[..end]), by_name.get(Path::new(&word[..end]).file_name()?)?))
        })
    });
    let named: Vec<(&Path, &Vec<&Path>)> = named.collect();
    let exact = named.iter().find_map(|(name, paths)| {
        let path = plain(&cwd.join(name));
        paths.iter().find(|hidden| **hidden == path)
    });
    // It can have gone to another folder, and then only the end of the path is known.
    let end = || {
        named.iter().filter(|(name, _)| name.is_relative()).find_map(|(name, paths)| {
            let name = plain(name);
            paths.iter().find(|hidden| hidden.ends_with(&name))
        })
    };
    spaced(hidden, cwd, text).or_else(|| exact.or_else(end).copied())
}

/// One with a name that is more than one word. It has to stand there as a whole, from the folder the program started in
/// or, if it went to another one, from there.
fn spaced<'a>(hidden: &'a BTreeSet<PathBuf>, cwd: &Path, text: &str) -> Option<&'a Path> {
    let whole = |name: &str| {
        name.contains(ends_word)
            && text.match_indices(name).any(|(at, _)| {
                let after = text[at + name.len()..].trim_start_matches('.').chars().next();
                text[..at].chars().next_back().is_none_or(ends_word)
                    && after.is_none_or(|c| c == '/' || ends_word(c))
            })
    };
    // The most of a path counts.
    let missing = |path: &PathBuf| {
        let inside = path.strip_prefix(cwd).unwrap_or(path);
        let ends =
            (0..inside.components().count()).map(|skip| inside.components().skip(skip).collect::<PathBuf>());
        [path.clone()].into_iter().chain(ends).position(|name| name.to_str().is_some_and(whole))
    };
    let many = hidden.iter().filter(|path| path.to_str().is_some_and(|path| path.contains(ends_word)));
    many.filter_map(|path| Some((missing(path)?, path))).min().map(|(_, path)| path.as_path())
}

/// `text` without the quoted names of more than one word. A part of one is another name.
fn without_quoted(text: &str) -> String {
    let mut rest = String::new();
    for line in text.lines() {
        // Every other part was between quotes, unless one was an apostrophe.
        let parts: Vec<&str> = line.split('\'').collect();
        let quoted = parts.len() % 2 == 1;
        for (n, part) in parts.iter().enumerate() {
            if !(quoted && n % 2 == 1 && part.contains(char::is_whitespace)) {
                rest += part;
            }
            rest.push(' ');
        }
        rest.push('\n');
    }
    rest
}

/// Without `.` and `..`, as far as the path itself says where they lead.
fn plain(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            other => plain.push(other),
        }
    }
    plain
}

/// What to say of it, `path` being what the user calls it.
pub fn is_denied(path: &str) -> String {
    format!(
        "`{path}` is denied by the user's settings: programs cannot read or change it. Do not look for another way to it. \
         If the task needs it, say so in your answer."
    )
}

/// `native`: the program wrote in place, under Landlock.
pub fn hint(native: bool, git: Git<'_>, code: Option<i32>, stderr: &[u8]) -> Option<String> {
    if code == Some(0) {
        return None;
    }
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    let no_commit = match git {
        Git::NoCommit(why) => format!("{GIT} {}", no_commit(why)),
        _ => String::new(),
    };
    let in_submodule = SUBMODULE_WORDS.iter().any(|words| text.contains(words));
    let mut hints: Vec<&str> = Vec::new();
    for line in text.lines() {
        let in_git = line.split(|c: char| "/'\"`‘’ :".contains(c)).any(|part| part == ".git");
        // Git renames a new file over the old one, which cannot be replaced if it alone is read-only.
        let kept = in_git && matches!(git, Git::Commit) && line.contains("device or resource busy");
        let nameless = matches!(git, Git::Commit) && line.contains("identity unknown");
        let moved = line.contains(MOVE_WORDS);
        let gone = matches!(git, Git::Commit) && line.starts_with(GONE_WORDS);
        if !denied(line) && !kept && !nameless && !moved && !gone {
            continue;
        }
        let hint = if moved && line.starts_with("fatal: renaming ") {
            GIT_MOVE
        } else if moved {
            MOVE
        } else if nameless {
            GIT_AUTHOR
        } else if gone {
            GIT_GONE
        } else if in_git {
            match git {
                Git::Read => GIT,
                // Only the owner of the files can help there: what the sandbox closes is a read-only file system.
                Git::Commit if line.contains("permission denied") => continue,
                Git::Commit if in_submodule => GIT_SUBMODULE,
                Git::Commit if line.contains(LOCK_WORDS) => GIT_OTHER,
                Git::Commit => GIT_SETTINGS,
                Git::NoCommit(_) => &no_commit,
            }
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
    fn a_folder_that_cannot_be_moved_can_be_copied() {
        let hint = |git, text: &str| hint(false, git, Some(1), text.as_bytes());
        let of_git = "fatal: renaming 'src/a' failed: Invalid cross-device link\n";
        assert_eq!(hint(Git::Commit, of_git).as_deref(), Some(GIT_MOVE));
        let of_node = "Error: EXDEV: cross-device link not permitted, rename 'src/a' -> 'src/b'\n";
        assert_eq!(hint(Git::Read, of_node).as_deref(), Some(MOVE));
    }

    #[test]
    fn what_stays_read_only_for_a_program_that_may_commit_is_named() {
        let hint = |text: &str| hint(false, Git::Commit, Some(128), text.as_bytes());
        for (text, expected) in [
            ("error: could not lock config file .git/config: Read-only file system", GIT_SETTINGS),
            ("error: could not write config file .git/config: Device or resource busy", GIT_SETTINGS),
            ("fatal: Unable to create '/p/nested/.git/index.lock': Read-only file system", GIT_OTHER),
            ("fatal: could not open '/p/lib/.git' for writing: Read-only file system", GIT_SUBMODULE),
            ("fatal: could not remove 'lib'", GIT_GONE),
        ] {
            assert_eq!(hint(text).as_deref(), Some(expected), "{text}");
        }
        assert_eq!(hint("rm: could not remove 'lib'"), None);
        assert_eq!(hint("fatal: Unable to create '/p/.git/index.lock': Permission denied"), None);
    }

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
        refusals.read(b"no line end: read-only file system");
        assert_eq!(refusals.text(), [&refused[..], b"no line end: read-only file system"].concat());
        let mut moved = Refusals::default();
        moved.read(b"Error: EXDEV: cross-device link not permitted, rename 'a' -> 'b'\nbye\n");
        assert_eq!(hint(false, Git::Read, Some(1), &moved.text()).as_deref(), Some(MOVE));

        let mut long = Refusals::default();
        for _ in 0..1000 {
            long.read(b"permission denied");
            long.read(&[b'x'; 5000]);
            long.read(b"\n");
        }
        assert!(long.text().starts_with(b"permission denied") && long.text().len() <= 2 * KEPT_BYTES);
    }
}
