//! Which backend works on this machine, found by trying it, and which `bwrap` may be used.

use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::process::getuid;
use rustix::thread::set_no_new_privs;

use crate::seccomp::UnixSockets;
use crate::spec::{Backend, Net, Os, Overlay, Spec};
use crate::{bwrap, native, seccomp, PROBE, PROBE_OK};

/// System locations of `bwrap`; `PATH` is not searched, because a project can influence it.
/// A packager can add one with `ADER_BWRAP_PATH` at build time (the Nix store path, say).
const BWRAP_LOCATIONS: &[&str] = &[
    "/usr/bin/bwrap",
    "/usr/local/bin/bwrap",
    "/run/current-system/sw/bin/bwrap",
    "/nix/var/nix/profiles/default/bin/bwrap",
];

/// Applies the restrictions the job description asks for, to the calling process.
pub fn confine(spec: &Spec) -> Result<(), String> {
    set_no_new_privs(true).map_err(|e| format!("cannot set no_new_privs: {e}"))?;
    let unix = if spec.backend == Backend::Landlock {
        if spec.net != Net::None {
            return Err("Landlock cannot limit the hosts a program connects to".into());
        }
        native::unix_sockets(native::restrict(spec)?)
    } else {
        // Inside bubblewrap only what is mounted can be reached.
        UnixSockets::Allowed
    };
    // Bubblewrap gives every program a network of its own.
    seccomp::apply(spec.backend == Backend::Bwrap, unix)
}

/// The probe roles: what the process can do to itself on this machine.
pub fn probe(kind: &str) -> Result<(), String> {
    match kind {
        "landlock" => {
            native::supported()?;
            set_no_new_privs(true).map_err(|e| e.to_string())?;
            seccomp::apply(false, UnixSockets::Allowed)
        }
        // Inside bubblewrap.
        "seccomp" => {
            set_no_new_privs(true).map_err(|e| e.to_string())?;
            seccomp::apply(true, UnixSockets::Allowed)
        }
        other => Err(format!("unknown probe `{other}`")),
    }
}

/// Runs `command`; Ok when it exits with 0 and prints the probe marker, else its stderr.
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

/// Whether the native backend works: the helper starts, the kernel enforces Landlock ABI 3 and
/// seccomp accepts the filters.
pub fn detect_landlock(helper: &Path) -> Result<(), String> {
    let mut command = Command::new(helper);
    command.arg(PROBE).arg("landlock");
    succeeds(command).map_err(|e| format!("Landlock: {e}"))
}

/// Whether bubblewrap works here with overlays: runs it once with an overlay of a scratch
/// directory (so user namespaces, overlayfs in a user namespace and the helper inside are all
/// proved). `stage_root` is where the overlay's upper and work directories go.
pub fn detect_bwrap(helper: &Path, bwrap_path: &Path, stage_root: &Path) -> Result<(), String> {
    let why = |e: String| format!("bubblewrap ({}): {e}", bwrap_path.display());
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let base = stage_root.join(format!("probe-{}-{nanos}", std::process::id()));
    let make = |name: &str| -> Result<PathBuf, String> {
        let path = base.join(name);
        fs::create_dir_all(&path).map_err(|e| why(format!("cannot create {}: {e}", path.display())))?;
        Ok(path)
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)
        .map_err(|e| why(format!("cannot create {}: {e}", base.display())))?;
    let result = (|| {
        let (lower, upper, work, scratch) = (make("lower")?, make("upper")?, make("work")?, make("scratch")?);
        let spec = Spec {
            backend: Backend::Bwrap,
            bwrap: Some(Os::new(bwrap_path)),
            program: Os::new(helper),
            argv0: String::new(),
            args: Vec::new(),
            cwd: Os::new("/"),
            env: Vec::new(),
            read: Vec::new(),
            links: Vec::new(),
            write: Vec::new(),
            write_dirs: Default::default(),
            overlays: vec![Overlay {
                dest: Os::new(&lower),
                cover: None,
                upper: Os::new(&upper),
                work: Os::new(&work),
            }],
            views: Vec::new(),
            read_only: Vec::new(),
            hidden: Vec::new(),
            scratch: Os::new(&scratch),
            net: Net::None,
            landlock_abi_cap: None,
        };
        let mut command = Command::new(bwrap_path);
        command.args(bwrap::args(&spec, helper, None)).arg(helper).arg(PROBE).arg("seccomp");
        succeeds(command).map_err(why)
    })();
    // overlayfs leaves its inner work directory unreadable, which blocks `remove_dir_all`.
    let _ = fs::set_permissions(base.join("work/work"), fs::Permissions::from_mode(0o700));
    let _ = fs::remove_dir_all(&base);
    result
}

/// Whether a directory on the way to `bwrap` can be trusted: owned by root or by the user and
/// not writable by others (a sticky directory owned by root, like the Nix store, is fine).
fn trusted_dir(dir: &Path) -> Result<(), String> {
    let meta = fs::metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let me = getuid().as_raw();
    if meta.uid() != 0 && meta.uid() != me {
        return Err(format!("{} belongs to another user", dir.display()));
    }
    let mode = meta.permissions().mode();
    let sticky_root = mode & 0o1000 != 0 && meta.uid() == 0;
    if mode & 0o022 != 0 && !sticky_root {
        return Err(format!("{} is writable by others", dir.display()));
    }
    Ok(())
}

/// Checks that `path` is a `bwrap` that may be run: absolute, outside the project, a regular
/// executable owned by root or the user, not writable by others, in directories like that, and
/// not setuid or setgid (a privileged `bwrap` has its own idea of what is allowed; it is
/// refused rather than trusted). Returns the canonical path.
pub fn validate_bwrap(path: &Path, project_root: &Path) -> Result<PathBuf, String> {
    let bad = |what: &str| format!("{}: {what}", path.display());
    if !path.is_absolute() {
        return Err(bad("not an absolute path"));
    }
    let real = fs::canonicalize(path).map_err(|e| bad(&e.to_string()))?;
    let root = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_owned());
    if real.starts_with(&root) || path.starts_with(&root) {
        return Err(bad("inside the project"));
    }
    let meta = fs::metadata(&real).map_err(|e| bad(&e.to_string()))?;
    let mode = meta.permissions().mode();
    if !meta.is_file() || mode & 0o111 == 0 {
        return Err(bad("not an executable file"));
    }
    if mode & 0o6000 != 0 {
        return Err(bad("setuid or setgid bubblewrap is refused"));
    }
    if (meta.uid() != 0 && meta.uid() != getuid().as_raw()) || mode & 0o022 != 0 {
        return Err(bad("not owned by root or the user, or writable by others"));
    }
    for dir in path.ancestors().skip(1).chain(real.ancestors().skip(1)) {
        trusted_dir(dir).map_err(|e| bad(&e))?;
    }
    Ok(real)
}

/// The `bwrap` to use: the configured path, else the first usable system location. Never from
/// `PATH`. The error lists why each candidate was refused.
pub fn find_bwrap(configured: Option<&Path>, project_root: &Path) -> Result<PathBuf, String> {
    if let Some(path) = configured {
        return validate_bwrap(path, project_root);
    }
    let built_in = option_env!("ADER_BWRAP_PATH");
    let mut reasons = Vec::new();
    for candidate in BWRAP_LOCATIONS.iter().copied().chain(built_in) {
        if !Path::new(candidate).exists() {
            continue;
        }
        match validate_bwrap(Path::new(candidate), project_root) {
            Ok(path) => return Ok(path),
            Err(e) => reasons.push(e),
        }
    }
    if reasons.is_empty() {
        reasons.push(format!("`bwrap` is not in {}", BWRAP_LOCATIONS.join(", ")));
    }
    Err(format!("bubblewrap: {}", reasons.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn program(dir: &Path, name: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn a_plain_executable_outside_the_project_is_accepted() {
        let (project, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = program(other.path(), "bwrap", 0o755);
        assert_eq!(validate_bwrap(&path, project.path()).unwrap(), fs::canonicalize(&path).unwrap());
    }

    #[test]
    fn a_relative_path_is_refused() {
        let project = tempfile::tempdir().unwrap();
        assert!(validate_bwrap(Path::new("bwrap"), project.path()).unwrap_err().contains("absolute"));
    }

    #[test]
    fn a_program_in_the_project_or_a_link_into_it_is_refused() {
        let (project, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let inside = program(project.path(), "bwrap", 0o755);
        assert!(validate_bwrap(&inside, project.path()).unwrap_err().contains("inside the project"));
        let link = other.path().join("bwrap");
        symlink(&inside, &link).unwrap();
        assert!(validate_bwrap(&link, project.path()).unwrap_err().contains("inside the project"));
    }

    #[test]
    fn setuid_and_writable_programs_are_refused() {
        let (project, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let setuid = program(other.path(), "suid", 0o4755);
        assert!(validate_bwrap(&setuid, project.path()).unwrap_err().contains("setuid"));
        let shared = program(other.path(), "shared", 0o775);
        assert!(validate_bwrap(&shared, project.path()).unwrap_err().contains("writable by others"));
        let data = program(other.path(), "data", 0o644);
        assert!(validate_bwrap(&data, project.path()).unwrap_err().contains("executable"));
    }

    #[test]
    fn a_program_in_a_directory_others_can_write_is_refused() {
        let (project, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = program(other.path(), "bwrap", 0o755);
        fs::set_permissions(other.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_bwrap(&path, project.path()).unwrap_err().contains("writable by others"));
    }
}
