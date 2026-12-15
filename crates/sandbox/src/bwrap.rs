//! The bubblewrap command line. The mount table starts empty: only what is listed exists.

use std::ffi::OsString;
use std::path::Path;

use crate::spec::Spec;
use crate::SYSTEM_READ;

/// Arguments for bwrap up to and including `--`; `inner` follows. Paths are mounted at their
/// own location, so the program sees the same paths as the caller.
pub fn args(spec: &Spec, helper: &Path, spec_file: Option<&Path>) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(OsString::from));
    // The new PID namespace ends every process in it when its first process ends: nothing
    // outlives the call. `--new-session` keeps the program from the terminal.
    push(&[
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
    ]);
    let mut mount = |flag: &str, path: &Path| {
        a.push(flag.into());
        a.push(path.into());
        a.push(path.into());
    };
    for path in SYSTEM_READ.iter().map(Path::new).chain(spec.read.iter().map(|p| p.as_path())) {
        mount("--ro-bind-try", path);
    }
    // After the read-only mounts, so a writable path inside a read-only one stays writable.
    for path in &spec.write {
        mount("--bind", path);
    }
    mount("--ro-bind", helper);
    if let Some(file) = spec_file {
        mount("--ro-bind", file);
    }
    // Last: what is not listed is read-only instead of a scratch file system that is lost at exit.
    a.extend(["--remount-ro", "/"].map(OsString::from));
    a.push("--chdir".into());
    a.push(spec.cwd.clone().into());
    a.push("--".into());
    a
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::spec::{Backend, Net};

    fn position(args: &[OsString], flag: &str, path: &str) -> Option<usize> {
        args.windows(2).position(|w| w[0] == flag && w[1] == path)
    }

    #[test]
    fn mounts_are_ordered_so_that_later_ones_win() {
        let spec = Spec {
            backend: Backend::Bwrap,
            bwrap: None,
            program: "/bin/true".into(),
            argv0: "true".into(),
            args: Vec::new(),
            cwd: PathBuf::from("/work/project"),
            env: Vec::new(),
            read: vec!["/work/project".into()],
            write: vec!["/work/project/src".into()],
            net: Net::None,
        };
        let a = args(&spec, Path::new("/opt/ader"), Some(Path::new("/work/project/.ader/job.json")));
        let at =
            |flag, path| position(&a, flag, path).unwrap_or_else(|| panic!("{flag} {path} missing in {a:?}"));
        // /tmp first, so that a project below /tmp is mounted onto it; read-only before writable.
        assert!(at("--tmpfs", "/tmp") < at("--ro-bind-try", "/work/project"));
        assert!(at("--ro-bind-try", "/work/project") < at("--bind", "/work/project/src"));
        assert!(a.iter().any(|x| x == "--unshare-net") && a.iter().any(|x| x == "--unshare-pid"));
        assert_eq!(a.last().unwrap(), "--");
        let remount = a.iter().position(|x| x == "--remount-ro").unwrap();
        assert!(remount > at("--bind", "/work/project/src"));
    }
}
