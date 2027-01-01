//! `[sandbox] read` and `[sandbox.env]`: toolchains and package caches outside the project that the
//! programs of `exec` may use (draht-dev/ader#42). Only the global file may set them.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use ader_credentials::is_private_env_name;
use toml_edit::Item;

use crate::{ConfigError, Source};

/// Variables the sandbox gives a program itself, in the spelling it uses.
const SET_BY_SANDBOX: [&str; 10] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "TERM",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// An entry of `sandbox.read` that exists on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadGrant {
    /// As written, with the home directory for `~`. An entry with `..` has its target here.
    pub name: PathBuf,
    /// Where it leads, all links followed.
    pub target: PathBuf,
}

/// A place that no entry may be or contain, and whether one may lie inside.
type Closed = (&'static str, PathBuf, bool);

/// What the entries of the global file are checked against.
pub(crate) struct Places {
    /// `$HOME` as it is set.
    home: Option<PathBuf>,
    /// By name: links are followed only when there is an entry to check.
    closed: Vec<Closed>,
}

impl Places {
    /// `var` looks up environment variables; `global_file` is the global configuration file.
    pub fn new(var: &dyn Fn(&str) -> Option<OsString>, global_file: Option<&Path>) -> Self {
        let dir = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
        let home = dir("HOME");
        let cache = dir("XDG_CACHE_HOME").or_else(|| Some(home.as_ref()?.join(".cache")));
        let temp = dir("TMPDIR").unwrap_or_else(|| "/tmp".into());
        let stage = temp.join(format!("ader-stage-{}", rustix::process::geteuid().as_raw()));
        let closed = [
            ("the home directory", home.clone(), true),
            ("the temporary directory", Some("/tmp".into()), true),
            // Other processes and devices, not files: the environment of a process is in there.
            ("/proc", Some("/proc".into()), false),
            ("/dev", Some("/dev".into()), false),
            ("ader's configuration directory", global_file.and_then(Path::parent).map(PathBuf::from), false),
            ("ader's cache directory", cache.map(|c| c.join("ader")), false),
            ("ader's directory for staged changes", Some(stage), false),
        ];
        let closed = closed.into_iter().filter_map(|(what, path, inside)| Some((what, path?, inside)));
        Self { home, closed: closed.collect() }
    }

    /// The closed places, links followed.
    fn closed(&self) -> Vec<Closed> {
        let real = |path: &PathBuf| lead(path).map_or_else(|_| path.clone(), |(real, _)| real);
        self.closed.iter().map(|(what, path, inside)| (*what, real(path), *inside)).collect()
    }

    /// `~/x` below the home directory; every other text as it is.
    pub(crate) fn expand(&self, text: &str) -> Result<PathBuf, String> {
        match (text.strip_prefix("~/"), &self.home) {
            (None, _) => Ok(PathBuf::from(text)),
            (Some(rest), Some(home)) => Ok(home.join(rest.trim_start_matches('/'))),
            (Some(_), None) => Err("starts with `~/`, but HOME is not set to an absolute path".to_owned()),
        }
    }

    /// `None` when there is no such file or directory on this machine.
    fn grant(&self, text: &str, closed: &[Closed]) -> Result<Option<ReadGrant>, String> {
        let written = if text == "~" { self.expand("~/")? } else { self.expand(text)? };
        if !written.is_absolute() || text.contains('\0') {
            return Err("must be an absolute path or start with `~/`".to_owned());
        }
        let (target, exists) = lead(&written).map_err(|e| format!("cannot be looked up: {e}"))?;
        for (what, path, inside) in closed {
            if path.starts_with(&target) {
                return Err(format!(
                    "is or contains {what}; list the directory programs need, such as `~/.cargo/registry`"
                ));
            }
            if !inside && target.starts_with(path) {
                return Err(format!("lies in {what}"));
            }
        }
        let name = if written.components().any(|c| c == Component::ParentDir) {
            target.clone()
        } else {
            written.components().collect()
        };
        Ok(exists.then_some(ReadGrant { name, target }))
    }
}

/// Where `path` leads and whether something is there. What does not exist yet is put behind the
/// part that does.
fn lead(path: &Path) -> std::io::Result<(PathBuf, bool)> {
    for known in path.ancestors() {
        match known.canonicalize() {
            Ok(real) if known == path => return Ok((real, true)),
            Ok(real) => return Ok((real.join(path.strip_prefix(known).unwrap_or(path)), false)),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(e) => return Err(e),
        }
    }
    Ok((path.to_owned(), false))
}

// Errors name an entry by its number and never repeat its text.
impl Source<'_> {
    pub(crate) fn sandbox_read(&self, places: &Places, item: &Item) -> Result<Vec<ReadGrant>, ConfigError> {
        const FIELD: &str = "sandbox.read";
        let array = item
            .as_array()
            .ok_or_else(|| self.error(item.span(), Some(FIELD), "expected an array of paths"))?;
        let closed = if array.is_empty() { Vec::new() } else { places.closed() };
        let mut grants = Vec::new();
        for (i, entry) in array.iter().enumerate() {
            let grant = entry
                .as_str()
                .ok_or_else(|| "must be a string".to_owned())
                .and_then(|text| places.grant(text, &closed))
                .map_err(|why| self.error(entry.span(), Some(FIELD), format!("entry {} {why}", i + 1)))?;
            grants.extend(grant);
        }
        Ok(grants)
    }

    pub(crate) fn sandbox_env(
        &self,
        places: &Places,
        item: &Item,
    ) -> Result<Vec<(String, String)>, ConfigError> {
        const FIELD: &str = "sandbox.env";
        let table = item
            .as_table_like()
            .ok_or_else(|| self.error(item.span(), Some(FIELD), "expected a table of names and values"))?;
        let mut vars = Vec::new();
        for (name, item) in table.iter() {
            let key = table.get_key_value(name).and_then(|(k, _)| k.span()).or_else(|| item.span());
            let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            if name.is_empty() || name.as_bytes()[0].is_ascii_digit() || !name.bytes().all(plain) {
                let why = "a name has only letters, digits and `_`, and does not start with a digit";
                return Err(self.error(key, Some(FIELD), why));
            }
            let field = format!("{FIELD}.{name}");
            if SET_BY_SANDBOX.contains(&name) {
                return Err(self.error(key, Some(&field), "the sandbox sets this variable itself"));
            }
            if is_private_env_name(name) {
                let why =
                    "programs never get a variable with such a name: it stands for a credential or a proxy";
                return Err(self.error(key, Some(&field), why));
            }
            let value = item
                .as_str()
                .filter(|v| !v.contains('\0'))
                .ok_or_else(|| "expected a string without NUL".to_owned())
                .and_then(|text| places.expand(text))
                .map_err(|why| self.error(item.span(), Some(&field), why))?;
            // The parts came from a string and from `HOME`.
            let value = value.into_os_string().into_string();
            vars.push((
                name.to_owned(),
                value.map_err(|_| self.error(item.span(), Some(&field), "HOME is not UTF-8"))?,
            ));
        }
        Ok(vars)
    }
}
