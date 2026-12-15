//! What `exec` hands to the OS sandbox ([`ader_sandbox`]): which paths the program may read and
//! write, its environment, and the process that runs it. The rules come from the same
//! `[allow]` lists and protected-path rules that `tools.fs.*` uses.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use ader_config::SandboxBackend;
use ader_engine::HostError;
use ader_hooks::{TaskSpills, Violation, ViolationKind};
use ader_sandbox::{Available, Net, Spec, Want, SUPERVISE};

use crate::gitconfig::{self, GitPaths};
use crate::paths::Sandbox;

/// Directory levels below a write root that are searched for protected entries. Deeper
/// directories are granted whole.
const SCAN_DEPTH: usize = 3;
/// Directory entries one search looks at, as a bound on the cost of a call.
const SCAN_ENTRIES: usize = 200_000;
/// Environment variables of ader that the program may inherit. Nothing else is: not `PATH`
/// (rebuilt below), not `HOME`, and no name that could hold a secret.
const INHERITED_ENV: &[&str] = &["LANG", "LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LC_COLLATE", "LC_TIME", "TZ"];

/// How `exec` confines programs, and the one-time check that the chosen way works.
#[derive(Debug)]
pub struct SandboxRuntime {
    want: Option<Want>,
    helper: PathBuf,
    bwrap: Option<PathBuf>,
    search_path: OsString,
    /// Absolute `PATH` entries outside the project, for the program's `PATH`.
    path_dirs: Vec<PathBuf>,
    detected: OnceLock<Result<Available, String>>,
    seq: AtomicU64,
}

impl SandboxRuntime {
    pub fn new(
        backend: SandboxBackend,
        helper: PathBuf,
        search_path: OsString,
        path_dirs: Vec<PathBuf>,
    ) -> Self {
        let want = match backend {
            SandboxBackend::Auto => Some(Want::Auto),
            SandboxBackend::Landlock => Some(Want::Landlock),
            SandboxBackend::Bwrap => Some(Want::Bwrap),
            SandboxBackend::Off => None,
        };
        Self {
            want,
            helper,
            bwrap: None,
            search_path,
            path_dirs,
            detected: OnceLock::new(),
            seq: AtomicU64::new(0),
        }
    }

    pub fn set_helper(&mut self, helper: PathBuf) {
        self.helper = helper;
    }

    pub fn set_bwrap(&mut self, bwrap: PathBuf) {
        self.bwrap = Some(bwrap);
    }

    pub fn is_off(&self) -> bool {
        self.want.is_none()
    }

    /// The backend to use, `None` when the sandbox is switched off. The check runs once; if no
    /// backend works the answer is a violation, so `exec` fails closed.
    pub fn backend(&self) -> Result<Option<&Available>, Violation> {
        let Some(want) = self.want else { return Ok(None) };
        let found = self.detected.get_or_init(|| {
            ader_sandbox::detect(want, &self.helper, self.bwrap.as_deref(), &self.search_path)
        });
        match found {
            Ok(available) => Ok(Some(available)),
            Err(reason) => Err(Violation {
                kind: ViolationKind::Policy,
                rule: "sandbox".into(),
                limit: None,
                used: None,
                message: format!("exec is refused: no OS sandbox works on this machine ({reason})"),
                hint: "Programs run only inside an OS sandbox. Use Linux 6.2 or newer with Landlock, or install \
                       bubblewrap with unprivileged user namespaces. Only the user can change this: \
                       `[sandbox] backend = \"off\"` in ader.toml runs programs without confinement."
                    .into(),
            }),
        }
    }

    /// Writes the job description and creates the scratch directory. Both disappear with the
    /// returned [`Job`].
    pub fn prepare(
        &self,
        sb: &Sandbox,
        files: &TaskSpills,
        available: &Available,
        run: &Run<'_>,
    ) -> Result<Job, HostError> {
        let fail = |what: &str, e: &dyn std::fmt::Display| {
            HostError::new(format!("exec: cannot prepare the sandbox ({what}: {e})"))
        };
        let dir = files.path().map_err(|e| fail("task directory", &e))?;
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let scratch = dir.join(format!("scratch-{n}"));
        DirBuilder::new().mode(0o700).create(&scratch).map_err(|e| fail("scratch directory", &e))?;
        let spec_file = dir.join(format!("job-{n}.json"));
        let mut job = Job { spec_file, scratch, command: None };

        let mut read = sb.read_roots().to_vec();
        read.extend(self.path_dirs.iter().cloned());
        let mut write = writable(sb, sb.write_roots());
        write.push(job.scratch.clone());
        let spec = Spec {
            backend: available.backend,
            bwrap: available.bwrap.clone(),
            program: run.program.to_owned(),
            argv0: run.argv0.to_owned(),
            args: run.args.to_vec(),
            cwd: run.cwd.to_owned(),
            env: self.environment(&job.scratch),
            read,
            write,
            net: Net::None,
        };
        let text = serde_json::to_vec(&spec).map_err(|e| fail("job description", &e))?;
        let mut file = open_new(&job.spec_file).map_err(|e| fail("job description", &e))?;
        file.write_all(&text).map_err(|e| fail("job description", &e))?;
        drop(file);

        let mut command = Command::new(&self.helper);
        command.arg(SUPERVISE).arg(&job.spec_file).env_clear();
        job.command = Some(command);
        Ok(job)
    }

    fn environment(&self, scratch: &Path) -> Vec<(String, String)> {
        let mut env = Vec::new();
        let path = std::env::join_paths(&self.path_dirs).ok().and_then(|p| p.into_string().ok());
        env.extend(path.map(|p| ("PATH".to_owned(), p)));
        let scratch = scratch.to_string_lossy().into_owned();
        // Writable and private to the call; `~/.gitconfig` and other dot files are not seen.
        env.push(("HOME".into(), scratch.clone()));
        env.push(("TMPDIR".into(), scratch));
        env.push(("TERM".into(), "dumb".into()));
        for name in INHERITED_ENV {
            if let Some(value) = std::env::var_os(name).and_then(|v| v.into_string().ok()) {
                env.push(((*name).to_owned(), value));
            }
        }
        env
    }
}

/// The program of one call.
pub struct Run<'a> {
    pub program: &'a Path,
    pub argv0: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
}

/// The files of one sandboxed call, removed when it is dropped. Take [`Job::command`] to run it.
pub struct Job {
    spec_file: PathBuf,
    scratch: PathBuf,
    command: Option<Command>,
}

impl Job {
    pub fn command(&mut self) -> Command {
        self.command.take().unwrap_or_else(|| Command::new("false"))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.spec_file);
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

fn open_new(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// Whether a program that exited with `code` and wrote `stderr` did not run at all because the
/// sandbox could not be set up.
pub fn setup_failure(code: Option<i32>, stderr: &[u8]) -> Option<String> {
    let marker = ader_sandbox::SETUP_FAILED.as_bytes();
    if code != Some(i32::from(ader_sandbox::SETUP_EXIT)) || !stderr.starts_with(marker) {
        return None;
    }
    let text = String::from_utf8_lossy(stderr);
    Some(
        text.lines()
            .next()
            .unwrap_or_default()
            .trim_start_matches(ader_sandbox::SETUP_FAILED)
            .trim()
            .to_owned(),
    )
}

/// Names at any depth that are never writable for a program, as for a script (`is_protected`
/// in `paths.rs`).
fn protected_name(name: &OsStr) -> bool {
    [".git", ".ader", "ader.toml", "commondir", "gitdir", "HEAD"].iter().any(|p| name.eq_ignore_ascii_case(p))
}

/// Landlock and a mount namespace both grant a directory with everything below it, so a
/// protected entry inside a writable directory can only be kept out by not granting that
/// directory: its children are granted one by one instead. The result is the minimal list of
/// paths that together cover the write roots minus the protected paths.
///
/// Consequences, the same in both backends: a program cannot create, rename or remove entries
/// directly in a directory that holds a protected one (the project root, `src/` with a nested
/// `.git`); it can change everything below the unprotected entries. Protected entries are
/// searched [`SCAN_DEPTH`] levels down; below that, and in a directory that has no protected
/// entry yet, a program can create one (a nested `.git`).
pub fn writable(sb: &Sandbox, roots: &[PathBuf]) -> Vec<PathBuf> {
    let env = |name: &str| std::env::var_os(name);
    let mut walk = Walk {
        sb,
        git: gitconfig::collect_for(sb, &sb.root().join(".ader-scan"), &env),
        budget: SCAN_ENTRIES,
    };
    let mut grants = Vec::new();
    for root in roots {
        let covers_project = sb.root().starts_with(root);
        if !covers_project && sb.is_protected(root) {
            continue;
        }
        grants.extend(walk.split(root, 0, covers_project));
    }
    grants.sort();
    grants.dedup();
    grants
}

struct Walk<'a> {
    sb: &'a Sandbox,
    git: GitPaths,
    budget: usize,
}

impl Walk<'_> {
    fn inside_git(&self, path: &Path) -> bool {
        self.git.dirs.iter().any(|d| path.starts_with(d)) || self.git.files.iter().any(|f| path == f)
    }

    fn holds_git(&self, dir: &Path) -> bool {
        let below = |p: &PathBuf| p.starts_with(dir) && p != dir;
        self.git.dirs.iter().any(below) || self.git.files.iter().any(below)
    }

    /// The paths to grant for `dir`: `[dir]` when nothing in it is protected. `must_split` keeps
    /// the project root itself from being granted: a program could create `ader.toml` or `.git`
    /// there.
    fn split(&mut self, dir: &Path, depth: usize, must_split: bool) -> Vec<PathBuf> {
        let Ok(meta) = fs::symlink_metadata(dir) else { return Vec::new() };
        if !meta.is_dir() {
            return if protected_name(dir.file_name().unwrap_or_default()) || meta.file_type().is_symlink() {
                Vec::new()
            } else {
                vec![dir.to_owned()]
            };
        }
        if depth > SCAN_DEPTH || self.budget == 0 {
            return if must_split { Vec::new() } else { vec![dir.to_owned()] };
        }
        let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
        let entries: Vec<_> = entries.flatten().collect();
        self.budget = self.budget.saturating_sub(entries.len() + 1);
        // A directory with an entry named HEAD is treated like `.git`: nothing at or below it.
        if entries.iter().any(|e| e.file_name().eq_ignore_ascii_case("HEAD")) {
            return Vec::new();
        }
        if entries.iter().any(|e| e.file_name() == ".git") {
            let found = gitconfig::collect_for(self.sb, &dir.join(".ader-scan"), &|n| std::env::var_os(n));
            self.git.dirs.extend(found.dirs);
            self.git.files.extend(found.files);
        }

        let mut whole = !must_split;
        let mut parts = Vec::new();
        for entry in entries {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                whole = false;
                continue;
            };
            if protected_name(&entry.file_name()) || self.inside_git(&path) {
                whole = false;
            } else if kind.is_dir() {
                let sub = self.split(&path, depth + 1, false);
                if sub.len() == 1 && sub[0] == path {
                    parts.push(path);
                } else {
                    whole = false;
                    parts.extend(sub);
                }
            } else if kind.is_file() {
                parts.push(path);
            }
            // A symlink is not granted: what it points to is decided by its own target's rules.
        }
        if self.holds_git(dir) {
            whole = false;
        }
        if whole {
            vec![dir.to_owned()]
        } else {
            parts
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ader_config::Allow;

    fn allow(write: &[&str]) -> Allow {
        Allow { read: vec![".".into()], write: write.iter().map(|s| (*s).to_owned()).collect(), exec: vec![] }
    }

    #[test]
    fn the_project_root_is_split_around_protected_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in [".git", ".ader", "src/deep", "target"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("ader.toml"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();
        let sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        let grants = writable(&sb, sb.write_roots());
        assert_eq!(grants, [root.join("README.md"), root.join("src"), root.join("target")]);
    }

    #[test]
    fn a_nested_repository_and_a_head_file_are_kept_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["vendor/lib/.git", "vendor/other", "bare"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("vendor/lib/a.c"), "").unwrap();
        fs::write(root.join("bare/HEAD"), "").unwrap();
        let sb = Sandbox::new(&root, &allow(&["vendor", "bare"])).unwrap();
        let grants = writable(&sb, sb.write_roots());
        assert_eq!(grants, [root.join("vendor/lib/a.c"), root.join("vendor/other")]);
    }
}
