//! Path policy: resolve symlinks first, then check against the allow lists.

use std::io;
use std::path::{Component, Path, PathBuf};

use ader_config::Allow;
use ader_engine::HostError;
use ader_hooks::{Violation, ViolationKind};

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
        if self.read.iter().any(|root| path.starts_with(root)) {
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
                hint: "`.git/`, `.ader/`, `ader.toml` and the project root itself are never writable \
                       from a script; change them by hand."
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
        if path == self.root || path.components().any(|c| c.as_os_str() == ".git") {
            return true;
        }
        path.strip_prefix(&self.root)
            .is_ok_and(|rel| rel == Path::new("ader.toml") || rel.starts_with(".ader"))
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
