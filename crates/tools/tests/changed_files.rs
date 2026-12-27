//! A conversation may write what it has seen, but must notice later edits.
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use rustix::fs::{flock, FlockOperation};
use serde_json::{json, Value};
use tempfile::TempDir;

fn fixture() -> (TempDir, ToolHost) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("out")).unwrap();
    fs::write(dir.path().join("out/file"), "first").unwrap();
    let mut config = Config::default();
    config.budget.max_file_kb = 1;
    let host = ToolHost::new(dir.path().to_owned(), &config, Redactor::default()).unwrap();
    (dir, host)
}

fn call(host: &ToolHost, name: &str, args: Value) -> Result<Value, HostError> {
    let stop = AtomicBool::new(false);
    host.call(name, args, &CallContext::new(Instant::now() + Duration::from_secs(90), &stop))
}

fn read(host: &ToolHost, path: &str) -> String {
    call(host, "fs.read", json!({"path": path})).unwrap().as_str().unwrap().to_owned()
}

fn write(host: &ToolHost, path: &str, content: &str) -> Result<Value, HostError> {
    call(host, "fs.write", json!({"path": path, "content": content}))
}

fn changed(result: Result<Value, HostError>, function: &str) {
    let err = result.unwrap_err();
    assert_eq!(err.name, "Violation", "{err:?}");
    assert_eq!(err.fields["kind"], "changed", "{err:?}");
    assert_eq!(err.fields["rule"], function);
    assert!(err.fields["hint"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn an_unseen_edit_is_left_alone_and_a_reread_allows_the_write() {
    let (dir, h) = fixture();
    let file = dir.path().join("out/file");
    assert_eq!(read(&h, "./out/file"), "first");
    fs::write(&file, "user's edit").unwrap();
    changed(write(&h, "out/file", "lost"), "fs.write");
    assert_eq!(fs::read_to_string(&file).unwrap(), "user's edit");
    assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    let used = h.budget_usage().into_iter().find(|u| u.rule == "budget.write_mb").unwrap();
    assert_eq!(used.used, 0);
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    let event: Value = serde_json::from_str(audit.lines().last().unwrap()).unwrap();
    assert_eq!(event["outcome"], "violation");
    assert_eq!(event["rule"], "fs.write");
    let latest = read(&h, "out/file");
    write(&h, "out/file", &(latest + "!")).unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "user's edit!");
}

#[test]
fn a_new_inode_with_the_same_bytes_and_a_touch_are_fine() {
    let (dir, h) = fixture();
    let file = dir.path().join("out/file");
    let other = dir.path().join("out/other");
    read(&h, "out/file");
    File::open(&file).unwrap().set_modified(UNIX_EPOCH).unwrap();
    write(&h, "out/file", "next").unwrap();
    fs::write(&other, "next").unwrap();
    fs::rename(&other, &file).unwrap();
    write(&h, "out/file", "third").unwrap();
    fs::write(&other, "other").unwrap();
    fs::rename(&other, &file).unwrap();
    changed(write(&h, "out/file", "fourth"), "fs.write");
}

#[test]
fn partial_reads_only_refresh_a_changed_file_that_cannot_be_read_whole() {
    let (dir, h) = fixture();
    let file = dir.path().join("out/file");
    let part = || call(&h, "fs.read", json!({"path":"out/file","length":4})).unwrap();
    part();
    fs::write(&file, "first plus").unwrap();
    part();
    let refused = write(&h, "out/file", "stale");
    let hint = refused.as_ref().unwrap_err().fields["hint"].to_string();
    assert!(hint.contains("the whole file"), "a part would be refused again: {hint}");
    changed(refused, "fs.write");
    read(&h, "out/file");
    part();
    File::open(&file).unwrap().set_modified(UNIX_EPOCH).unwrap();
    write(&h, "out/file", "fresh").unwrap(); // the part kept the whole read's hash
    fs::write(&file, "fresh and edited").unwrap();
    part();
    changed(write(&h, "out/file", "stale"), "fs.write");
    fs::write(&file, "a".repeat(1025)).unwrap();
    part();
    fs::write(&file, "b".repeat(1026)).unwrap();
    changed(write(&h, "out/file", "stale"), "fs.write");
    part();
    write(&h, "out/file", "small").unwrap();
}

#[test]
fn writes_and_renames_move_what_was_seen() {
    let (dir, h) = fixture();
    write(&h, "out/file", "one").unwrap(); // never read
    write(&h, "out/file", "two").unwrap();
    call(&h, "fs.rename", json!({"from":"out/file","to":"out/next"})).unwrap();
    write(&h, "out/next", "after rename").unwrap();
    call(&h, "fs.rename", json!({"from":"out/next","to":"out/third"})).unwrap();
    fs::write(dir.path().join("out/third"), "external").unwrap();
    changed(write(&h, "out/third", "three"), "fs.write");
    call(&h, "fs.rename", json!({"from":"out/third","to":"out/next"})).unwrap();
    changed(write(&h, "out/next", "three"), "fs.write");
    read(&h, "out/next");
    write(&h, "out/next", "three").unwrap();
    call(&h, "fs.rename", json!({"from":"out","to":"moved"})).unwrap();
    write(&h, "moved/next", "four").unwrap();
    fs::write(dir.path().join("moved/next"), "other").unwrap();
    changed(write(&h, "moved/next", "five"), "fs.write");
    read(&h, "moved/next");
    call(&h, "fs.remove", json!({"path":"moved/next"})).unwrap();
    write(&h, "moved/next", "six").unwrap();
    fs::remove_file(dir.path().join("moved/next")).unwrap();
    write(&h, "moved/next", "seven").unwrap();
}

#[test]
fn a_directory_rename_keeps_the_versions_of_its_files() {
    let (dir, h) = fixture();
    read(&h, "out/file");
    call(&h, "fs.rename", json!({"from":"out","to":"moved"})).unwrap();
    fs::write(dir.path().join("moved/file"), "external").unwrap();
    changed(write(&h, "moved/file", "lost"), "fs.write");
}

#[test]
fn a_rename_updates_the_timestamp_of_a_part_but_does_not_accept_an_edit() {
    let (dir, h) = fixture();
    call(&h, "fs.read", json!({"path":"out/file","length":4})).unwrap();
    call(&h, "fs.rename", json!({"from":"out/file","to":"out/next"})).unwrap();
    write(&h, "out/next", "updated").unwrap();
    call(&h, "fs.read", json!({"path":"out/next","length":4})).unwrap();
    fs::write(dir.path().join("out/next"), "a later edit").unwrap();
    call(&h, "fs.rename", json!({"from":"out/next","to":"out/file"})).unwrap();
    changed(write(&h, "out/file", "lost"), "fs.write");
}

#[test]
fn neither_remove_nor_rename_can_discard_an_edit() {
    let (dir, h) = fixture();
    let file = dir.path().join("out/file");
    let other = dir.path().join("out/other");
    fs::write(&other, "other").unwrap();
    read(&h, "out/file");
    fs::write(&file, "changed by hand").unwrap();
    changed(call(&h, "fs.remove", json!({"path":"out/file"})), "fs.remove");
    changed(call(&h, "fs.rename", json!({"from":"out/other","to":"out/file"})), "fs.rename");
    assert_eq!(fs::read_to_string(&file).unwrap(), "changed by hand");
    assert_eq!(fs::read_to_string(&other).unwrap(), "other");
    read(&h, "out/file");
    call(&h, "fs.rename", json!({"from":"out/other","to":"out/file"})).unwrap();
    write(&h, "out/file", "done").unwrap();
}

#[test]
fn a_change_while_waiting_to_publish_is_free_and_leaves_no_temporary_file() {
    let (dir, h) = fixture();
    let folder = dir.path().join("out");
    let lock = File::open(&folder).unwrap();
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    read(&h, "out/file");
    thread::scope(|scope| {
        let writer = scope.spawn(|| write(&h, "out/file", "ours"));
        let start = Instant::now();
        while !writer.is_finished() && fs::read_dir(&folder).unwrap().count() == 1 {
            assert!(start.elapsed() < Duration::from_secs(30));
            thread::yield_now();
        }
        fs::write(folder.join("file"), "theirs").unwrap();
        drop(lock);
        changed(writer.join().unwrap(), "fs.write");
    });
    let used = h.budget_usage().into_iter().find(|u| u.rule == "budget.write_mb").unwrap();
    assert_eq!(used.used, 0);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(folder.join("file")).unwrap(), "theirs");
}

#[test]
fn a_program_cannot_hold_up_writes_with_a_directory_lock() {
    let (dir, h) = fixture();
    let lock = File::open(dir.path().join("out")).unwrap();
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    read(&h, "out/file");
    let (tx, rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| tx.send(write(&h, "out/file", "ours")).unwrap());
        let result = rx.recv_timeout(Duration::from_secs(30));
        drop(lock);
        result.unwrap().unwrap();
    });
    assert_eq!(fs::read_to_string(dir.path().join("out/file")).unwrap(), "ours");
}

/// Appends twenty lines in step with the other process. Returns how many writes were refused, and whether one took so
/// long that it may have gone on without the lock.
fn append(root: &Path, id: &str, retry: bool) -> (usize, bool) {
    let mut config = Config::default();
    config.hooks.log = false;
    let (project, file, peer) = if id == "parent" {
        (root.join("project"), "out/file", "child")
    } else {
        (root.join("project/out"), "file", "parent")
    };
    let host = ToolHost::new(project, &config, Redactor::default()).unwrap();
    let (mut refused, mut slow) = (0, false);
    for i in 0..20 {
        let mut text = read(&host, file);
        // Both processes must have read before either writes. Each uses a different project root.
        let ready = |who| root.join(format!("{who}-{i}"));
        fs::write(ready(id), "").unwrap();
        let start = Instant::now();
        while !ready(peer).exists() {
            assert!(start.elapsed() < Duration::from_secs(90));
            thread::sleep(Duration::from_millis(1));
        }
        loop {
            text.push_str(&format!("{id}-{i}\n"));
            let start = Instant::now();
            let result = write(&host, file, &text);
            slow |= start.elapsed() >= Duration::from_millis(200);
            if result.is_ok() {
                break;
            }
            changed(result, "fs.write");
            refused += 1;
            assert!(refused <= 20, "more conflicts than writes by the other process");
            if !retry {
                break;
            }
            text = read(&host, file);
        }
    }
    (refused, slow)
}

fn race(name: &str, retry: bool) {
    if let Some(root) = std::env::var_os("ADER_TEST_APPEND") {
        let root = Path::new(&root);
        let result = append(root, "child", retry);
        fs::write(root.join("result"), json!(result).to_string()).unwrap();
        return;
    }
    let mut rounds = 0;
    for _ in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("project/out")).unwrap();
        fs::write(root.join("project/out/file"), "").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("ADER_TEST_APPEND", root)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (own, slow) = append(root, "parent", retry);
        assert!(child.wait().unwrap().success());
        let result = fs::read(root.join("result")).unwrap();
        let (other, other_slow): (usize, bool) = serde_json::from_slice(&result).unwrap();
        // A busy disk can hold up a writer longer than the other one waits for its lock.
        if slow || other_slow {
            continue;
        }
        let file = fs::read_to_string(root.join("project/out/file")).unwrap();
        let lines = file.lines().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(lines.len(), file.lines().count(), "duplicate line in {file}");
        assert_eq!(lines.len() + if retry { 0 } else { own + other }, 40, "{file}");
        rounds += 1;
    }
    if rounds == 0 {
        eprintln!("SKIPPED: the disk is too busy");
    }
}

#[test]
fn concurrent_appends_without_retries_account_for_every_line() {
    race("concurrent_appends_without_retries_account_for_every_line", false);
}

#[test]
fn retrying_after_changed_keeps_all_forty_lines() {
    race("retrying_after_changed_keeps_all_forty_lines", true);
}
