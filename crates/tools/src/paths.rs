//! Path policy: resolve symlinks first, then check against the allow lists.

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use ader_config::Allow;
use ader_engine::HostError;
use ader_hooks::{spill_dir, Violation, ViolationKind};

pub struct Sandbox {
    root: PathBuf,
    read: Vec<PathBuf>,
    write: Vec<PathBuf>,
    read_names: Vec<String>,
    write_names: Vec<String>,
}

impl Sandbox {
    pub fn new(root: &Path, allow: &Allow) -> io::Result<Self> {
        let mut sandbox = Self {
            root: root.canonicalize()?,
            read: Vec::new(),
            write: Vec::new(),
            read_names: allow.read.clone(),
            write_names: allow.write.clone(),
        };
        let resolve_all = |names: &[String]| -> io::Result<Vec<PathBuf>> {
            names
                .iter()
                .map(|n| {
                    sandbox
                        .resolve(n, true)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.message))
                })
                .collect()
        };
        let (read, write) = (resolve_all(&allow.read)?, resolve_all(&allow.write)?);
        sandbox.read = read;
        sandbox.write = write;
        Ok(sandbox)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Absolute, normalized path with symlinks resolved. With `follow_last = false` a symlink
    /// in the final position is kept as is, so remove and rename act on the link itself.
    pub fn resolve(&self, raw: &str, follow_last: bool) -> Result<PathBuf, HostError> {
        if raw.contains('\0') {
            return Err(HostError::new(format!("path {raw:?} contains a NUL byte")));
        }
        let raw_path = Path::new(raw);
        let joined = if raw_path.is_absolute() { raw_path.to_path_buf() } else { self.root.join(raw_path) };
        let mut normalized = PathBuf::new();
        for component in joined.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        canonical(&normalized, follow_last)
            .map_err(|e| HostError::new(format!("cannot resolve path `{raw}`: {e}")))
    }

    pub fn check_read(&self, raw: &str) -> Result<PathBuf, HostError> {
        let path = self.resolve(raw, true)?;
        // Output that `exec` spilled stays readable whatever `allow.read` says: the model is
        // told to read the rest of it with `fs.read`.
        if self.read.iter().any(|root| path.starts_with(root)) || path.starts_with(spill_dir(&self.root)) {
            return Ok(path);
        }
        Err(outside("allow.read", "read", raw, &self.read_names))
    }

    pub fn check_write(&self, raw: &str, follow_last: bool) -> Result<PathBuf, HostError> {
        let path = self.resolve(raw, follow_last)?;
        if self.is_protected(&path) {
            return Err(Violation {
                kind: ViolationKind::Policy,
                rule: "protected".into(),
                limit: None,
                used: None,
                message: format!("`{raw}` is protected and cannot be written, removed or renamed"),
                hint: "`.git/`, `.ader/` and `ader.toml` (at any depth), the git hooks directory and the project root itself \
                       are never writable from a script; change them by hand."
                    .into(),
            }
            .into());
        }
        if self.write.iter().any(|root| path.starts_with(root)) {
            return Ok(path);
        }
        Err(outside("allow.write", "write to", raw, &self.write_names))
    }

    fn is_protected(&self, path: &Path) -> bool {
        // ASCII case-insensitive: on a case-insensitive file system `.GIT` is `.git`.
        let is =
            |c: Component, name: &str| c.as_os_str().to_str().is_some_and(|s| s.eq_ignore_ascii_case(name));
        if path == self.root || path.components().any(|c| is(c, ".git")) {
            return true;
        }
        // At any depth: `ader -C sub` would load `sub/ader.toml` and use `sub/.ader/`.
        if let Ok(rel) = path.strip_prefix(&self.root) {
            if rel.components().any(|c| is(c, ".ader") || is(c, "ader.toml")) {
                return true;
            }
        }
        self.hooks_dir().is_some_and(|hooks| path.starts_with(hooks))
    }

    /// `core.hooksPath` from `.git/config` when it points inside the project. Read on every
    /// check, so a change by the user takes effect at once.
    fn hooks_dir(&self) -> Option<PathBuf> {
        let mut text = String::new();
        fs::File::open(self.root.join(".git/config")).ok()?.take(1 << 20).read_to_string(&mut text).ok()?;
        let dir = self.resolve(&hooks_path_setting(&text)?, true).ok()?;
        dir.starts_with(&self.root).then_some(dir)
    }

    /// Refuses a write or rename that would leave a directory looking like a git directory
    /// (`HEAD` file, `objects/` and `refs/` directories): git runs commands named in its
    /// `config`, so such a directory is code execution for whoever runs `git` there.
    /// `kind` is what ends up at `target`; `vacated` is a rename's source, which disappears.
    pub fn check_not_git_dir(
        &self,
        raw: &str,
        target: &Path,
        kind: Planted,
        vacated: Option<&Path>,
    ) -> Result<(), HostError> {
        let looks_like_git = |dir: &Path| {
            let entry = |name: &str, want_dir: bool| {
                let p = dir.join(name);
                let is_target = target.parent() == Some(dir)
                    && target
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(name));
                if is_target {
                    return want_dir == (kind == Planted::Dir);
                }
                // Missing directories on the way to the target are created by the write.
                if target.starts_with(&p) {
                    return want_dir;
                }
                vacated != Some(p.as_path()) && is_kind(&p, want_dir)
            };
            entry("HEAD", false) && entry("objects", true) && entry("refs", true)
        };
        let moved_dir_is_git = kind == Planted::Dir && vacated.is_some_and(has_git_layout);
        let in_git_dir =
            target.ancestors().skip(1).take_while(|a| a.starts_with(&self.root)).any(looks_like_git);
        if moved_dir_is_git || in_git_dir {
            return Err(Violation {
                kind: ViolationKind::Policy,
                rule: "protected".into(),
                limit: None,
                used: None,
                message: format!("`{raw}` would make a directory look like a git directory"),
                hint: "A directory with HEAD, objects/ and refs/ is a git directory, and git runs programs \
                       named in its config. Scripts may not create one; use `git init` or `git clone` \
                       through exec if they are allowed."
                    .into(),
            }
            .into());
        }
        Ok(())
    }

    /// Path relative to the project root with `/` separators; `.` for the root itself.
    pub fn display(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
            Ok(rel) => {
                rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
            }
            Err(_) => path.to_string_lossy().into_owned(),
        }
    }
}

fn outside(rule: &str, verb: &str, raw: &str, roots: &[String]) -> HostError {
    Violation {
        kind: ViolationKind::Policy,
        rule: rule.into(),
        limit: None,
        used: None,
        message: format!("cannot {verb} `{raw}`: outside {rule}"),
        hint: format!(
            "{rule} allows only these paths (relative to the project root): {}. Use a path under one of them.",
            roots.iter().map(|r| format!("`{r}`")).collect::<Vec<_>>().join(", ")
        ),
    }
    .into()
}

/// Canonicalizes the deepest existing ancestor and appends the rest, so paths that do not
/// exist yet are still checked through any symlink in front of them.
fn canonical(path: &Path, follow_last: bool) -> io::Result<PathBuf> {
    if !follow_last {
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            return Ok(canonical(parent, true)?.join(name));
        }
    }
    let mut rest = Vec::new();
    let mut current = path;
    loop {
        match current.canonicalize() {
            Ok(mut resolved) => {
                resolved.extend(rest.iter().rev());
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if current.symlink_metadata().is_ok() {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "dangling symlink"));
                }
                match (current.parent(), current.file_name()) {
                    (Some(parent), Some(name)) => {
                        rest.push(name.to_owned());
                        current = parent;
                    }
                    _ => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// What a write or rename leaves at its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Planted {
    File,
    Dir,
}

fn is_kind(path: &Path, want_dir: bool) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir() == want_dir && (want_dir || m.is_file()))
}

fn has_git_layout(dir: &Path) -> bool {
    is_kind(&dir.join("HEAD"), false)
        && is_kind(&dir.join("objects"), true)
        && is_kind(&dir.join("refs"), true)
}

/// Value of `core.hooksPath` in git config text; the last assignment wins. Parsed textually:
/// section and key names are case-insensitive, `#` and `;` start comments, quotes are dropped.
fn hooks_path_setting(config: &str) -> Option<String> {
    let mut in_core = false;
    let mut found = None;
    for line in config.lines() {
        let mut rest = line.trim();
        if let Some(header) = rest.strip_prefix('[') {
            let (name, after) = header.split_once(']').unwrap_or((header, ""));
            in_core = name.trim().eq_ignore_ascii_case("core");
            rest = after.trim();
        }
        let Some((key, value)) = rest.split_once('=') else { continue };
        if in_core && key.trim().eq_ignore_ascii_case("hookspath") {
            let value = value.trim();
            let value = match value.strip_prefix('"') {
                Some(quoted) => quoted.split('"').next().unwrap_or(""),
                None => value.split(['#', ';']).next().unwrap_or("").trim(),
            };
            found = (!value.is_empty()).then(|| value.to_owned());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::hooks_path_setting;

    #[test]
    fn hooks_path_is_found_case_insensitively_and_the_last_wins() {
        let text = "[core]\n\tbare = false\n\tHooksPath = \"tools/hooks\" # mine\n[remote \"origin\"]\n\thookspath = no\n";
        assert_eq!(hooks_path_setting(text).as_deref(), Some("tools/hooks"));
        assert_eq!(hooks_path_setting("[CORE] hookspath=a\n[core]\nhookspath = b;c\n").as_deref(), Some("b"));
        assert_eq!(hooks_path_setting("[core]\nbare = true\n"), None);
    }
}
