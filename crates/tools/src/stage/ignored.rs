//! What Git ignores. Only a rule that Git certainly reads the same way hands a directory to the program: where
//! this is wrong, somebody's edit is lost.
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ader_hooks::open_regular;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match;

/// Git reads files a hundred times as long. No project needs them.
const MAX_BYTES: u64 = 1 << 20;

/// Answers for one look at the project. Every ignore file is read once, however many directories it covers.
#[derive(Default)]
pub(super) struct Ignored {
    /// Whether the directory is ignored, and the top of the repository it is in.
    dirs: HashMap<PathBuf, (bool, PathBuf)>,
    /// `None` is a file that may hold an exception that is not understood.
    rules: HashMap<PathBuf, Option<Gitignore>>,
}

impl Ignored {
    /// Whether Git ignores `dir` as a whole, by the rules between it and `base`. A rule that names a
    /// single file, such as `.env`, does not count.
    pub fn contains(&mut self, base: &Path, dir: &Path) -> bool {
        self.directory(base, dir).0
    }

    /// Whether Git ignores the file at `path`, alone or with its directory.
    pub fn file(&mut self, base: &Path, path: &Path) -> bool {
        let (ignored, top) = self.directory(base, path.parent().unwrap_or(path));
        ignored || self.matches(&top, path, false)
    }

    fn directory(&mut self, base: &Path, dir: &Path) -> (bool, PathBuf) {
        if let Some(known) = self.dirs.get(dir) {
            return known.clone();
        }
        let found = match dir.parent() {
            Some(parent)
                if dir != base
                    && dir.starts_with(base)
                    && fs::symlink_metadata(dir.join(".git")).is_err() =>
            {
                let (ignored, top) = self.directory(base, parent);
                (ignored || self.matches(&top, dir, true), top)
            }
            // A repository in an ignored directory, a worktree for example, is somebody's work again.
            _ => (false, dir.to_owned()),
        };
        self.dirs.insert(dir.to_owned(), found.clone());
        found
    }

    /// The nearest file that has something to say decides.
    fn matches(&mut self, top: &Path, path: &Path, is_dir: bool) -> bool {
        let above =
            path.ancestors().skip(1).take_while(|at| at.starts_with(top)).map(|at| (at, ".gitignore"));
        let decided = above.chain([(top, ".git/info/exclude")]).find_map(|(at, name)| {
            let rules = self.rules.entry(at.join(name)).or_insert_with(|| read(at, name));
            match rules.as_ref().map(|rules| rules.matched(path, is_dir)) {
                Some(Match::None) => None,
                Some(Match::Ignore(_)) => Some(true),
                Some(Match::Whitelist(_)) | None => Some(false),
            }
        });
        decided.unwrap_or(false)
    }
}

fn read(dir: &Path, name: &str) -> Option<Gitignore> {
    let mut text = Vec::new();
    match open_regular(OpenOptions::new().read(true), &dir.join(name)) {
        Ok(file) => file.take(MAX_BYTES + 1).read_to_end(&mut text).ok()?,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => 0,
        Err(_) => return None,
    };
    if text.len() as u64 > MAX_BYTES {
        return None;
    }
    let mut builder = GitignoreBuilder::new(dir);
    for line in text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&text).split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let known = std::str::from_utf8(line)
            .is_ok_and(|line| read_alike(line) && builder.add_line(None, line).is_ok());
        if !known && line.starts_with(b"!") {
            return None;
        }
    }
    builder.build().ok()
}

/// Whether the crate and Git agree on `line`, as a comparison with random lines showed. They do not on
/// braces, escapes, blanks other than the space, `//`, `***` and most of what a `[class]` can hold.
fn read_alike(line: &str) -> bool {
    let plain = |c: char| c == ' ' || !(c.is_whitespace() || c.is_control() || "\\{}".contains(c));
    let class = |rest: &str| {
        rest.split_once(']').is_some_and(|(class, _)| {
            class.starts_with(|c: char| c.is_ascii_alphanumeric())
                && class.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && class.matches('-').count() < 2
        })
    };
    line.chars().all(plain)
        && line.split('[').skip(1).all(class)
        && !["//", "***"].iter().any(|s| line.contains(s))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    fn ignored(files: &[(&str, &[u8])], dir: impl AsRef<Path>) -> bool {
        let project = tempfile::tempdir().unwrap();
        let base = project.path().canonicalize().unwrap();
        for (name, text) in files {
            fs::create_dir_all(base.join(name).parent().unwrap()).unwrap();
            fs::write(base.join(name), text).unwrap();
        }
        Ignored::default().contains(&base, &base.join(dir))
    }

    #[test]
    fn directories_are_ignored_as_git_does_it_or_not_at_all() {
        for (rules, dir, expected) in [
            ("target/", "a/target/debug", true),
            ("/target\r\n", "target", true),
            ("/target/", "a/target", false),
            ("\u{feff}docs/", "docs", true),
            ("docs/  ", "docs", true),
            ("[Dd]ebug*/\n!/Debug/", "x/Debug-1", true),
            ("[Dd]ebug*/\n!/Debug/", "Debug", false),
            ("a/**/out-[0-9]/", "a/b/c/out-1", true),
            ("docs", ".", false),
            // Not what they look like, for Git.
            ("src/{docs,examples}/", "src/docs", false),
            ("docs/\t", "docs", false),
            ("docs/\u{a0}", "docs", false),
            ("**//", "docs", false),
            ("src[!a]docs/", "src/docs", false),
            // Uncertain exceptions cancel the whole file.
            ("*/\n!{docs}/", "other", false),
            ("*/\n!/***/", "a/docs", false),
            ("*/\n!docs\\ /", "docs ", false),
        ] {
            assert_eq!(ignored(&[(".gitignore", rules.as_bytes())], dir), expected, "{rules:?} {dir}");
        }
        let bytes = b"src/*/\n!src/\xff/";
        assert!(!ignored(&[(".gitignore", bytes)], OsStr::from_bytes(b"src/\xff")));
        let long = [&b"docs/\n"[..], &[b'#'; 1 << 20]].concat();
        assert!(!ignored(&[(".gitignore", &long)], "docs"));
    }

    #[test]
    fn the_nearest_file_decides_and_a_repository_inside_starts_anew() {
        let files: &[(&str, &[u8])] = &[
            (".git/info/exclude", b"local/\nkept/\n"),
            (".gitignore", b"out/\ntrees/\n!kept/\n"),
            ("a/.gitignore", b"!out/\n"),
            ("trees/one/.git", b"gitdir: elsewhere\n"),
            ("trees/one/.gitignore", b"build/\n"),
        ];
        for (dir, expected) in [
            ("local", true),
            ("kept", false),
            ("b/out", true),
            ("a/out", false),
            ("trees", true),
            ("trees/two", true),
            ("trees/one", false),
            ("trees/one/out", false),
            ("trees/one/build", true),
        ] {
            assert_eq!(ignored(files, dir), expected, "{dir}");
        }
    }

    #[test]
    fn a_linked_ignore_file_does_not_count_and_each_file_is_read_once() {
        let project = tempfile::tempdir().unwrap();
        let base = project.path().canonicalize().unwrap();
        fs::write(base.join("rules"), "dist/\n").unwrap();
        std::os::unix::fs::symlink("rules", base.join(".gitignore")).unwrap();
        assert!(!Ignored::default().contains(&base, &base.join("dist")));
        fs::rename(base.join("rules"), base.join(".gitignore")).unwrap();
        let mut ignored = Ignored::default();
        for i in 0..100 {
            assert!(ignored.contains(&base, &base.join(format!("dist/d{i}/deep"))));
        }
        assert_eq!(ignored.rules.len(), 1);
    }
}
