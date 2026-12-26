//! Programs that stay up between host calls (`ader_tools::Launcher`), under each sandbox that works here.
//! The program is a shell that runs what it is sent, so a test says what it does line by line.

mod common;

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ader_config::{Config, SandboxBackend};
use ader_engine::{CallContext, HostError};
use ader_hooks::Redactor;
use ader_tools::{Launcher, Service, ServiceError, ServiceProgram, ToolHost, MAX_LINE_BYTES};
use common::*;
use serde_json::json;

const VALUE: &str = "configured-secret-0123456789";

fn far() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn start(launcher: &Launcher, env: &[(&str, &str)]) -> Result<Service, HostError> {
    let args = ["-c".to_owned(), "while read -r line; do eval \"$line\"; done".to_owned()];
    let env: Vec<_> = env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    let program = ServiceProgram { name: "sh".into(), args: args.into(), env, global: false, sandbox: true };
    let cancel = AtomicBool::new(false);
    launcher.start(&program, &CallContext::new(far(), &cancel))
}

/// Sends a shell line and returns the line it prints.
fn ask(service: &mut Service, line: &str) -> Result<String, ServiceError> {
    let cancel = AtomicBool::new(false);
    let ctx = CallContext::new(far(), &cancel);
    service.send(line.as_bytes(), far(), &ctx)?;
    service.receive(far(), &ctx).map(|l| String::from_utf8(l).unwrap())
}

fn settle(service: Service) -> Result<Option<Service>, HostError> {
    let cancel = AtomicBool::new(false);
    service.settle(&CallContext::new(far(), &cancel))
}

/// The command lines of all processes that hold `needle`.
fn running(needle: &str) -> usize {
    let own = std::process::id().to_string();
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
        .filter(|e| e.file_name().to_string_lossy() != own)
        .filter(|e| {
            fs::read(e.path().join("cmdline")).is_ok_and(|c| String::from_utf8_lossy(&c).contains(needle))
        })
        .count()
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let until = far();
    while !done() {
        assert!(Instant::now() < until, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// The kernel signals the supervisor when the thread that started it ends, and scripts run their calls
/// on threads that end with the script.
#[test]
fn a_program_outlives_the_thread_that_started_it_and_keeps_its_state() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let launcher = h.launcher();
        let mut service = thread::scope(|s| {
            s.spawn(|| {
                let mut service = start(&launcher, &[]).unwrap();
                assert_eq!(ask(&mut service, "n=41; echo ready").unwrap(), "ready");
                service
            })
            .join()
            .unwrap()
        });
        thread::sleep(Duration::from_millis(300));
        assert_eq!(ask(&mut service, "n=$((n+1)); echo $n; echo log >&2").unwrap(), "42", "{backend:?}");
        // Only the staged backend can see that nothing was changed, and keeps it.
        assert_eq!(settle(service).unwrap().is_some(), backend == SandboxBackend::Bwrap, "{backend:?}");
    });
}

/// Same environment as `exec`, plus what is configured; same file system view.
#[test]
fn a_program_gets_the_environment_of_exec_and_the_configured_one() {
    std::env::set_var("ADER_TEST_OUTER_TOKEN", "must-not-be-inherited-1234");
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let mut service = start(&h.launcher(), &[("DOCS_TOKEN", VALUE), ("TERM", "vt100")]).unwrap();
        assert_eq!(ask(&mut service, "echo $DOCS_TOKEN $TERM").unwrap(), format!("{VALUE} vt100"));
        let names = ask(&mut service, "export -p | sed 's/=.*//; s/.* //' | tr '\\n' ' '; echo").unwrap();
        for name in names.split_whitespace() {
            assert!(ALLOWED_ENV.contains(&name) || name == "DOCS_TOKEN", "{backend:?}: {name} in {names}");
        }
        let key = f.outside().join(".ssh/id_rsa");
        let seen = ask(&mut service, &format!("cat '{}' 2>/dev/null; echo end", key.display())).unwrap();
        assert_eq!(seen, "end", "{backend:?}");
    });
}

/// The job description holds the configured environment; it is gone once the program has answered.
#[test]
fn the_configured_environment_does_not_stay_on_disk() {
    each_backend(|backend| {
        let f = Fixture::new();
        let stage = tempfile::tempdir().unwrap();
        let h = host(f.root(), backend, |_| {}).with_stage_root(stage.path().to_path_buf());
        let mut service = start(&h.launcher(), &[("DOCS_TOKEN", VALUE)]).unwrap();
        ask(&mut service, "echo up").unwrap();
        let jobs: Vec<_> = fs::read_dir(stage.path()).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(jobs.len(), 1, "{backend:?}: {jobs:?}");
        assert!(!jobs[0].join("job.json").exists(), "{backend:?}");
        drop(service);
        assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0, "{backend:?}");
    });
}

#[test]
fn what_a_program_changes_is_applied_after_the_exchange_or_refused_as_a_whole() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let mut service = start(&h.launcher(), &[]).unwrap();
        ask(&mut service, "echo new > src/made.txt; echo ok").unwrap();
        assert!(settle(service).unwrap().is_none(), "{backend:?}: a changed program was kept");
        assert_eq!(f.read("src/made.txt"), "new\n", "{backend:?}");

        let mut service = start(&h.launcher(), &[]).unwrap();
        ask(&mut service, "mkdir src/.git; echo x > src/.git/config; echo more > src/more.txt; echo ok")
            .unwrap();
        let error = settle(service).err().expect("a planted .git was accepted");
        assert_eq!(error.fields.get("rule"), Some(&json!("protected")), "{backend:?}: {error:?}");
        assert!(!f.root().join("src/.git").exists(), "{backend:?}");
        if backend == SandboxBackend::Bwrap {
            assert!(!f.root().join("src/more.txt").exists());
            // Dropped without a settled exchange: nothing of it is applied.
            let mut service = start(&h.launcher(), &[]).unwrap();
            ask(&mut service, "echo late > src/late.txt; echo ok").unwrap();
            drop(service);
            assert!(!f.root().join("src/late.txt").exists());
        }
    });
}

/// A mounted overlay goes on showing what the project was; the launcher's caller has to know.
#[test]
fn a_program_is_outdated_once_ader_changed_the_project() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h = host(f.root(), backend, |_| {});
        let service = start(&h.launcher(), &[]).unwrap();
        assert_eq!(code(&sh(&h, "cat notes.txt")), 0);
        call_tool(&h, "fs.read", json!({"path": "notes.txt"})).unwrap();
        if backend == SandboxBackend::Bwrap {
            assert!(!service.outdated(), "reading outdated it");
            sh(&h, "echo x >> notes.txt");
            assert!(service.outdated(), "an exec that changed a file did not count");
            call_tool(&h, "fs.read", json!({"path": "notes.txt"})).unwrap();
        }
        let service = start(&h.launcher(), &[]).unwrap();
        call_tool(&h, "fs.write", json!({"path": "notes.txt", "content": "y"})).unwrap();
        assert!(service.outdated(), "{backend:?}");
    });
}

#[test]
fn a_hanging_or_crashing_program_is_an_error_of_the_exchange() {
    each_backend(|backend| {
        let f = Fixture::new();
        let mut config = Config::default();
        config.sandbox.backend = backend;
        config.allow.exec = vec!["sh".into()];
        let h = tool_host(f.root(), &config, Redactor::new([VALUE.to_owned()]), None);
        let launcher = h.launcher();
        let cancel = AtomicBool::new(false);
        let ctx = CallContext::new(far(), &cancel);

        let mut service = start(&launcher, &[]).unwrap();
        let begun = Instant::now();
        let soon = begun + Duration::from_millis(300);
        assert_eq!(service.receive(soon, &ctx), Err(ServiceError::Deadline), "{backend:?}");
        assert!(begun.elapsed() < Duration::from_secs(5));
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(service.receive(far(), &ctx), Err(ServiceError::Cancelled));

        // The quoted end of stderr starts inside the secret: nothing of it may be left.
        let mut service = start(&launcher, &[("T", VALUE)]).unwrap();
        let crash = "echo \"$T $(printf %02020d 0)\" >&2; echo fatal >&2; exit 3";
        let Err(ServiceError::Ended(why)) = ask(&mut service, crash) else { panic!("{backend:?}: no crash") };
        assert!(why.contains("exited with code 3") && why.contains("fatal"), "{backend:?}: {why}");
        assert!(!why.contains("0123456789"), "{backend:?}: {why}");
    });
}

/// More output than a line may hold, without an end.
#[test]
fn an_endless_line_is_cut_off() {
    let f = Fixture::new();
    let h = host(f.root(), SandboxBackend::Off, |_| {});
    let mut service = start(&h.launcher(), &[]).unwrap();
    assert_eq!(ask(&mut service, "while :; do printf %0100000d 0; done"), Err(ServiceError::TooLong));
}

/// The last byte that is too much can arrive together with the end of the line.
#[test]
fn a_whole_line_is_held_to_the_limit_too() {
    let f = Fixture::new();
    let h = host(f.root(), SandboxBackend::Off, |_| {});
    for (length, taken) in [(MAX_LINE_BYTES, true), (MAX_LINE_BYTES + 1, false)] {
        let mut line = "k".repeat(length);
        line.push('\n');
        fs::write(f.root().join("line"), line).unwrap();
        let mut service = start(&h.launcher(), &[]).unwrap();
        let got = ask(&mut service, "cat line").map(|line| line.len());
        assert_eq!(got, if taken { Ok(length) } else { Err(ServiceError::TooLong) }, "{length}");
    }
}

#[test]
fn everything_a_program_started_ends_with_it() {
    each_backend(|backend| {
        let f = Fixture::new();
        let h: ToolHost = host(f.root(), backend, |c| c.allow.exec.push("sleep".into()));
        let marker = format!("98765{}.{}", std::process::id(), backend as u8);
        let mut service = start(&h.launcher(), &[]).unwrap();
        ask(&mut service, &format!("setsid sleep {marker} >/dev/null 2>&1 & echo ok")).unwrap();
        wait_until("the child did not start", || running(&marker) > 0);
        drop(service);
        wait_until(&format!("{backend:?}: a child is still running"), || running(&marker) == 0);
    });
}

#[test]
fn only_allowed_programs_start() {
    let f = Fixture::new();
    let h = host(f.root(), SandboxBackend::Auto, |c| c.allow.exec.clear());
    let error = start(&h.launcher(), &[]).err().expect("a program outside allow.exec was started");
    assert_eq!(error.fields.get("rule"), Some(&json!("allow.exec")), "{error:?}");
    assert!(Path::new(HELPER).exists());
}

/// A program outside the sandbox must not start where a repository can have put something for it. If ader's
/// own directory is there, it does not start at all.
#[test]
fn a_program_outside_the_sandbox_never_starts_in_the_project() {
    let f = Fixture::new();
    let program =
        ServiceProgram { name: "sh".into(), args: Vec::new(), env: Vec::new(), global: true, sandbox: false };
    let cancel = AtomicBool::new(false);
    let start = |stage: &Path| {
        let host = host(f.root(), SandboxBackend::Off, |_| ()).with_stage_root(stage.to_owned());
        host.launcher().start(&program, &CallContext::new(far(), &cancel))
    };
    std::os::unix::fs::symlink(f.root(), f.outside().join("link")).unwrap();
    for inside in [f.root().join("cache"), f.outside().join("link/cache")] {
        let e = start(&inside).err().unwrap();
        assert!(e.message.contains("inside the project"), "{e:?}");
        assert_eq!(fs::read_dir(f.root().join("cache")).unwrap().count(), 0, "nothing is left there");
    }
    assert!(start(&f.outside().join("cache")).is_ok());
}
