//! The bubblewrap command line. The mount table starts empty: only what is listed exists.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::net::HANDOFF_INSIDE;
use crate::spec::{Net, Os, Overlay, Spec};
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
    let reads = read_mounts(spec);
    for path in &reads {
        mount(&mut a, "--ro-bind-try", path);
    }
    let read_only: Vec<PathBuf> = spec.read_only.iter().map(|p| p.to_path()).collect();
    for view in &spec.views {
        let dest = view.dest.to_os_string();
        a.extend(["--overlay-src".into(), dest.clone(), "--overlay-src".into(), view.upper.to_os_string()]);
        a.extend(["--ro-overlay".into(), dest]);
    }
    for path in &spec.write {
        mount(&mut a, "--bind", &path.to_path());
    }
    // A write root inside a read-only path (a directory the global lookup only walks through, with a
    // grant of its own below it) is mounted after the read-only mounts, or they would cover it.
    let below_read_only = |dest: &Path| read_only.iter().any(|p| dest.starts_with(p) && dest != p.as_path());
    for o in spec.overlays.iter().filter(|o| !below_read_only(&o.dest.to_path())) {
        mount_overlay(&mut a, o);
    }
    // Over the overlays: what the policy protects cannot even be changed inside the call.
    for path in &read_only {
        mount(&mut a, "--ro-bind-try", path);
    }
    for o in spec.overlays.iter().filter(|o| below_read_only(&o.dest.to_path())) {
        mount_overlay(&mut a, o);
        // What is protected inside such a root has to cover its overlay again.
        for path in read_only.iter().filter(|p| p.starts_with(o.dest.to_path()) && **p != o.dest.to_path()) {
            mount(&mut a, "--ro-bind-try", path);
        }
    }
    mount(&mut a, "--bind", &spec.scratch.to_path());
    mount(&mut a, "--ro-bind", helper);
    if let Some(file) = spec_file {
        mount(&mut a, "--ro-bind", file);
    }
    if let Net::Proxy { handoff } = &spec.net {
        a.extend(["--ro-bind".into(), handoff.to_os_string(), HANDOFF_INSIDE.into()]);
    }
    for (link, target) in &spec.links {
        let path = link.to_path();
        // One in a mounted directory is there already, and one above a mount is a directory here.
        if !reads.iter().any(|dir| path.starts_with(dir) || dir.starts_with(&path)) {
            a.extend(["--symlink".into(), target.to_os_string(), link.to_os_string()]);
        }
    }
    // Over everything else. Where nothing is mounted there is nothing to hide, and a new name would appear.
    let dests =
        spec.overlays.iter().map(|o| &o.dest).chain(spec.views.iter().map(|v| &v.dest)).chain(&spec.write);
    let shown: Vec<PathBuf> = reads.iter().cloned().chain(dests.map(Os::to_path)).collect();
    for (path, mask) in &spec.hidden {
        let path = path.to_path();
        if shown.iter().any(|dir| path.starts_with(dir)) {
            a.extend(["--ro-bind".into(), mask.to_os_string(), path.into()]);
        }
    }
    // Last: what is not listed is read-only instead of a scratch file system that is lost at exit.
    a.extend(["--remount-ro", "/"].map(OsString::from));
    a.push("--chdir".into());
    a.push(spec.cwd.to_path().into());
    a.push("--".into());
    a
}

/// What is mounted for reading. Nothing inside a directory that is mounted already: it is visible
/// there, and bubblewrap refuses to mount over a link.
fn read_mounts(spec: &Spec) -> Vec<PathBuf> {
    let mut mounts: Vec<PathBuf> = Vec::new();
    for path in SYSTEM_READ.iter().map(PathBuf::from).chain(spec.read.iter().map(|p| p.to_path())) {
        if !mounts.iter().any(|outer| path.starts_with(outer)) {
            mounts.push(path);
        }
    }
    mounts
}

fn mount(a: &mut Vec<OsString>, flag: &str, path: &Path) {
    a.push(flag.into());
    a.push(path.into());
    a.push(path.into());
}

fn mount_overlay(a: &mut Vec<OsString>, overlay: &Overlay) {
    let dest = overlay.dest.to_path();
    a.push("--overlay-src".into());
    a.push(dest.clone().into());
    if let Some(cover) = &overlay.cover {
        a.extend(["--overlay-src".into(), cover.to_os_string()]);
    }
    a.push("--overlay".into());
    a.push(overlay.upper.to_path().into());
    a.push(overlay.work.to_path().into());
    a.push(dest.into());
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::spec::{Backend, View};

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
            links: Vec::new(),
            write: Vec::new(),
            write_dirs: Default::default(),
            overlays: vec![Overlay {
                dest: Os::new("/work/project"),
                cover: None,
                upper: Os::new("/cache/up"),
                work: Os::new("/cache/work"),
            }],
            views: Vec::new(),
            read_only: vec![Os::new("/work/project/.git")],
            hidden: Vec::new(),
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
    fn a_write_root_below_a_read_only_path_is_mounted_after_it() {
        let root = |s: &str| Os::new(s);
        let spec = Spec {
            backend: Backend::Bwrap,
            bwrap: None,
            program: root("/bin/true"),
            argv0: "true".into(),
            args: Vec::new(),
            cwd: root("/p"),
            env: Vec::new(),
            read: vec![root("/p")],
            links: Vec::new(),
            write: Vec::new(),
            write_dirs: Default::default(),
            overlays: ["/p/area", "/p/area/transit/out"]
                .map(|d| Overlay {
                    dest: root(d),
                    cover: None,
                    upper: root(&format!("/c/up{d}")),
                    work: root(&format!("/c/work{d}")),
                })
                .into(),
            views: Vec::new(),
            read_only: vec![root("/p/area/transit")],
            hidden: Vec::new(),
            scratch: root("/c/scratch"),
            net: Net::None,
            landlock_abi_cap: None,
        };
        let a = args(&spec, Path::new("/opt/ader"), None);
        let overlay_at =
            |dest: &str| a.windows(2).position(|w| w[0] == "--overlay-src" && w[1] == dest).unwrap();
        let read_only = position(&a, "--ro-bind-try", "/p/area/transit").unwrap();
        assert!(overlay_at("/p/area") < read_only && read_only < overlay_at("/p/area/transit/out"));
    }

    /// For ader's own Git processes: what the repository's settings are in stays read-only in a folder they write to.
    #[test]
    fn a_folder_written_in_place_is_mounted_before_what_stays_read_only_in_it() {
        let spec = Spec {
            backend: Backend::Bwrap,
            bwrap: None,
            program: Os::new("/bin/true"),
            argv0: "true".into(),
            args: Vec::new(),
            cwd: Os::new("/"),
            env: Vec::new(),
            read: vec![Os::new("/usr/bin")],
            links: Vec::new(),
            write: vec![Os::new("/p/.git")],
            write_dirs: Default::default(),
            overlays: Vec::new(),
            views: vec![View { dest: Os::new("/q/.git"), upper: Os::new("/c/up") }],
            read_only: vec![Os::new("/p/.git/config")],
            hidden: Vec::new(),
            scratch: Os::new("/c/scratch"),
            net: Net::None,
            landlock_abi_cap: None,
        };
        let a = args(&spec, Path::new("/opt/ader"), None);
        let written = position(&a, "--bind", "/p/.git").unwrap();
        assert!(written < position(&a, "--ro-bind-try", "/p/.git/config").unwrap());
        let view = position(&a, "--ro-overlay", "/q/.git").unwrap();
        assert_eq!(a[view - 4..view], ["--overlay-src", "/q/.git", "--overlay-src", "/c/up"]);
    }

    /// bubblewrap ends with an error when something is in the place of a link already.
    #[test]
    fn a_link_is_made_only_where_the_mounts_leave_room_for_it() {
        let link = |from: &str, to: &str| (Os::new(from), Os::new(to));
        let spec = Spec {
            backend: Backend::Bwrap,
            bwrap: None,
            program: Os::new("/bin/true"),
            argv0: "true".into(),
            args: Vec::new(),
            cwd: Os::new("/p"),
            env: Vec::new(),
            read: vec![Os::new("/p"), Os::new("/disk/cargo/registry")],
            links: vec![
                link("/disk/cargo/registry/current", "/versions/v2"),
                link("/home/me/.cargo", "/disk/cargo"),
                // A system directory is mounted below this one.
                link("/run/current-system", "/nix/store/system"),
            ],
            write: Vec::new(),
            write_dirs: Default::default(),
            overlays: Vec::new(),
            views: Vec::new(),
            read_only: Vec::new(),
            hidden: Vec::new(),
            scratch: Os::new("/c/scratch"),
            net: Net::None,
            landlock_abi_cap: None,
        };
        let a = args(&spec, Path::new("/opt/ader"), None);
        let made: Vec<_> = a.windows(3).filter(|w| w[0] == "--symlink").collect();
        assert_eq!(made, [["--symlink", "/disk/cargo", "/home/me/.cargo"]]);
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
