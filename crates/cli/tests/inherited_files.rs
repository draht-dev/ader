//! Start the real CLI with extra descriptors, as a shell or a CI runner might.

#![cfg(target_os = "linux")]

mod common;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use common::{task, HELPER};
use rustix::fs::{flock, FlockOperation};
use rustix::io::{fcntl_dupfd_cloexec, fcntl_setfd, FdFlags};
use rustix::pipe::{pipe_with, PipeFlags};

// Only this test executable changes inheritance. Serialize its child launches until the
// extra descriptors are closed so one test cannot hold another test's pipe open.
static LAUNCH: Mutex<()> = Mutex::new(());

fn inherit(fd: impl AsFd) -> OwnedFd {
    let copy = fcntl_dupfd_cloexec(fd, 146).unwrap();
    fcntl_setfd(&copy, FdFlags::empty()).unwrap();
    copy
}

fn program(backend: &str, handover: bool) {
    let _launch = LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
    let problem = match backend {
        "landlock" => common::landlock_problem(),
        "bwrap" => common::bwrap_problem(),
        _ => None,
    };
    if let Some(why) = problem {
        eprintln!("SKIPPED {backend}: {why}");
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let global = tempfile::tempdir().unwrap();
    fs::write(project.path().join("ader.toml"), "[allow]\nexec = ['bash']\n").unwrap();
    let bwrap = common::bwrap_path().map_or(String::new(), |p| format!("bwrap_path = {p:?}\n"));
    let config = global.path().join("ader.toml");
    fs::write(&config, format!("[sandbox]\nbackend = '{backend}'\n{bwrap}")).unwrap();
    let file = inherit(File::open(config).unwrap());
    let dir = inherit(File::open(global.path()).unwrap());
    let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).unwrap();
    let pipe = inherit(reader);
    if handover {
        File::from(writer).write_all(b"ANTHROPIC_API_KEY=dummy-key-for-this-test\0").unwrap();
    }
    // Test the numbers without reading anything or relying on /proc inside the sandbox.
    let numbers = if handover {
        pipe.as_raw_fd().to_string()
    } else {
        format!("{} {} {}", file.as_raw_fd(), dir.as_raw_fd(), pipe.as_raw_fd())
    };
    let script = format!(
        r#"const r = await tools.exec({{cmd: 'bash', args: ['-c',
            'for n in {numbers}; do (: <&"$n") 2>/dev/null && echo "$n"; done; echo done']}});
           if (r.code !== 0 || r.stdout !== 'done\n') throw Error(JSON.stringify(r));"#
    );
    let out = task::run(project.path(), global.path(), &[&script], |cmd| {
        cmd.env("HOME", global.path());
        if handover {
            cmd.env_remove("ANTHROPIC_API_KEY").env("ADER_CREDENTIALS_FD", &numbers);
        }
    });
    assert!(out.status.success(), "{out:?}");
    let scripts = task::events(&out, "script_end");
    assert_eq!(scripts.len(), 1, "{out:?}");
    assert_eq!(scripts[0]["ok"], true, "{scripts:?}");
}

#[test]
fn off() {
    program("off", false);
}

#[test]
fn landlock() {
    program("landlock", false);
}

#[test]
fn bubblewrap() {
    program("bwrap", false);
}

#[test]
fn the_handover_pipe_is_closed_even_when_the_sandbox_is_off() {
    program("off", true);
}

/// A server is started like any other program: it holds none of them, and the user hears that it runs under Landlock.
#[test]
fn a_server_program_under_landlock_in_place_of_bubblewrap() {
    let _launch = LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(why) = common::landlock_problem() {
        eprintln!("SKIPPED landlock: {why}");
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let global = tempfile::tempdir().unwrap();
    let config = "[sandbox]\nbwrap_path = '/nonexistent/bwrap'\n[mcp.demo]\ncommand = ['bash', 'look.sh']\n";
    fs::write(global.path().join("ader.toml"), config).unwrap();
    let file = inherit(File::open(global.path()).unwrap());
    let look = format!("(: <&{}) 2>/dev/null && echo open >&2\necho looked >&2\n", file.as_raw_fd());
    fs::write(project.path().join("look.sh"), look).unwrap();
    // It ends without an answer, and the error shows what it wrote.
    let script = "const said = await tools.demo.x({}).then(String, e => e.message);
                  if (!said.includes('looked') || said.includes('open')) throw Error(said);";
    let out = task::run(project.path(), global.path(), &[script], |_| {});
    assert_eq!(task::events(&out, "script_end")[0]["ok"], true, "{out:?}");
    let warnings = task::events(&out, "warning");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0]["message"].as_str().unwrap().contains("Landlock"), "{warnings:?}");
}

#[test]
fn the_real_parser_worker_drops_inherited_files_before_serving() {
    let _launch = LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let file = inherit(File::create(&path).unwrap());
    let folder = inherit(File::open(dir.path()).unwrap());
    let lock = FlockOperation::NonBlockingLockExclusive;
    flock(&file, lock).unwrap();
    flock(&folder, lock).unwrap();
    let (reader, writer) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).unwrap();
    let pipe = inherit(writer);
    let mut child = Command::new(HELPER)
        .arg(ader_tools::CODE_PARSE_ROLE)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    drop((file, folder, pipe));
    // Once the worker has greeted us, only its copies could still hold the locks or pipe.
    child.stdout.take().unwrap().read_exact(&mut [0; 8]).unwrap();
    let file = flock(File::open(path).unwrap(), lock);
    let folder = flock(File::open(dir.path()).unwrap(), lock);
    let pipe = rustix::io::read(&reader, &mut [0; 1]);
    drop(child.stdin.take());
    child.wait().unwrap();
    assert_eq!((file, folder, pipe), (Ok(()), Ok(()), Ok(0)));
}

#[test]
fn a_helper_that_cannot_list_descriptors_starts_no_program() {
    let _launch = LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(why) = common::bwrap_problem() {
        eprintln!("SKIPPED bubblewrap: {why}");
        return;
    }
    for empty_directory in [false, true] {
        let mut command = Command::new(common::bwrap_path().unwrap());
        command.env_clear().args(["--ro-bind", "/", "/", "--tmpfs", "/proc"]);
        if empty_directory {
            command.args(["--dir", "/proc/self/fd"]);
        }
        let out = command.args([HELPER, "__start", "/bin/sh", "sh", "-c", "echo ran"]).output().unwrap();
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(out.status.code(), Some(i32::from(ader_sandbox::SETUP_EXIT)), "{out:?}");
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(why.starts_with(ader_sandbox::SETUP_FAILED) && why.contains("/proc/self/fd"), "{out:?}");
    }
}
