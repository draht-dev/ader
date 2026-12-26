//! A completed batch can be applied while only the supervisor is left to exit (#40).

#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use ader_config::SandboxBackend;
use common::*;

#[test]
fn the_call_finishes_and_removes_staging_before_the_supervisor_exits() {
    if let Some(why) = bwrap_problem() {
        return eprintln!("SKIPPED bwrap backend: {why}");
    }
    let f = Fixture::new();
    let stage = tempfile::tempdir().unwrap();
    let wrapper = f.outside().join("supervise");
    let pid = f.outside().join("pid");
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
exec 0<&- 1>&- 2>&-
i=0
while [ -d "${{2%/*}}" ] && [ "$i" -lt 300 ]; do '{}' 0.01; i=$((i+1)); done
wait
exit 91
"#,
        pid.display(),
        HELPER,
        sleep.display()
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let h = host(f.root(), SandboxBackend::Bwrap, |_| {})
        .with_stage_root(stage.path().to_owned())
        .with_sandbox_helper(wrapper);
    let r = sh(&h, "echo saved > src/out; echo done; echo note >&2; exit 37");
    assert_eq!(code(&r), 37, "{r}");
    assert_eq!(r["stdout"], "done\n");
    assert_eq!(r["stderr"], "note\n");
    assert_eq!(f.read("src/out"), "saved\n");
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0);
    let proc = format!("/proc/{}", fs::read_to_string(pid).unwrap().trim());
    let until = Instant::now() + Duration::from_secs(30);
    while std::path::Path::new(&proc).exists() {
        assert!(Instant::now() < until, "supervisor was not reaped");
        std::thread::sleep(Duration::from_millis(5));
    }
}
