//! Exercise real short writes without changing the limits of any other test.
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use rustix::process::{self, Resource};
use serde_json::{json, Value};
use tempfile::TempDir;

fn fixture() -> (TempDir, ToolHost) {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("out")).unwrap();
    let mut config = Config::default();
    config.hooks.log = false;
    let host = ToolHost::new(dir.path().to_owned(), &config, Redactor::default()).unwrap();
    (dir, host)
}

fn call(host: &ToolHost, name: &str, args: Value) -> Result<Value, HostError> {
    let cancelled = AtomicBool::new(false);
    host.call(name, args, &CallContext::new(Instant::now() + Duration::from_secs(30), &cancelled))
}

fn write(host: &ToolHost, path: &str, content: &str) -> Result<Value, HostError> {
    call(host, "fs.write", json!({"path": path, "content": content}))
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

// The kernel signals the writer when it hits RLIMIT_FSIZE. Ignore SIGXFSZ in the
// child so that the host sees the write error, and give it a known umask.
fn in_child(name: &str) -> bool {
    const CHILD: &str = "ADER_TEST_SHORT_WRITE";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = Command::new("sh")
        .args(["-c", r#"trap '' XFSZ || exit 77; umask 022; exec "$@""#, "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    if output.status.code() == Some(77) {
        eprintln!("SKIPPED: sh cannot ignore SIGXFSZ");
    } else {
        assert!(output.status.success(), "{output:?}");
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    false
}

fn short_write(original: Option<(usize, u32)>, in_place: bool) {
    if in_place && process::geteuid().is_root() {
        return eprintln!("SKIPPED: root ignores directory permissions");
    }
    let (dir, host) = fixture();
    let out = dir.path().join("out");
    let file = out.join("file");
    if let Some((len, mode)) = original {
        fs::write(&file, vec![0xac; len]).unwrap();
        chmod(&file, mode);
    }
    const LIMIT: u64 = 4096;
    let mut limit = process::getrlimit(Resource::Fsize);
    limit.current = Some(LIMIT);
    if let Err(e) = process::setrlimit(Resource::Fsize, limit) {
        return eprintln!("SKIPPED: cannot limit file size: {e}");
    }
    if in_place {
        chmod(&out, 0o555);
    }
    let result = write(&host, "out/file", &"x".repeat(8192));
    if in_place {
        chmod(&out, 0o755);
    }
    let error = result.unwrap_err();
    let charged = host.budget_usage().into_iter().find(|u| u.rule == "budget.write_mb").unwrap();
    assert_eq!(charged.used, LIMIT, "{error:?}");
    if let Some((len, mode)) = original {
        assert!(fs::read(&file).unwrap() == vec![0xac; len], "old bytes lost: {error:?}");
        assert_eq!(file.metadata().unwrap().mode() & 0o7777, mode);
    }
    assert_eq!(fs::read_dir(out).unwrap().count(), usize::from(original.is_some()), "{error:?}");
}

#[test]
fn failed_replacement_keeps_the_old_file() {
    if in_child("failed_replacement_keeps_the_old_file") {
        short_write(Some((1000, 0o640)), false);
    }
}

#[test]
fn failed_creation_leaves_no_file() {
    if in_child("failed_creation_leaves_no_file") {
        short_write(None, false);
    }
}

#[test]
fn failed_in_place_write_restores_content_and_length() {
    if in_child("failed_in_place_write_restores_content_and_length") {
        short_write(Some((1000, 0o755)), true);
    }
}

#[test]
fn failed_in_place_write_keeps_the_tail_beyond_the_limit() {
    if in_child("failed_in_place_write_keeps_the_tail_beyond_the_limit") {
        short_write(Some((12000, 0o640)), true);
    }
}

#[test]
fn a_writable_parent_does_not_make_a_read_only_file_writable() {
    if process::geteuid().is_root() {
        return eprintln!("SKIPPED: root ignores file permissions");
    }
    let (dir, host) = fixture();
    let file = dir.path().join("out/file");
    fs::write(&file, "original").unwrap();
    chmod(&file, 0o444);
    write(&host, "out/file", "new").unwrap_err();
    assert_eq!(fs::read(&file).unwrap(), b"original");
}

#[test]
fn replacements_keep_permissions_under_umask() {
    if !in_child("replacements_keep_permissions_under_umask") {
        return;
    }
    let (dir, host) = fixture();
    let file = dir.path().join("out/file");
    write(&host, "out/file", "original").unwrap();
    assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o644);
    chmod(&file, 0o664);
    let link = dir.path().join("out/link");
    symlink("file", &link).unwrap();
    write(&host, "out/link", "first").unwrap();
    assert!(link.is_symlink());
    assert_eq!(fs::read(&file).unwrap(), b"first");
    assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o664);
    let other = dir.path().join("out/other");
    fs::hard_link(&file, &other).unwrap();
    write(&host, "out/file", "second").unwrap();
    assert_eq!(fs::read(other).unwrap(), b"first");
    assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o664);
}

#[test]
fn a_nonwritable_directory_allows_in_place_writes_only_to_single_links() {
    if process::geteuid().is_root() {
        return eprintln!("SKIPPED: root ignores directory permissions");
    }
    let (dir, host) = fixture();
    let out = dir.path().join("out");
    let file = out.join("file");
    fs::write(&file, "original").unwrap();
    fs::write(out.join("other"), "untouched").unwrap();
    fs::hard_link(out.join("other"), out.join("alias")).unwrap();
    chmod(&out, 0o555);
    let single = write(&host, "out/file", "new");
    let linked = write(&host, "out/alias", "changed");
    chmod(&out, 0o755);
    single.unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new");
    linked.unwrap_err();
    assert_eq!(fs::read(out.join("other")).unwrap(), b"untouched");
    assert_eq!(fs::read(out.join("alias")).unwrap(), b"untouched");
}

#[test]
fn a_different_group_keeps_its_file() {
    let (dir, host) = fixture();
    let file = dir.path().join("out/file");
    fs::write(&file, "original").unwrap();
    let group = file.metadata().unwrap().gid();
    let Some(other) = process::getgroups().unwrap().into_iter().find(|g| g.as_raw() != group) else {
        return eprintln!("SKIPPED: no second group");
    };
    if let Err(e) = rustix::fs::chown(&file, None, Some(other)) {
        return eprintln!("SKIPPED: cannot change group: {e}");
    }
    write(&host, "out/file", "new").unwrap();
    assert_eq!(file.metadata().unwrap().gid(), other.as_raw());
    assert_eq!(fs::read(&file).unwrap(), b"new");
}

#[test]
fn a_missing_rename_source_does_not_create_target_directories() {
    let (dir, host) = fixture();
    let error = call(&host, "fs.rename", json!({"from":"missing", "to":"new/sub/file"})).unwrap_err();
    assert!(!dir.path().join("new").exists());
    assert!(error.message.contains("missing") && !error.message.contains("new/sub/file"), "{error:?}");
}

#[test]
fn a_failed_move_into_a_subdirectory_leaves_no_new_directories() {
    let (dir, host) = fixture();
    call(&host, "fs.rename", json!({"from":"out", "to":"out/new/sub/moved"})).unwrap_err();
    assert!(dir.path().join("out").is_dir());
    assert!(!dir.path().join("out/new").exists());
}

#[test]
fn a_directory_as_a_file_points_to_the_listing_tool() {
    let (_dir, host) = fixture();
    for error in
        [call(&host, "fs.read", json!({"path":"out"})).unwrap_err(), write(&host, "out", "text").unwrap_err()]
    {
        assert!(error.message.contains("tools.fs.list"), "{error:?}");
    }
}

#[test]
fn a_folder_that_cannot_be_created_is_not_reported_as_an_unchanged_file() {
    if process::geteuid().is_root() {
        return eprintln!("SKIPPED: root ignores directory permissions");
    }
    let (dir, host) = fixture();
    let out = dir.path().join("out");
    chmod(&out, 0o555);
    let error = write(&host, "out/sub/new", "text").unwrap_err();
    chmod(&out, 0o755);
    assert!(error.message.ends_with("No destination file was created."), "{error:?}");
}
