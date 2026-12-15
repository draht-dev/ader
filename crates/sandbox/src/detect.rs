//! Which backend works on this machine, found by trying it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::thread::set_no_new_privs;

use crate::spec::{Backend, Net, Spec};
use crate::{bwrap, native, seccomp, PROBE, PROBE_OK};

/// What `[sandbox] backend` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    Auto,
    Landlock,
    Bwrap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Available {
    pub backend: Backend,
    pub bwrap: Option<PathBuf>,
}

/// Applies the restrictions the job description asks for, to the calling process.
pub fn confine(spec: &Spec) -> Result<(), String> {
    set_no_new_privs(true).map_err(|e| format!("cannot set no_new_privs: {e}"))?;
    if spec.backend == Backend::Landlock {
        native::restrict(spec)?;
    }
    seccomp::apply(spec.net)
}

/// The probe roles: what the process can do to itself on this machine.
pub fn probe(kind: &str) -> Result<(), String> {
    match kind {
        "landlock" => {
            native::supported()?;
            set_no_new_privs(true).map_err(|e| e.to_string())?;
            seccomp::apply(Net::None)
        }
        "seccomp" => {
            set_no_new_privs(true).map_err(|e| e.to_string())?;
            seccomp::apply(Net::None)
        }
        other => Err(format!("unknown probe `{other}`")),
    }
}

/// Runs `command`; Ok when it exits with 0, else its stderr.
fn succeeds(mut command: Command) -> Result<(), String> {
    let output = command
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", command.get_program().to_string_lossy()))?;
    if output.status.success() && String::from_utf8_lossy(&output.stdout).contains(PROBE_OK) {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    let text = text.trim();
    Err(if text.is_empty() {
        format!(
            "{} is not a sandbox helper (exit status {})",
            command.get_program().to_string_lossy(),
            output.status
        )
    } else {
        text.to_owned()
    })
}

fn landlock_works(helper: &Path) -> Result<(), String> {
    let mut command = Command::new(helper);
    command.arg(PROBE).arg("landlock");
    succeeds(command).map_err(|e| format!("Landlock: {e}"))
}

fn bwrap_works(helper: &Path, bwrap_path: &Path) -> Result<(), String> {
    let spec = Spec {
        backend: Backend::Bwrap,
        bwrap: Some(bwrap_path.to_owned()),
        program: helper.to_owned(),
        argv0: String::new(),
        args: Vec::new(),
        cwd: PathBuf::from("/"),
        env: Vec::new(),
        read: Vec::new(),
        write: Vec::new(),
        net: Net::None,
    };
    let mut command = Command::new(bwrap_path);
    command.args(bwrap::args(&spec, helper, None)).arg(helper).arg(PROBE).arg("seccomp");
    succeeds(command).map_err(|e| format!("bubblewrap ({}): {e}", bwrap_path.display()))
}

/// `bwrap` from the hint, else from `PATH`, else the usual system locations.
fn find_bwrap(hint: Option<&Path>, search_path: &OsString) -> Option<PathBuf> {
    if let Some(path) = hint {
        return path.is_file().then(|| path.to_owned());
    }
    let usual = ["/usr/bin", "/usr/local/bin", "/run/current-system/sw/bin"].map(PathBuf::from);
    std::env::split_paths(search_path).chain(usual).map(|dir| dir.join("bwrap")).find(|p| p.is_file())
}

/// Picks the backend and proves that it works by running it once (a few milliseconds).
/// `helper` is the executable that [`crate::dispatch`] runs in. The error says why each
/// candidate failed.
pub fn detect(
    want: Want,
    helper: &Path,
    bwrap_hint: Option<&Path>,
    search_path: &OsString,
) -> Result<Available, String> {
    let mut reasons = Vec::new();
    if matches!(want, Want::Auto | Want::Landlock) {
        match landlock_works(helper) {
            Ok(()) => return Ok(Available { backend: Backend::Landlock, bwrap: None }),
            Err(e) => reasons.push(e),
        }
    }
    if matches!(want, Want::Auto | Want::Bwrap) {
        match find_bwrap(bwrap_hint, search_path) {
            Some(path) => match bwrap_works(helper, &path) {
                Ok(()) => return Ok(Available { backend: Backend::Bwrap, bwrap: Some(path) }),
                Err(e) => reasons.push(e),
            },
            None => reasons.push("bubblewrap: `bwrap` was not found".into()),
        }
    }
    Err(reasons.join("; "))
}
