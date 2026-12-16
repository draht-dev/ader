//! Round 6 of `tools.code.*` (draht-dev/ader#22): the parser runs in a process of its own, so a file that
//! no stack can parse is a parse error and not the end of ader.

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::{catalog_with_code, CodeProvider, Source, ToolHost, DEFAULT_CODE_GRAPH};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use tempfile::TempDir;

const WORKER: &str = env!("CARGO_BIN_EXE_ader-code-parse");

fn later(seconds: u64) -> SystemTime {
    SystemTime::now() + Duration::from_secs(seconds)
}

/// A project of `files`, each with an `export const` the graph defines.
fn project(files: &[(String, String)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for (file, text) in files {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        nodes.push(
            json!({ "id": format!("f_{file}"), "label": file, "source_file": file, "source_location": "L1" }),
        );
        let id = format!("s_{file}");
        nodes.push(json!({ "id": id, "label": "value", "source_file": file, "source_location": "L1" }));
        edges.push(json!({
            "source": format!("f_{file}"), "target": id, "relation": "defines",
            "source_file": file, "source_location": "L1"
        }));
    }
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::write(&graph, serde_json::to_vec(&json!({ "nodes": nodes, "edges": edges })).unwrap()).unwrap();
    File::options().write(true).open(&graph).unwrap().set_modified(later(60)).unwrap();
    dir
}

fn small_files(count: usize) -> Vec<(String, String)> {
    (0..count).map(|i| (format!("f{i}.ts"), format!("export const value = {i}\n"))).collect()
}

fn host(dir: &Path, helper: &str) -> (Arc<ToolHost>, Arc<CodeProvider>) {
    let mut config = Config::default();
    config.budget.max_file_kb = 64 * 1024;
    config.hooks.truncate_kb = 64 * 1024;
    let catalog = catalog_with_code(dir, &config).unwrap();
    let provider = Arc::new(CodeProvider::new(dir, &config).unwrap().with_parse_helper(helper.into()));
    let host = ToolHost::new(dir.to_path_buf(), &config, Redactor::default()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&Redactor::default()).unwrap());
    let host = host.with_catalog(catalog).unwrap().with_provider(Source::Code, provider.clone());
    (Arc::new(host), provider)
}

fn call_in(host: &ToolHost, seconds: u64) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(
        "code.exports",
        json!({}),
        &CallContext { deadline: Instant::now() + Duration::from_secs(seconds), cancel: &cancel },
    )
}

fn code_of(err: &HostError) -> &str {
    assert_eq!(err.name, "CodeError", "{err:?}");
    err.fields["code"].as_str().unwrap()
}

/// A helper that says what the worker says first and then does `rest`.
fn stub(rest: &str) -> (TempDir, String) {
    // The worker has no PATH, so the stub names `sleep` in full.
    let sleep = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("sleep"))
        .find(|p| p.exists())
        .unwrap();
    let rest = rest.replace("SLEEP", sleep.to_str().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("helper.sh");
    fs::write(&path, format!("#!/bin/sh\nprintf ADERCP01\n{rest}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let text = path.to_str().unwrap().to_owned();
    (dir, text)
}

/// Runs `watch` with the process id of the worker of `provider` as soon as there is one, until `stop`.
fn watch<T: Send + 'static>(
    provider: &Arc<CodeProvider>,
    stop: &Arc<AtomicBool>,
    watch: impl Fn(u32) -> Option<T> + Send + 'static,
) -> thread::JoinHandle<Vec<T>> {
    let (provider, stop) = (provider.clone(), stop.clone());
    thread::spawn(move || {
        let mut seen = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            if let Some(found) = provider.parser_pid().and_then(&watch) {
                seen.push(found);
            }
            thread::sleep(Duration::from_micros(200));
        }
        seen
    })
}

fn gone(pid: u32) -> bool {
    !PathBuf::from(format!("/proc/{pid}")).exists()
}

/// Nesting that the raw bytes do not show: each `[` has a `)` in a string beside it, so a count of the
/// brackets in the bytes never gets past one, and the parser needs a stack frame per level.
fn hidden_nesting(levels: usize) -> String {
    format!("export const x = {}1{}\n", "[\")\",".repeat(levels), "]".repeat(levels))
}

#[test]
fn r6_a_file_nested_beyond_any_stack_is_a_parse_error_and_ader_survives() {
    let mut files = small_files(3);
    files.push(("deep.ts".to_owned(), hidden_nesting(1_500_000)));
    let dir = project(&files);
    let (host, _) = host(dir.path(), WORKER);
    let result = call_in(&host, 120).unwrap();
    assert_eq!(result["uncertain"][0]["file"], "deep.ts", "{result}");
    assert_eq!(result["uncertain"][0]["reasons"], json!(["parse_error"]), "{result}");
    let exports = result["exports"].as_array().unwrap();
    assert_eq!(exports.iter().filter(|e| e["status"] == "unreferenced").count(), 3, "{result}");
    // The next call, which spawns a new worker, is answered too.
    assert_eq!(call_in(&host, 120).unwrap()["exports"].as_array().unwrap().len(), 4);
}

#[test]
fn r6_a_worker_killed_while_it_reads_costs_one_file() {
    let dir = project(&small_files(4000));
    let (host, provider) = host(dir.path(), WORKER);
    let stop = Arc::new(AtomicBool::new(false));
    let killed = Arc::new(Mutex::new(false));
    let marker = killed.clone();
    let killer = watch(&provider, &stop, move |pid| {
        let mut done = marker.lock().unwrap();
        if *done {
            return None;
        }
        *done = true;
        kill_process(Pid::from_raw(pid as i32)?, Signal::KILL).ok()
    });
    let result = call_in(&host, 120).unwrap();
    stop.store(true, Ordering::Relaxed);
    killer.join().unwrap();
    assert!(*killed.lock().unwrap(), "the worker was never seen");
    let uncertain = result["uncertain"].as_array().unwrap();
    assert_eq!(uncertain.len(), 1, "{result}");
    assert_eq!(uncertain[0]["reasons"], json!(["parse_error"]));
    let answered = result["exports"].as_array().unwrap().iter().filter(|e| e["status"] != "uncertain");
    assert_eq!(answered.count(), 3999, "every other file is answered");
}

#[test]
fn r6_three_workers_dying_in_a_row_fail_the_call_with_a_typed_error_and_it_does_not_hang() {
    let dir = project(&small_files(50));
    for rest in [
        "exit 1",
        "kill -9 $$",
        // A length no answer has, and an answer that is not one.
        "printf '\\377\\377\\377\\377\\377\\377\\377\\377'; SLEEP 5",
        "printf '\\004\\000\\000\\000\\000\\000\\000\\000nope'; SLEEP 5",
    ] {
        let (_keep, helper) = stub(rest);
        let (host, provider) = host(dir.path(), &helper);
        let started = Instant::now();
        let err = call_in(&host, 60).unwrap_err();
        assert_eq!(code_of(&err), "parser_failed", "{rest}: {err:?}");
        assert!(started.elapsed() < Duration::from_secs(20), "{rest}: {:?}", started.elapsed());
        assert!(provider.parser_pid().is_none(), "{rest}: no worker is left to the next call");
    }
}

#[test]
fn r6_a_helper_that_is_not_the_parser_is_a_typed_error() {
    let dir = project(&small_files(3));
    for helper in ["/bin/true", "/nonexistent/ader"] {
        let (host, _) = host(dir.path(), helper);
        let err = call_in(&host, 30).unwrap_err();
        assert_eq!(code_of(&err), "parser_unavailable", "{helper}: {err:?}");
    }
}

#[test]
fn r6_the_deadline_and_cancellation_kill_a_worker_in_the_middle_of_a_parse_and_reap_it() {
    let dir = project(&small_files(5));
    let (_keep, helper) = stub("exec SLEEP 60");
    for cancelled in [false, true] {
        let (host, provider) = host(dir.path(), &helper);
        let stop = Arc::new(AtomicBool::new(false));
        let pids = watch(&provider, &stop, Some);
        let cancel = Arc::new(AtomicBool::new(false));
        if cancelled {
            let cancel = cancel.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                cancel.store(true, Ordering::Relaxed);
            });
        }
        let started = Instant::now();
        let wait = if cancelled { 30_000 } else { 300 };
        let ctx = CallContext { deadline: Instant::now() + Duration::from_millis(wait), cancel: &cancel };
        let err = host.call("code.exports", json!({}), &ctx).unwrap_err();
        let latency = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        let pids = pids.join().unwrap();
        assert!(err.message.contains("stopped"), "{err:?}");
        assert!(latency < Duration::from_millis(1500), "cancelled={cancelled}: {latency:?}");
        assert!(!pids.is_empty(), "the worker was never seen");
        assert!(pids.iter().all(|pid| gone(*pid)), "a worker was left behind or not reaped: {pids:?}");
        assert!(provider.parser_pid().is_none());
    }
}

#[test]
fn r6_no_worker_is_left_after_a_call_that_ends_normally() {
    let dir = project(&small_files(200));
    let (host, provider) = host(dir.path(), WORKER);
    let stop = Arc::new(AtomicBool::new(false));
    let pids = watch(&provider, &stop, Some);
    call_in(&host, 60).unwrap();
    stop.store(true, Ordering::Relaxed);
    let pids = pids.join().unwrap();
    assert!(!pids.is_empty());
    assert!(pids.iter().all(|pid| gone(*pid)), "{pids:?}");
    assert!(provider.parser_pid().is_none());
    // Calls on a warm graph read nothing and start nothing.
    call_in(&host, 60).unwrap();
    assert!(provider.parser_pid().is_none());
}

#[test]
fn r6_the_worker_has_no_environment_and_no_descriptor_but_its_pipes() {
    // A file that takes a while, so that the worker can be looked at while it reads.
    let body: Vec<String> = (0..150_000).map(|i| format!("a{i} = {i}")).collect();
    let mut files = small_files(200);
    files.push(("big.ts".to_owned(), format!("export const {}\n", body.join(", "))));
    let dir = project(&files);
    assert!(std::env::vars_os().count() > 0, "the test must have an environment to withhold");
    let (host, provider) = host(dir.path(), WORKER);
    let stop = Arc::new(AtomicBool::new(false));
    let looks = watch(&provider, &stop, |pid| {
        let environ = fs::read(format!("/proc/{pid}/environ")).ok()?;
        let fds: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
            .ok()?
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        Some((environ, fds))
    });
    call_in(&host, 120).unwrap();
    stop.store(true, Ordering::Relaxed);
    let looks = looks.join().unwrap();
    assert!(!looks.is_empty(), "the worker was never looked at");
    for (environ, mut fds) in looks {
        assert!(environ.is_empty(), "{:?}", String::from_utf8_lossy(&environ));
        fds.sort();
        assert_eq!(fds, ["0", "1", "2"]);
    }
}
