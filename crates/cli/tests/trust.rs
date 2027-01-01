//! `ader trust` with the real binary: what it shows, when it asks and what it writes.

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use tempfile::TempDir;

struct Machine {
    dir: TempDir,
}

impl Machine {
    fn new(project: &str) -> Self {
        let m = Self { dir: TempDir::new().unwrap() };
        fs::create_dir(m.at("app")).unwrap();
        fs::write(m.at("app/ader.toml"), project).unwrap();
        m
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn ader(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ader"));
        command.current_dir(self.at("app")).env_clear().env("HOME", self.at("home")).args(args);
        command.stdin(Stdio::null());
        command
    }

    fn settings(&self) -> Option<String> {
        fs::read_to_string(self.at("home/.config/ader/ader.toml")).ok()
    }
}

fn said(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

const EXEC: &str = "[allow]\nexec = [\"cargo\", \"git\"]\n";

#[test]
fn a_project_with_programs_starts_after_the_user_allowed_them() {
    let m = Machine::new(EXEC);
    let start = || {
        let out = m.ader(&["-p", "x"]).output().unwrap();
        (out.status.code(), said(&out))
    };
    let (code, text) = start();
    assert!(
        code == Some(2) && text.contains("ader.toml:2: allow.exec") && text.contains("`ader trust`"),
        "{text}"
    );
    // Nobody is there to answer.
    let out = m.ader(&["trust"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    for part in ["start programs: \"cargo\", \"git\"", "allow.exec = [\"cargo\", \"git\"]", "--yes"] {
        assert!(said(&out).contains(part), "{part}: {}", said(&out));
    }
    assert_eq!(m.settings(), None);

    let out = m.ader(&["trust", "--yes"]).output().unwrap();
    assert!(out.status.success() && m.settings().unwrap().contains("[project."), "{}", said(&out));
    // Now only the key is missing.
    let (code, text) = start();
    assert!(code == Some(1) && !text.contains("allow.exec"), "{text}");
    let out = m.ader(&["trust"]).output().unwrap();
    assert!(out.status.success() && said(&out).contains("asks for nothing"), "{}", said(&out));
}

#[test]
fn on_a_terminal_it_asks_and_only_a_yes_counts() {
    for (answer, allowed) in [("y\n", true), ("YES\n", true), ("\n", false), ("n\n", false), ("yep\n", false)]
    {
        let m = Machine::new(EXEC);
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let slave: OwnedFd =
            File::options().read(true).write(true).open(name.to_str().unwrap()).unwrap().into();
        // The terminal keeps it until somebody reads.
        File::from(master.try_clone().unwrap()).write_all(answer.as_bytes()).unwrap();
        let out = m.ader(&["trust"]).stdin(Stdio::from(slave)).output().unwrap();
        assert!(said(&out).contains("Allow this? [y/N]"), "{}", said(&out));
        assert_eq!(
            (out.status.success(), m.settings().is_some()),
            (allowed, allowed),
            "{answer:?}: {}",
            said(&out)
        );
    }
}

/// The names come from a stranger: none may pass for a line of ader's own, and what it means is said.
#[test]
fn what_a_project_asks_for_is_shown_as_it_is() {
    let m = Machine::new("[allow]\nexec = [\"a\\u001b[2K\"]\n[sandbox]\nbackend = \"off\"\n");
    let text = said(&m.ader(&["trust"]).output().unwrap());
    assert!(text.contains("WITHOUT the sandbox"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
}

#[test]
fn it_takes_a_folder_and_no_other_arguments() {
    let m = Machine::new(EXEC);
    let app = m.at("app");
    let mut elsewhere = m.ader(&["trust", "-C", app.to_str().unwrap(), "--yes"]);
    assert!(elsewhere.current_dir(m.dir.path()).output().unwrap().status.success());
    for args in [&["trust", "-p", "x"][..], &["trust", "app"], &["trust", "-C", "/nonexistent"], &["--yes"]] {
        assert_eq!(m.ader(args).output().unwrap().status.code(), Some(2), "{args:?}");
    }
}
