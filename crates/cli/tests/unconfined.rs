//! `backend = "off"` through the real helper: a session of its own changes nothing else for a program.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ader_config::{Config, SandboxBackend};
use ader_engine::{CallContext, Host};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use common::{call, tool_host, Fixture};
use serde_json::{json, Value};

/// One host that starts programs directly, and one that starts them through the helper.
fn direct_and_helped(root: &Path, exec: &[&str], search: Option<&OsStr>) -> [ToolHost; 2] {
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    config.allow.exec = exec.iter().map(|s| (*s).to_owned()).collect();
    let host = || tool_host(root, &config, Redactor::default(), search);
    [host(), host().with_own_sessions()]
}

#[test]
fn a_program_gets_what_a_direct_start_gives_it() {
    let f = Fixture::new();
    // Neither the program's path nor the project's is UTF-8. `show` is `sh`, so that `argv[0]` shows.
    let bin = f.outside().join(OsStr::from_bytes(b"bin-\xff"));
    let root = f.root().join(OsStr::from_bytes(b"project-\xff"));
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let sh = std::env::split_paths(&path).map(|d| d.join("sh")).find(|p| p.is_file()).unwrap();
    symlink(sh.canonicalize().unwrap(), bin.join("show")).unwrap();
    let search = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();

    let script = "ps -o args= -p $$; printf '<%s>' \"$@\"; pwd; env | sort; cat; echo err >&2; kill -9 $$";
    let args = json!({"cmd": "show", "args": ["-c", script, "zero", "", "a b\n\"ü", "-x"], "cwd": "src",
        "stdin": "input", "timeout_s": 20});
    let [direct, helped] =
        direct_and_helped(&root, &["show"], Some(&search)).map(|h| call(&h, args.clone()).unwrap());
    assert_eq!(helped, direct);
    let out = helped["stdout"].as_str().unwrap();
    assert!(out.starts_with("show -c ") && out.contains("<><a b\n\"ü><-x>"), "{out}");
    assert!(out.ends_with("input") && helped["code"].is_null(), "{helped}");
}

#[test]
fn a_program_that_cannot_be_started_is_the_same_error() {
    let f = Fixture::new();
    for (name, text) in [("text", "echo ran\n"), ("empty", ""), ("lost", "#!/nonexistent/interpreter\n")] {
        fs::write(f.outside().join(name), text).unwrap();
        fs::set_permissions(f.outside().join(name), fs::Permissions::from_mode(0o755)).unwrap();
        let hosts = direct_and_helped(f.root(), &[name], Some(f.outside().as_os_str()));
        let [direct, helped] = hosts.map(|h| call(&h, json!({"cmd": name})).map_err(|e| (e.name, e.message)));
        // Elsewhere the system itself may give a text to `sh`.
        assert!(direct.is_err() || (cfg!(not(target_os = "linux")) && name != "lost"), "{name}: {direct:?}");
        assert_eq!(helped, direct, "{name}");
    }
}

#[test]
fn however_a_call_ends_no_process_of_its_group_is_left() {
    let f = Fixture::new();
    let [_, h] = direct_and_helped(f.root(), &["sh"], None);
    let run = |name: &str, last: &str, timeout_s: u64, cancel: &AtomicBool| {
        let script = format!("(sleep 3; echo alive > {name}) & {last}");
        let args = json!({"cmd": "sh", "args": ["-c", script], "timeout_s": timeout_s});
        h.call("exec", args, &CallContext::new(Instant::now() + Duration::from_secs(60), cancel))
    };
    let never = AtomicBool::new(false);
    let field = |r: Value, name: &str| r[name].clone();
    assert_eq!(field(run("left-exit", "echo ok", 20, &never).unwrap(), "stdout"), "ok\n");
    assert_eq!(field(run("left-cap", "yes", 20, &never).unwrap(), "output_cap_hit"), true);
    assert_eq!(field(run("left-timeout", "sleep 60", 1, &never).unwrap(), "timed_out"), true);
    let cancel = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            cancel.store(true, Ordering::Relaxed);
        });
        let e = run("left-cancel", "sleep 60", 20, &cancel).unwrap_err();
        assert!(e.message.contains("cancelled"), "{}", e.message);
    });
    std::thread::sleep(Duration::from_secs(4));
    let left: Vec<_> = ["exit", "cap", "timeout", "cancel"]
        .iter()
        .filter(|n| f.root().join(format!("left-{n}")).exists())
        .collect();
    assert!(left.is_empty(), "alive after the end by {left:?}");
}
