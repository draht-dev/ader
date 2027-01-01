//! `hooks.deny`: patterns for paths and commands. docs/budgets.md describes them for users.
//!
//! An entry is a path pattern when it contains `/`, a command pattern when it contains a space.
//! One with both or neither could be either, so it is refused unless it says which it is with
//! `path:` or `exec:`. A pattern that could never match is refused too: a typo must not look
//! like protection.

use std::fmt;
use std::str::FromStr;

use toml_edit::{Item, Value};

use crate::{ConfigError, Source};

const PATH: &str = "path:";
const EXEC: &str = "exec:";

/// One entry of `hooks.deny`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DenyRule {
    text: String,
    pattern: DenyPattern,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyPattern {
    Path(PathPattern),
    Command(CommandPattern),
}

/// A pattern for the components of a path, e.g. `**/.env*`. It covers a path when it matches the
/// path or a directory above it. Names are compared without regard to ASCII case, because some
/// file systems do so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathPattern(Vec<Segment>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    /// `**`: any number of components, also none.
    Any,
    Name(String),
}

/// A pattern for a whole command line, e.g. `git push*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPattern(String);

/// Ends of names that say that a `.env` file is there to be shared.
const SHARED: [&str; 6] = ["example", "sample", "template", "dist", "defaults", "schema"];

/// Whether a file of this name usually holds secrets: `.env`, and `.env.local` and the like, but not `.env.example`.
/// A directory of that name is none: some Python projects keep their environment in `.env/`.
pub fn is_env_file(name: &[u8]) -> bool {
    let name = name.to_ascii_lowercase();
    match name.strip_prefix(b".env") {
        Some([]) => true,
        Some([b'.', rest @ ..]) => {
            let last = rest.rsplit(|b| *b == b'.').next().unwrap_or_default();
            !SHARED.iter().any(|shared| last == shared.as_bytes())
        }
        _ => false,
    }
}

impl DenyRule {
    pub fn pattern(&self) -> &DenyPattern {
        &self.pattern
    }

    pub fn path(&self) -> Option<&PathPattern> {
        match &self.pattern {
            DenyPattern::Path(path) => Some(path),
            DenyPattern::Command(_) => None,
        }
    }
}

/// The entry as written in the file.
impl fmt::Display for DenyRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl FromStr for DenyRule {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        if text.trim() != text || text.is_empty() {
            return Err("must not be empty or start or end with a blank".into());
        }
        if text.contains(char::is_control) {
            return Err("must not contain control characters".into());
        }
        // Read as plain text these would silently protect nothing.
        if let Some(c) = text.chars().find(|c| "[]{}\\".contains(*c)) {
            return Err(format!(
                "`{c}` is not supported; the wildcards are `*`, `?` and `**` (use `?` for one character)"
            ));
        }
        let pattern = if let Some(path) = text.strip_prefix(PATH) {
            DenyPattern::Path(PathPattern::parse(path)?)
        } else if let Some(command) = text.strip_prefix(EXEC) {
            DenyPattern::Command(CommandPattern::parse(command)?)
        } else {
            match (text.contains('/'), text.contains(' ')) {
                (true, false) => DenyPattern::Path(PathPattern::parse(text)?),
                (false, true) => DenyPattern::Command(CommandPattern::parse(text)?),
                (true, true) => {
                    return Err(format!("could be a path or a command; put `{PATH}` or `{EXEC}` in front of it"))
                }
                (false, false) => {
                    return Err(format!(
                        "could be a path or a command; put `**/` in front of it for files and directories of that \
                         name, `./` for one in the project root, or `{EXEC}` for a command"
                    ))
                }
            }
        };
        Ok(Self { text: text.to_owned(), pattern })
    }
}

impl PathPattern {
    fn parse(text: &str) -> Result<Self, String> {
        if text.starts_with('/') || text.starts_with('~') {
            return Err(
                "a path pattern is relative to the project root; start it with `**/` to match at any \
                        depth"
                    .into(),
            );
        }
        let mut segments = Vec::new();
        for part in text.split('/') {
            match part {
                "" | "." => {}
                ".." => return Err("a path pattern must not contain `..`".into()),
                "**" => {
                    // `**/**` means `**`.
                    if segments.last() != Some(&Segment::Any) {
                        segments.push(Segment::Any);
                    }
                }
                name if name.contains("**") => {
                    return Err("`**` must stand alone between slashes, as in `**/name`".into())
                }
                name => segments.push(Segment::Name(name.to_owned())),
            }
        }
        if segments.is_empty() {
            return Err("names the project root itself; to deny everything write `**/*`".into());
        }
        Ok(Self(segments))
    }

    /// The names the pattern starts with before its first wildcard.
    pub fn fixed(&self) -> Vec<&str> {
        self.0
            .iter()
            .map_while(|s| match s {
                Segment::Name(name) if !name.contains(['*', '?']) => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Whether the pattern starts with `**`, so that it does not depend on where the path starts.
    pub fn floats(&self) -> bool {
        self.0.first() == Some(&Segment::Any)
    }

    /// Whether the pattern is `**/name`, so that only the last name of a path decides.
    pub fn name_only(&self) -> bool {
        matches!(&self.0[..], [Segment::Any, Segment::Name(_)])
    }

    /// Whether the pattern without its first `skip` segments matches `components` or a directory
    /// above them. Work is bounded by segments times path length.
    pub fn covers<'a>(&self, skip: usize, components: impl IntoIterator<Item = &'a [u8]>) -> bool {
        let segments = self.0.get(skip..).unwrap_or_default();
        // `at[i]`: the first `i` segments match what was read so far.
        let mut at = vec![false; segments.len() + 1];
        at[0] = true;
        let pass_any = |at: &mut Vec<bool>| {
            for (i, segment) in segments.iter().enumerate() {
                at[i + 1] |= at[i] && *segment == Segment::Any;
            }
        };
        pass_any(&mut at);
        for component in components {
            if at[segments.len()] {
                return true;
            }
            let mut next = vec![false; segments.len() + 1];
            for (i, segment) in segments.iter().enumerate().filter(|(i, _)| at[*i]) {
                match segment {
                    Segment::Any => next[i] = true,
                    Segment::Name(name) => next[i + 1] |= wildcard(name.as_bytes(), component, true),
                }
            }
            pass_any(&mut next);
            at = next;
        }
        at[segments.len()]
    }
}

impl CommandPattern {
    fn parse(text: &str) -> Result<Self, String> {
        if text.is_empty() || text.starts_with(' ') {
            return Err("a command pattern starts with a program name or `*`".into());
        }
        if text.contains("  ") {
            return Err("the words of a command are joined by one space; write one between words".into());
        }
        // `exec` takes a bare program name, so `/usr/bin/git push*` would never match.
        let program = text.split(' ').next().unwrap_or_default();
        if program.split('*').next().is_some_and(|start| start.contains('/')) {
            return Err("`exec` takes a bare program name, so the command must not start with a path".into());
        }
        Ok(Self(text.to_owned()))
    }

    /// Whether the pattern matches all of `command`, the program and its arguments joined by
    /// single spaces. `*` also matches blanks and slashes.
    pub fn matches(&self, command: &str) -> bool {
        wildcard(self.0.as_bytes(), command.as_bytes(), false)
    }
}

/// `*` is any text, `?` one character, everything else itself. Without recursion: only the last
/// `*` is ever tried again, so the work is at most pattern times text.
fn wildcard(pattern: &[u8], text: &[u8], ignore_case: bool) -> bool {
    let same = |a: u8, b: u8| a == b || (ignore_case && a.eq_ignore_ascii_case(&b));
    let continues = |t: usize| text.get(t).is_some_and(|b| b & 0xC0 == 0x80);
    let (mut p, mut t) = (0, 0);
    // Where to go on after a mismatch: behind the last `*`, one byte further in the text.
    let mut retry: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'*') => {
                p += 1;
                retry = Some((p, t));
                continue;
            }
            Some(b'?') if !continues(t) => {
                p += 1;
                t += 1;
                while continues(t) {
                    t += 1;
                }
                continue;
            }
            Some(&c) if c != b'?' && same(c, text[t]) => {
                p += 1;
                t += 1;
                continue;
            }
            _ => {}
        }
        let Some((star, from)) = retry else { return false };
        retry = Some((star, from + 1));
        (p, t) = (star, from + 1);
    }
    pattern[p..].iter().all(|c| *c == b'*')
}

/// The global patterns, then what the project adds: a project cannot remove one.
pub(crate) fn union(global: &[DenyRule], project: &[DenyRule]) -> Vec<DenyRule> {
    let mut all = global.to_vec();
    all.extend(project.iter().filter(|rule| !global.contains(rule)).cloned());
    all
}

impl Source<'_> {
    /// Errors give the number of the entry, never its text: it can hold a credential, and the
    /// redaction does not find one that was quoted or cut.
    pub(crate) fn deny(&self, item: &Item, field: &str) -> Result<Vec<DenyRule>, ConfigError> {
        let array = item
            .as_array()
            .ok_or_else(|| self.error(item.span(), Some(field), "expected an array of strings".to_owned()))?;
        let parse = |(i, entry): (usize, &Value)| {
            let rule = entry.as_str().ok_or_else(|| "must be a string".to_owned()).and_then(str::parse);
            rule.map_err(|why| self.error(entry.span(), Some(field), format!("entry {}: {why}", i + 1)))
        };
        array.iter().enumerate().map(parse).collect()
    }
}
