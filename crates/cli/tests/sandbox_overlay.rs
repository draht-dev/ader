//! A completed batch can be applied while only the supervisor is left to exit (#40).

#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ader_config::SandboxBackend;
use ader_engine::{CallContext, Host};
use common::*;
use serde_json::json;

#[derive(Clone, Copy)]
enum End {
    Normal,
    Timeout,
    OutputCap,
    Cancel,
}

fn check_exit_order(end: End) {
    if let Some(why) = bwrap_problem() {
        return eprintln!("SKIPPED bwrap backend: {why}");
    }
    let f = Fixture::new();
    let stage = tempfile::tempdir().unwrap();
    let wrapper = f.outside().join("supervise");
    let pid = f.outside().join("pid");
    let order = f.outside().join("order");
    let sleep = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("sleep"))
        .find(|path| path.is_absolute() && path.is_file())
        .unwrap();
    // Run the real supervisor. Hold its wrapper until the job directory is gone, regardless of
    // how fast this machine writes back the filesystem. The loop bound only prevents a hang.
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = __sandbox-probe ]; then echo 'ader-sandbox-probe: ok'; exit 0; fi
echo $$ > '{}'
'{}' "$@" <&0 &
child=$!
trap 'kill -TERM "$child"' TERM
exec 0<&- 1>&- 2>&-
i=0
while [ -d "${{2%/*}}" ] && [ "$i" -lt 500 ]; do '{}' 0.01; i=$((i+1)); done
if [ ! -d "${{2%/*}}" ]; then echo removed > '{}'; fi
wait
exit 91
"#,
        pid.display(),
        HELPER,
        sleep.display(),
        order.display()
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let h = host(f.root(), SandboxBackend::Bwrap, |c| {
        c.allow.write = vec!["src".into()];
        c.hooks.truncate_kb = 1;
    })
    .with_spill_budget(0)
    .with_stage_root(stage.path().to_owned())
    .with_sandbox_helper(wrapper);
    let args = |script: &str, seconds| {
        json!({
            "cmd":"sh", "args":["-c",format!("echo saved > src/out; {script}")], "timeout_s":seconds
        })
    };
    match end {
        End::Normal => {
            let r = call(&h, args("echo done; echo note >&2; exit 37", 20)).unwrap();
            assert_eq!(code(&r), 37, "{r}");
            assert_eq!(r["stdout"], "done\n");
            assert_eq!(r["stderr"], "note\n");
            assert_eq!(f.read("src/out"), "saved\n");
        }
        End::Timeout | End::OutputCap => {
            let timed_out = matches!(end, End::Timeout);
            let req =
                if timed_out { args("sleep 30", 1) } else { args("head -c 2048 /dev/zero; sleep 30", 20) };
            let r = call(&h, req).unwrap();
            assert!(r["code"].is_null(), "{r}");
            assert_eq!(r["timed_out"], timed_out);
            assert_eq!(r.get("output_cap_hit").and_then(|v| v.as_bool()), (!timed_out).then_some(true));
            assert_eq!(r["discarded_changes"], 1);
        }
        End::Cancel => {
            let cancel = AtomicBool::new(false);
            let until = Instant::now() + Duration::from_secs(30);
            std::thread::scope(|s| {
                let run = s.spawn(|| h.call("exec", args("sleep 30", 20), &CallContext::new(until, &cancel)));
                // Cancel only once the program has actually written its staged output.
                while !fs::read_dir(stage.path())
                    .unwrap()
                    .flatten()
                    .any(|e| e.path().join("upper-0/out").exists())
                {
                    assert!(!run.is_finished() && Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancel.store(true, Ordering::SeqCst);
                let error = run.join().unwrap().unwrap_err();
                assert!(error.message.contains("cancelled"), "{error:?}");
            });
        }
    }
    if !matches!(end, End::Normal) {
        assert!(!f.root().join("src/out").exists());
    }
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0);
    let proc = format!("/proc/{}", fs::read_to_string(pid).unwrap().trim());
    let until = Instant::now() + Duration::from_secs(30);
    while std::path::Path::new(&proc).exists() {
        assert!(Instant::now() < until, "supervisor was not reaped");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(order.exists(), "the wrapper exited before staging was removed");
}

#[test]
fn the_call_finishes_and_removes_staging_before_the_supervisor_exits() {
    check_exit_order(End::Normal);
}

#[test]
fn a_timeout_discards_staging_before_the_supervisor_exits() {
    check_exit_order(End::Timeout);
}

#[test]
fn an_output_cap_discards_staging_before_the_supervisor_exits() {
    check_exit_order(End::OutputCap);
}

#[test]
fn a_cancel_discards_staging_before_the_supervisor_exits() {
    check_exit_order(End::Cancel);
}
