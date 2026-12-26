//! Toolchains and package caches outside the project (`sandbox.read`, `sandbox.env`), and what to say
//! when a program misses one (draht-dev/ader#42).

use std::env;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use ader_config::ReadGrant;
use ader_sandbox::SYSTEM_READ;

use crate::paths::{git_lookup, Sandbox};

/// Package caches a program needs to work without a network, below the home directory.
const CACHES: [(&str, &str); 3] =
    [("cargo", ".cargo/registry"), ("go", "go/pkg/mod"), ("mvn", ".m2/repository")];

/// The longest `#!` line Linux reads.
const SHEBANG_BYTES: u64 = 256;

/// What programs get besides the project.
#[derive(Debug, Default)]
pub struct Toolchains {
    grants: Vec<ReadGrant>,
    env: Vec<(String, String)>,
    /// The directories of `PATH`, links followed.
    path_dirs: Vec<PathBuf>,
}

/// Whether `path` is still what it was when it was resolved, or nothing at all. A script can put a
/// link in the place of a directory it may change, and a grant follows links.
fn unmoved(path: &Path, resolved: &Path) -> bool {
    path.canonicalize().map_or(true, |now| now == resolved)
}

/// Whether a link on the way to `path` lies where scripts, or the project's author, can change it.
fn planted(sb: &Sandbox, path: &Path) -> bool {
    let mut links = Vec::new();
    let known = git_lookup(path, None, &mut links).is_ok();
    let open =
        |link: &PathBuf| link.starts_with(sb.root()) || sb.write_roots().iter().any(|w| link.starts_with(w));
    !known || links.iter().any(open)
}

impl Toolchains {
    pub fn new(sb: &Sandbox, config: &ader_config::Sandbox, path_dirs: &[PathBuf]) -> Self {
        Self {
            grants: config.read.iter().filter(|g| !planted(sb, &g.name)).cloned().collect(),
            env: config.env.clone(),
            path_dirs: path_dirs.to_vec(),
        }
    }

    /// The variables of `sandbox.env`.
    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    /// Everything programs may read besides the system files.
    pub fn read(&self, sb: &Sandbox) -> Vec<PathBuf> {
        let resolved = sb.read_roots().iter().chain(&self.path_dirs).filter(|dir| unmoved(dir, dir)).cloned();
        let grants = self.grants.iter().filter(|g| unmoved(&g.name, &g.target));
        resolved.chain(grants.flat_map(|g| [g.name.clone(), g.target.clone()])).collect()
    }

    fn shows(&self, sb: &Sandbox, path: &Path) -> bool {
        self.read(sb).iter().any(|dir| path.starts_with(dir))
            || SYSTEM_READ.iter().any(|dir| path.starts_with(dir))
    }

    /// Why `program` could not be started, if that is because it, or the interpreter in its first line,
    /// lies where programs cannot read.
    pub fn out_of_reach(&self, sb: &Sandbox, program: &Path) -> Option<String> {
        let real = program.canonicalize().ok()?;
        let (what, path) = if self.shows(sb, &real) {
            let interpreter = interpreter(&real)?;
            let leads_to = interpreter.canonicalize().ok()?;
            let hidden = [interpreter, leads_to].into_iter().find(|p| !self.shows(sb, p))?;
            ("its interpreter is", hidden)
        } else {
            ("it is a link to", real)
        };
        Some(format!(
            "{what} {}, which programs cannot read. Only the user can change this: list the directory it is \
             installed in under `sandbox.read` in the global ader.toml (docs/sandbox.md)",
            path.display()
        ))
    }

    /// For a program that ended with an error: the package cache it could not see. Says no more about the
    /// home directory than that this one path exists.
    pub fn missing_cache(&self, sb: &Sandbox, cmd: &str) -> Option<String> {
        let (_, cache) = CACHES.iter().find(|(name, _)| *name == cmd)?;
        let path = PathBuf::from(env::var_os("HOME")?).join(cache).canonicalize().ok()?;
        (!self.shows(sb, &path)).then(|| {
            format!(
                "`~/{cache}` exists, but programs cannot read it here: only the user can change this, with \
                 `sandbox.read` and `sandbox.env` in the global ader.toml (docs/sandbox.md)."
            )
        })
    }
}

/// The program that `#!` in the first line of `script` names.
fn interpreter(script: &Path) -> Option<PathBuf> {
    let mut head = Vec::new();
    File::open(script).ok()?.take(SHEBANG_BYTES).read_to_end(&mut head).ok()?;
    let line = head.strip_prefix(b"#!")?.split(|b| *b == b'\n').next()?;
    let name = line.split(|b| b" \t\r".contains(b)).find(|word| !word.is_empty())?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(name)))
}
