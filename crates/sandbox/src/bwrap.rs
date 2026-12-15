//! The bubblewrap command line. The mount table starts empty: only what is listed exists.

use std::ffi::OsString;
use std::path::Path;

use crate::spec::Spec;
use crate::SYSTEM_READ;

/// Arguments for bwrap up to and including `--`; `inner` follows. Paths are mounted at their
/// own location, so the program sees the same paths as the caller. Every write root is an
/// overlay: the program's changes land in the overlay's upper directory, never in the project.
pub fn args(spec: &Spec, helper: &Path, spec_file: Option<&Path>) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    // The new PID namespace ends every process in it when its first process ends: nothing
    // outlives the call. `--new-session` keeps the program from the terminal.
    a.extend(
        [
            "--unshare-user",
            "--unshare-pid",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            // First: a project below /tmp is mounted on top of it afterwards.
            "--tmpfs",
            "/tmp",
        ]
        .map(OsString::from),
    );
    let mut mount = |flag: &str, path: &Path| {
        a.push(flag.into());
        a.push(path.into());
        a.push(path.into());
    };
    for path in
        SYSTEM_READ.iter().map(Path::new).map(Path::to_path_buf).chain(spec.read.iter().map(|p| p.to_path()))
    {
        mount("--ro-bind-try", &path);
    }
    for overlay in &spec.overlays {
        let dest = overlay.dest.to_path();
        a.push("--overlay-src".into());
        a.push(dest.clone().into());
        a.push("--overlay".into());
        a.push(overlay.upper.to_path().into());
        a.push(overlay.work.to_path().into());
        a.push(dest.into());
    }
    let mut mount = |flag: &str, path: &Path| {
        a.push(flag.into());
        a.push(path.into());
        a.push(path.into());
    };
    // Over the overlays: what the policy protects cannot even be changed inside the call.
    for path in &spec.read_only {
        mount("--ro-bind-try", &path.to_path());
    }
    mount("--bind", &spec.scratch.to_path());
    mount("--ro-bind", helper);
    if let Some(file) = spec_file {
        mount("--ro-bind", file);
    }
    // Last: what is not listed is read-only instead of a scratch file system that is lost at exit.
    a.extend(["--remount-ro", "/"].map(OsString::from));
    a.push("--chdir".into());
    a.push(spec.cwd.to_path().into());
    a.push("--".into());
    a
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::spec::{Backend, Net, Os, Overlay};

    fn position(args: &[OsString], flag: &str, path: &str) -> Option<usize> {
        args.windows(2).position(|w| w[0] == flag && w[1] == path)
    }

    #[test]
    fn mounts_are_ordered_so_that_later_ones_win() {
        let spec = Spec {
            backend: Backend::Bwrap,
            bwrap: None,
            program: Os::new("/bin/true"),
            argv0: "true".into(),
            args: Vec::new(),
            cwd: Os::new("/work/project"),
            env: Vec::new(),
            read: vec![Os::new("/work/project")],
            write: Vec::new(),
            overlays: vec![Overlay {
                dest: Os::new("/work/project"),
                upper: Os::new("/cache/up"),
                work: Os::new("/cache/work"),
            }],
            read_only: vec![Os::new("/work/project/.git")],
            scratch: Os::new("/cache/scratch"),
            net: Net::None,
            landlock_abi_cap: None,
        };
        let a = args(&spec, Path::new("/opt/ader"), Some(&PathBuf::from("/cache/job.json")));
        let at =
            |flag, path| position(&a, flag, path).unwrap_or_else(|| panic!("{flag} {path} missing in {a:?}"));
        assert!(at("--tmpfs", "/tmp") < at("--ro-bind-try", "/work/project"));
        let overlay = a.iter().position(|x| x == "--overlay").unwrap();
        assert!(at("--ro-bind-try", "/work/project") < overlay);
        assert!(overlay < at("--ro-bind-try", "/work/project/.git"));
        assert!(a.iter().any(|x| x == "--unshare-net") && a.iter().any(|x| x == "--unshare-pid"));
        assert_eq!(a.last().unwrap(), "--");
        let remount = a.iter().position(|x| x == "--remount-ro").unwrap();
        assert!(remount > at("--bind", "/cache/scratch"));
    }

    #[test]
    fn non_utf8_names_survive_the_job_file() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let raw = std::ffi::OsStr::from_bytes(b"/p/name-\xff");
        let json = serde_json::to_string(&Os::new(raw)).unwrap();
        let back: Os = serde_json::from_str(&json).unwrap();
        assert_eq!(back.to_os_string().into_vec(), b"/p/name-\xff");
    }
}
