//! Toolchains and package caches outside the project (`sandbox.read`, `sandbox.env`), and what to say
//! when a program misses one (draht-dev/ader#42).

use std::collections::BTreeMap;
use std::env;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use ader_sandbox::{Backend, SYSTEM_READ};

use crate::paths::{git_lookup, Sandbox};

/// Package managers that need their cache to work without a network: the cache below the home directory,
/// and what they print when they cannot get a dependency.
const CACHES: [(&str, &str, &[&str]); 3] = [
    (
        "cargo",
        ".cargo/registry",
        &[
            "no matching package named",
            "update registry `",
            "error: failed to download",
            "network failure seems to have happened",
            "you are in the offline mode (--offline)",
        ],
    ),
    ("go", "go/pkg/mod", &["/@v/", "module lookup disabled by GOPROXY=off", "unrecognized import path"]),
    (
        "mvn",
        ".m2/repository",
        &[
            "Could not resolve dependencies for project",
            "one of its dependencies could not be resolved",
            "Non-resolvable parent POM",
        ],
    ),
];

/// The longest `#!` line Linux reads.
const SHEBANG_BYTES: u64 = 256;

/// What programs get besides the project.
#[derive(Debug, Default)]
pub struct Toolchains {
    /// Where the entries of `sandbox.read` lead, links followed.
    read: Vec<PathBuf>,
    /// The links on the way there, each with where it leads.
    links: BTreeMap<PathBuf, PathBuf>,
    env: Vec<(String, String)>,
    /// The directories of `PATH`, links followed.
    path_dirs: Vec<PathBuf>,
}

/// A script can put a link in the place of a directory it may change, and a grant follows links.
fn unmoved(dir: &&PathBuf) -> bool {
    dir.canonicalize().map_or(true, |now| now == **dir)
}

/// The symbolic links on the way to `path`, and its end.
fn way(path: &Path) -> Option<(Vec<PathBuf>, PathBuf)> {
    let mut links = Vec::new();
    let end = git_lookup(path, None, &mut links, &mut Vec::new()).ok()?;
    Some((links, end))
}

impl Toolchains {
    pub fn new(sb: &Sandbox, config: &ader_config::Sandbox, path_dirs: &[PathBuf]) -> Self {
        let mut out = Self { env: config.env.clone(), path_dirs: path_dirs.to_vec(), ..Self::default() };
        // Where scripts, or the project's author, can change a link.
        let open = |link: &PathBuf| {
            link.starts_with(sb.root()) || sb.write_roots().iter().any(|w| link.starts_with(w))
        };
        for grant in &config.read {
            let Some((links, _)) = way(&grant.name) else { continue };
            if !links.iter().any(open) {
                out.read.push(grant.target.clone());
                out.links.extend(
                    links.into_iter().filter_map(|link| Some((link.clone(), link.canonicalize().ok()?))),
                );
            }
        }
        out
    }

    /// The variables of `sandbox.env`.
    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    /// The links programs find besides the ones in a directory of [`Toolchains::read`].
    pub fn links(&self) -> &BTreeMap<PathBuf, PathBuf> {
        &self.links
    }

    /// Everything programs may read besides the system files.
    pub fn read(&self, sb: &Sandbox) -> Vec<PathBuf> {
        sb.read_roots().iter().filter(unmoved).cloned().chain(self.programs()).collect()
    }

    /// The same without the project: where programs are, and what they need to start.
    pub fn programs(&self) -> Vec<PathBuf> {
        self.path_dirs.iter().chain(&self.read).filter(unmoved).cloned().collect()
    }

    pub(crate) fn shows(&self, sb: &Sandbox, path: &Path) -> bool {
        self.read(sb).iter().any(|dir| path.starts_with(dir))
            || SYSTEM_READ.iter().any(|dir| path.starts_with(dir))
    }

    /// The first place on the way to `path` that programs cannot see, in words. Landlock asks only about
    /// the end of the way; in bubblewrap's mount table a link has to be there, too. `also`: folders that this call
    /// shows them besides.
    pub(crate) fn hidden(
        &self,
        sb: &Sandbox,
        backend: Backend,
        path: &Path,
        also: &[&Path],
    ) -> Option<String> {
        let (links, end) = way(path)?;
        let shown = |path: &Path| self.shows(sb, path) || also.iter().any(|dir| path.starts_with(dir));
        let missing = |link: &&PathBuf| {
            backend == Backend::Bwrap
                && !shown(link)
                && !self.links.contains_key(*link)
                && !SYSTEM_READ.iter().any(|dir| Path::new(dir).starts_with(link))
        };
        match links.iter().find(missing) {
            Some(link) => Some(format!("{} (a link on the way to {})", link.display(), end.display())),
            None => (!shown(&end)).then(|| end.display().to_string()),
        }
    }

    /// Why `program` could not be started, if that is because programs cannot see it, or the interpreter
    /// in its first line, or a link on the way to one of them.
    pub fn out_of_reach(&self, sb: &Sandbox, backend: Option<Backend>, program: &Path) -> Option<String> {
        let (backend, real) = (backend?, program.canonicalize().ok()?);
        // Node looks for what a package needs in every such folder above it, so the outermost one is the one to list.
        let modules = real.ancestors().filter(|dir| dir.ends_with("node_modules")).last();
        if let Some(dir) = modules.filter(|dir| !self.shows(sb, dir) && !self.shows(sb, &real)) {
            return Some(format!(
                "it needs {}, which programs cannot see. Only the user can change this: list that folder, which also \
                 holds the packages it needs, under `sandbox.read` in the global ader.toml (docs/sandbox.md)",
                dir.display()
            ));
        }
        let hidden = self.hidden(sb, backend, program, &[]).or_else(|| {
            let interpreter = interpreter(&real).filter(|path| path.is_absolute() && path.exists())?;
            self.hidden(sb, backend, &interpreter, &[])
        })?;
        Some(format!(
            "it needs {hidden}, which programs cannot see. Only the user can change this: list that, or the \
             directory it is installed in, under `sandbox.read` in the global ader.toml (docs/sandbox.md)"
        ))
    }

    /// For a program that ended with an error: the package cache it could not see, if its output says that
    /// it could not get a dependency. Says no more about the home directory than that this one path exists.
    pub fn missing_cache(&self, sb: &Sandbox, cmd: &str, output: [&[u8]; 2]) -> Option<String> {
        let (_, cache, says) = CACHES.iter().find(|(name, ..)| *name == cmd)?;
        let says =
            |text: &&[u8]| says.iter().any(|part| text.windows(part.len()).any(|w| w == part.as_bytes()));
        output.iter().find(|text| says(text))?;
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
