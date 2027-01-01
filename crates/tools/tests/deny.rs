//! `hooks.deny` on the real host functions: no spelling, link or move gets past a pattern.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ader_config::{Config, SandboxBackend};
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use serde_json::{json, Value};
use tempfile::TempDir;

fn host(dir: &Path, deny: &[&str], tweak: impl FnOnce(&mut Config)) -> ToolHost {
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    config.hooks.deny = deny.iter().map(|p| p.parse().unwrap()).collect();
    tweak(&mut config);
    ToolHost::new(dir.to_path_buf(), &config, Redactor::default()).unwrap()
}

fn call(host: &ToolHost, function: &str, args: Value) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(function, args, &CallContext::new(Instant::now() + Duration::from_secs(120), &cancel))
}

fn assert_denied(result: Result<Value, HostError>, what: &str) {
    let e = result.expect_err(what);
    assert_eq!((e.name.as_str(), &e.fields["kind"]), ("Violation", &json!("deny")), "{what}: {e:?}");
    assert_eq!(e.fields["rule"], "hooks.deny", "{what}: {e:?}");
    assert!(!e.message.is_empty() && !e.fields["hint"].as_str().unwrap().is_empty(), "{what}: {e:?}");
}

fn read(host: &ToolHost, path: &str) -> Result<Value, HostError> {
    call(host, "fs.read", json!({ "path": path }))
}

fn write(host: &ToolHost, path: &str) -> Result<Value, HostError> {
    call(host, "fs.write", json!({"path": path, "content": "new"}))
}

fn remove(host: &ToolHost, path: &str) -> Result<Value, HostError> {
    call(host, "fs.remove", json!({ "path": path }))
}

fn rename(host: &ToolHost, from: &str, to: &str) -> Result<Value, HostError> {
    call(host, "fs.rename", json!({"from": from, "to": to}))
}

/// The listed paths and the number of entries left out.
fn list(host: &ToolHost, path: &str, recursive: bool) -> (Vec<String>, u64) {
    let result = call(host, "fs.list", json!({"path": path, "recursive": recursive})).unwrap();
    let paths = result["entries"].as_array().unwrap().iter();
    let paths = paths.map(|e| e["path"].as_str().unwrap().to_owned()).filter(|p| p != ".ader").collect();
    (paths, result.get("denied").map_or(0, |n| n.as_u64().unwrap()))
}

fn put(dir: &Path, path: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "old").unwrap();
}

#[test]
fn every_file_function_refuses_a_denied_path_however_it_is_spelled() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    put(root, ".env");
    put(root, "sub/plain");
    symlink(".env", root.join("innocent")).unwrap();
    symlink(".", root.join("here")).unwrap();
    let h = host(root, &["**/.env*"], |_| {});
    let absolute = root.join(".env").to_str().unwrap().to_owned();
    for path in
        [".env", "./.env", "sub/../.env", "sub//..//.env", "here/.env", &absolute, ".env.new", ".envs/x"]
    {
        assert_denied(read(&h, path), path);
        assert_denied(write(&h, path), path);
        assert_denied(remove(&h, path), path);
        assert_denied(rename(&h, path, "sub/moved"), path);
        assert_denied(rename(&h, "sub/plain", path), path);
        assert_denied(call(&h, "fs.list", json!({ "path": path })), path);
    }
    // Through a link the target counts for reading and writing.
    assert_denied(read(&h, "innocent"), "read innocent");
    assert_denied(call(&h, "fs.read", json!({"path": "innocent", "offset": 0})), "part of innocent");
    assert_denied(write(&h, "innocent"), "write innocent");
    assert_eq!(fs::read_to_string(root.join(".env")).unwrap(), "old");
    assert_eq!(fs::read_to_string(root.join("sub/plain")).unwrap(), "old");
    // Everything else goes on.
    read(&h, "sub/plain").unwrap();
    write(&h, "env").unwrap();
    remove(&h, "innocent").expect("removes the link, not what it leads to");
    assert!(root.join(".env").exists());
}

#[test]
fn a_refused_call_is_in_the_audit_log() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path(), &["**/.env*"], |_| {});
    write(&h, "a/.env").unwrap_err();
    assert!(!dir.path().join("a").exists(), "not even the directory was made");
    let log = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    let line: Value = serde_json::from_str(log.trim()).unwrap();
    assert_eq!(
        (&line["function"], &line["outcome"], &line["rule"], &line["args"]["path"]),
        (&json!("fs.write"), &json!("violation"), &json!("hooks.deny"), &json!("a/.env"))
    );
}

#[test]
fn a_directory_cannot_carry_a_denied_file_to_another_name() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    put(root, "conf/deep/key");
    put(root, "conf2/deep/key");
    put(root, "other/a");
    let h = host(root, &["conf/deep/key"], |_| {});
    // Away from the denied name, and onto it.
    for from in ["conf", "conf/deep"] {
        assert_denied(rename(&h, from, "moved"), from);
    }
    fs::remove_dir_all(root.join("conf")).unwrap();
    assert_denied(rename(&h, "conf2", "conf"), "makes conf/deep/key appear");
    assert!(root.join("conf2/deep/key").exists() && !root.join("conf").exists());
    rename(&h, "other", "conf").expect("holds nothing that is denied");
}

#[test]
fn a_pattern_covers_what_its_names_lead_to() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let root = dir.path();
    put(outside.path(), "secret1");
    put(outside.path(), "free");
    symlink(outside.path(), root.join("hop")).unwrap();
    symlink("hop", root.join("link")).unwrap();
    symlink("hop", root.join("alias")).unwrap();
    let h = host(root, &["link/secret*"], |c| {
        c.allow.read = vec![".".into(), "link".into()];
        c.allow.write = vec![".".into(), "link".into()];
    });
    for path in ["link/secret1", "alias/secret1", "hop/secret1"] {
        assert_denied(read(&h, path), path);
        assert_denied(write(&h, path), path);
    }
    read(&h, "alias/free").unwrap();
    // None of the links the pattern leads through can be taken away, or the file would be free.
    for link in ["link", "hop"] {
        assert_denied(remove(&h, link), link);
        assert_denied(rename(&h, link, "elsewhere"), link);
        assert_denied(rename(&h, "alias", link), link);
    }
    remove(&h, "alias").expect("a link no pattern leads through");
    // The list of the target is one of the denied names' place as well.
    assert_eq!(list(&h, "hop", false).1, 1);
}

/// Names are compared without regard to ASCII case behind a link too.
#[test]
fn the_target_of_a_link_is_denied_in_any_case() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    put(root, "data/SECRET");
    put(root, "data/secrets");
    symlink("data", root.join("link")).unwrap();
    let h = host(root, &["link/secret"], |_| {});
    for path in ["link/SECRET", "data/SECRET", "data/secret"] {
        assert_denied(read(&h, path), path);
        assert_denied(write(&h, path), path);
    }
    assert_eq!(list(&h, "data", false), (vec!["data/secrets".into()], 1));
    read(&h, "data/secrets").expect("another name");
}

/// Leaving out thousands of entries must not outlast the script or a cancelled task.
#[test]
fn a_listing_that_leaves_everything_out_still_ends_in_time() {
    let dir = TempDir::new().unwrap();
    let name = "alpha-beta-gamma-delta-".repeat(6);
    fs::create_dir(dir.path().join("files")).unwrap();
    for i in 0..4000 {
        fs::create_dir_all(dir.path().join("dirs").join(format!("{name}{i}"))).unwrap();
        fs::write(dir.path().join("files").join(format!("{name}{i}")), "").unwrap();
    }
    let mut deny: Vec<String> = (0..1000).map(|i| format!("**/*alpha*beta*gamma*delta*zzz{i}*")).collect();
    deny.push("**/alpha*".into());
    let h = host(dir.path(), &deny.iter().map(String::as_str).collect::<Vec<_>>(), |_| {});
    let list = |path: &str, deadline: Duration, cancel: &AtomicBool| {
        let ctx = CallContext::new(Instant::now() + deadline, cancel);
        h.call("fs.list", json!({"path": path, "recursive": true}), &ctx)
    };
    for path in ["files", "dirs"] {
        let e = list(path, Duration::from_millis(200), &AtomicBool::new(false)).expect_err(path);
        assert!(e.message.contains("time limit"), "{e:?}");
    }
    let cancel = AtomicBool::new(false);
    let e = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        list("files", Duration::from_secs(120), &cancel).expect_err("the task was cancelled")
    });
    assert!(e.message.contains("cancelled"), "{e:?}");
}

#[test]
fn a_wildcard_pattern_also_counts_for_the_name_the_script_used() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    put(root, "vault/key");
    fs::create_dir(root.join("a")).unwrap();
    symlink("../vault", root.join("a/secrets")).unwrap();
    let h = host(root, &["**/secrets/*"], |_| {});
    assert_denied(read(&h, "a/secrets/key"), "by the name used");
    assert_eq!(list(&h, "a/secrets", false), (vec![], 1));
    // Documented: the real name is not denied.
    read(&h, "vault/key").unwrap();
}

#[test]
fn a_listing_leaves_denied_entries_out_and_says_so() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for path in ["src/a", "src/.env", "src/private/x", "src/private/y", "private/z", "b"] {
        put(root, path);
    }
    let h = host(root, &["**/.env*", "**/private"], |_| {});
    assert_eq!(list(&h, ".", false), (vec!["b".into(), "src".into()], 1));
    // `.env`, and each `private` directory once, whatever is in it.
    let (paths, denied) = list(&h, ".", true);
    let paths: Vec<_> = paths.into_iter().filter(|p| !p.starts_with(".ader")).collect();
    assert_eq!((paths, denied), (vec!["b".into(), "src".into(), "src/a".into()], 3));
    assert_denied(call(&h, "fs.list", json!({"path": "private"})), "private");
    assert_denied(call(&h, "fs.list", json!({"path": "src/private", "recursive": true})), "src/private");
    // Without anything left out the field is absent.
    let free = host(root, &["**/nothing-has-this-name"], |config| config.allow.env_files = true);
    let result = call(&free, "fs.list", json!({"path": "src"})).unwrap();
    assert_eq!(result.get("denied"), None);
    assert_eq!(result["entries"].as_array().unwrap().len(), 3);
}

#[test]
fn a_denied_command_line_is_not_started() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path(), &["touch *bad*", "exec:true"], |c| {
        c.allow.exec = ["touch", "true"].map(str::to_owned).to_vec();
    });
    let exec = |cmd: &str, args: Value| call(&h, "exec", json!({"cmd": cmd, "args": args}));
    assert_denied(exec("touch", json!(["ok", "bad"])), "touch ok bad");
    assert!(!dir.path().join("ok").exists(), "nothing ran");
    assert_denied(exec("true", json!([])), "true");
    exec("touch", json!(["ok"])).unwrap();
    exec("true", json!(["x"])).expect("the pattern has no wildcard");
    assert!(dir.path().join("ok").exists());
}

#[test]
fn env_files_are_denied_unless_the_user_opens_them() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for path in [".env", "web/.env.local", ".env.example", ".envrc", "venv/.env/bin/tool"] {
        put(root, path);
    }
    symlink("../.env", root.join("web/innocent")).unwrap();
    let closed = host(root, &[], |_| {});
    let refused = |result: Result<Value, HostError>, what: &str| {
        let e = result.expect_err(what);
        assert_eq!(
            (&e.fields["kind"], &e.fields["rule"]),
            (&json!("deny"), &json!("allow.env_files")),
            "{what}"
        );
    };
    for path in [".env", "web/../.env", "web/.env.local", "web/.env.new"] {
        refused(read(&closed, path), path);
        refused(write(&closed, path), path);
        refused(remove(&closed, path), path);
        refused(rename(&closed, path, "moved"), path);
        refused(rename(&closed, ".envrc", path), path);
    }
    refused(read(&closed, "web/innocent"), "a link to one");
    for path in [".env.example", ".envrc", "venv/.env/bin/tool"] {
        read(&closed, path).expect(path);
    }
    let (paths, left_out) = list(&closed, ".", true);
    assert!(!paths.iter().any(|p| p == ".env" || p == "web/.env.local"), "{paths:?}");
    assert!(paths.iter().any(|p| p == "venv/.env/bin/tool") && left_out == 2, "{left_out}: {paths:?}");
    // It keeps its name in a folder that moves.
    rename(&closed, "web", "site").unwrap();
    refused(read(&closed, "site/.env.local"), "after the move");
    // A folder can have the name, and what nobody can list does not stop a move when there are no patterns.
    put(root, "plain/closed/a");
    fs::set_permissions(root.join("plain/closed"), fs::Permissions::from_mode(0o000)).unwrap();
    rename(&closed, "plain", "site/.env").unwrap();
    fs::set_permissions(root.join("site/.env/closed"), fs::Permissions::from_mode(0o700)).unwrap();
    rename(&closed, "site/.env", "plain").unwrap();
    // Neither a folder nor a link to one takes the place of a file.
    symlink("plain", root.join("to_plain")).unwrap();
    let before = fs::read(root.join(".env")).unwrap();
    refused(rename(&closed, "plain", ".env"), "a folder");
    refused(rename(&closed, "to_plain", ".env"), "a link");
    assert_eq!(fs::read(root.join(".env")).unwrap(), before);
    // Where no file is, a link to a folder can have the name.
    rename(&closed, "to_plain", "site/.env").unwrap();
    symlink(".", root.join("site/here")).unwrap();
    rename(&closed, "site/here", "site/plain").unwrap();

    let open = host(root, &[], |config| config.allow.env_files = true);
    for path in [".env", "site/.env.local", "site/innocent"] {
        read(&open, path).expect(path);
    }
    assert_eq!(list(&open, ".", true).1, 0);
}
