//! Round 6 of `tools.code.*` (draht-dev/ader#22): the parser runs in a process of its own, so a file that
//! no stack can parse is a parse error and not the end of ader.

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::{catalog_with_code, CodeProvider, HoldAt, NameGuard, Source, ToolHost, DEFAULT_CODE_GRAPH};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use tempfile::TempDir;

const WORKER: &str = env!("CARGO_BIN_EXE_ader-code-parse");
const FAULTY: &str = env!("CARGO_BIN_EXE_ader-code-parse-faulty");
/// What a worker says first.
const HELLO: &str = "ADERCP02";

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
            json!({ "id": format!("f_{file}"), "label": file.rsplit('/').next().unwrap(), "source_file": file, "source_location": "L1" }),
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
        &CallContext::new(Instant::now() + Duration::from_secs(seconds), &cancel),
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
    fs::write(&path, format!("#!/bin/sh\nprintf {HELLO}\n{rest}\n")).unwrap();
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

/// Runs `work` and tells how long this thread had the processor for it. A clock on the wall also counts the time that
/// other programs and tests had it, so a limit on that fails on a busy machine. A call on a warm graph does all its
/// work on the thread of the caller.
fn cpu_time<T>(work: impl FnOnce() -> T) -> (T, Duration) {
    let now = || {
        let time = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    };
    let before = now();
    let result = work();
    (result, now() - before)
}

/// The descriptors above 2 that every program started here receives, with what they are: those this process was
/// started with itself (a CI runner leaves pipes open). What ader opens is close-on-exec.
fn passed_on() -> Vec<(String, String)> {
    const CLOSE_ON_EXEC: u32 = 0o2_000_000;
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc/self/fdinfo").unwrap().filter_map(Result::ok) {
        let number = entry.file_name().to_string_lossy().into_owned();
        // Another test may have closed it since.
        let Ok(info) = fs::read_to_string(entry.path()) else { continue };
        let flags = info.lines().find_map(|line| line.strip_prefix("flags:")).unwrap();
        if ["0", "1", "2"].contains(&number.as_str())
            || u32::from_str_radix(flags.trim(), 8).unwrap() & CLOSE_ON_EXEC != 0
        {
            continue;
        }
        if let Ok(target) = fs::read_link(format!("/proc/self/fd/{number}")) {
            found.push((number, target.to_string_lossy().into_owned()));
        }
    }
    found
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
    files.push(("deep.ts".to_owned(), hidden_nesting(1_300_000)));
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
        // Whole headers (number 1, a hash, a length) of an answer too long and of one that is not JSON.
        "printf '\\001\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\377\\377\\377\\377\\377\\377\\377\\377\\377'; SLEEP 5",
        "printf '\\001\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\004\\000\\000\\000\\000\\000\\000\\000nope'; SLEEP 5",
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
        let ctx = CallContext::new(Instant::now() + Duration::from_millis(wait), &cancel);
        let err = host.call("code.exports", json!({}), &ctx).unwrap_err();
        let latency = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        let mut pids = pids.join().unwrap();
        // A worker that a loaded machine started and that the call killed between two looks of the watcher.
        pids.extend(provider.last_parser_pid());
        pids.dedup();
        assert!(err.message.contains("stopped"), "{err:?}");
        // A generous bound: what is asserted is that a kill is not waited for, not how fast a loaded machine is.
        assert!(latency < Duration::from_secs(5), "cancelled={cancelled}: {latency:?}");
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
    let mut whole = 0;
    let passed_on = passed_on();
    for (environ, mut fds) in looks {
        assert!(environ.is_empty(), "{:?}", String::from_utf8_lossy(&environ));
        fds.retain(|fd| !passed_on.iter().any(|(number, _)| number == fd));
        fds.sort();
        // A worker that is being killed has closed some of them already; it never has another.
        assert!(fds.iter().all(|fd| ["0", "1", "2"].contains(&fd.as_str())), "{fds:?}");
        whole += usize::from(fds == ["0", "1", "2"]);
    }
    assert!(whole > 0, "no look at a worker that was whole");
}

/// A helper that is the faulty worker in `mode`: `duplicate` sends every answer twice, `marker` dies on a file
/// that says `CRASH_ME`.
fn faulty(mode: &str) -> (TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("helper.sh");
    fs::write(&path, format!("#!/bin/sh\nexec {FAULTY} \"$@\" {mode} {}\n", tool("sleep"))).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let text = path.to_str().unwrap().to_owned();
    (dir, text)
}

/// A project of files that each export one name, the graph defining it.
fn named(files: &[(&str, &str)]) -> TempDir {
    let files: Vec<(String, String)> =
        files.iter().map(|(file, name)| ((*file).to_owned(), format!("export const {name} = 1\n"))).collect();
    let dir = project(&files);
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    let mut value: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
    for node in value["nodes"].as_array_mut().unwrap() {
        if node["label"] == "value" {
            let file = node["source_file"].as_str().unwrap().to_owned();
            node["label"] = files
                .iter()
                .find(|(f, _)| *f == file)
                .map(|(_, text)| text.split(' ').nth(2).unwrap().into())
                .unwrap();
        }
    }
    fs::write(&graph, serde_json::to_vec(&value).unwrap()).unwrap();
    File::options().write(true).open(&graph).unwrap().set_modified(later(60)).unwrap();
    dir
}

fn exports_of(host: &ToolHost, file: &str, seconds: u64) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(
        "code.exports",
        json!({ "file": file }),
        &CallContext::new(Instant::now() + Duration::from_secs(seconds), &cancel),
    )
}

#[test]
fn r7_concurrent_calls_on_healthy_files_are_not_failed_by_one_bad_file() {
    let (_keep, helper) = faulty("marker");
    for round in 0..10 {
        let mut files = small_files(40);
        files.push(("bad.ts".to_owned(), "export const value = 1 // CRASH_ME\n".to_owned()));
        let dir = project(&files);
        let (host, provider) = host(dir.path(), &helper);
        let calls: Vec<_> = (0..20)
            .map(|i| {
                let host = host.clone();
                thread::spawn(move || exports_of(&host, &format!("f{i}.ts"), 60))
            })
            .collect();
        for (i, call) in calls.into_iter().enumerate() {
            let result = call.join().unwrap();
            assert!(result.is_ok(), "round {round}, call {i}: {result:?}");
        }
        // The one bad file is parsed once, however many calls meet it at the same time.
        assert_eq!(provider.parser_crashes(), 1, "round {round}");
    }
}

#[test]
fn r7_a_file_that_killed_the_parser_is_not_parsed_again_until_it_changes() {
    let (_keep, helper) = faulty("marker");
    let mut files = small_files(5);
    files.push(("bad.ts".to_owned(), "export const value = 1 // CRASH_ME\n".to_owned()));
    let dir = project(&files);
    let (host, provider) = host(dir.path(), &helper);
    call_in(&host, 60).unwrap();
    assert_eq!((provider.parser_requests(), provider.parser_crashes()), (6, 1));
    // A rebuilt graph is a new generation: the healthy files are read again, the bad one is not.
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    File::options().write(true).open(&graph).unwrap().set_modified(later(120)).unwrap();
    call_in(&host, 60).unwrap();
    assert_eq!((provider.parser_requests(), provider.parser_crashes()), (11, 1));
    // Changed, it is read again.
    fs::write(dir.path().join("bad.ts"), "export const value = 2\n").unwrap();
    File::options().write(true).open(&graph).unwrap().set_modified(later(180)).unwrap();
    let result = call_in(&host, 60).unwrap();
    assert!(result["uncertain"].as_array().unwrap().is_empty(), "{result}");
}

#[test]
fn r7_a_reply_that_comes_twice_is_a_protocol_error_and_shifts_nothing() {
    let (_keep, helper) = faulty("duplicate");
    let dir = named(&[("a.ts", "a"), ("b.ts", "b"), ("c.ts", "c")]);
    let (host, provider) = host(dir.path(), &helper);
    let result = call_in(&host, 60).unwrap();
    let status = |symbol: &str| {
        result["exports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["symbol"] == symbol)
            .map(|e| e["status"].clone())
    };
    assert_eq!(status("a.ts:a"), Some(json!("unreferenced")), "{result}");
    assert_eq!(status("b.ts:b"), Some(json!("uncertain")), "{result}");
    assert_eq!(status("c.ts:c"), Some(json!("unreferenced")), "{result}");
    assert_eq!(result["uncertain"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["uncertain"][0]["file"], "b.ts", "{result}");
    assert_eq!(result["exports"].as_array().unwrap().len(), 3, "{result}");
    assert_eq!(provider.parser_crashes(), 1);
}

/// Waits until the provider has a worker, which it has while a call parses.
fn worker_of(provider: &CodeProvider) -> u32 {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(pid) = provider.parser_pid() {
            return pid;
        }
        assert!(Instant::now() < until, "no worker started");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn r7_a_call_waiting_behind_another_keeps_its_own_deadline_and_cancellation() {
    let dir = project(&small_files(5));
    let (_keep, helper) = stub("exec SLEEP 60");
    let (host, provider) = host(dir.path(), &helper);
    let stop = Arc::new(AtomicBool::new(false));
    let first = {
        let (host, stop) = (host.clone(), stop.clone());
        thread::spawn(move || {
            let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &stop);
            host.call("code.exports", json!({}), &ctx)
        })
    };
    let pid = worker_of(&provider);
    for cancelled in [false, true] {
        let cancel = Arc::new(AtomicBool::new(false));
        if cancelled {
            let cancel = cancel.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
        }
        let started = Instant::now();
        let wait = if cancelled { Duration::from_secs(30) } else { Duration::from_millis(100) };
        let ctx = CallContext::new(Instant::now() + wait, &cancel);
        let err = host.call("code.exports", json!({}), &ctx).unwrap_err();
        let late = started.elapsed().saturating_sub(Duration::from_millis(100));
        println!("cancelled={cancelled}: returned {late:?} after its own deadline");
        assert!(err.message.contains("stopped"), "{err:?}");
        // The target is about 50 ms, and it is a few ms when nothing else runs; the bound only tells it from the
        // 60 s the call used to wait, so that a loaded machine does not fail the test.
        assert!(late < Duration::from_secs(2), "cancelled={cancelled}: {late:?}");
        assert!(!gone(pid), "the other call's worker must not be touched by a call that gave up");
    }
    stop.store(true, Ordering::Relaxed);
    let err = first.join().unwrap().unwrap_err();
    assert!(err.message.contains("stopped"), "{err:?}");
    assert!(gone(pid));
}

/// Whether a process of the group `pgid` is alive (a zombie is not).
fn group_alive(pgid: u32) -> bool {
    fs::read_dir("/proc").unwrap().filter_map(Result::ok).any(|entry| {
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { return false };
        let Some((_, rest)) = stat.rsplit_once(')') else { return false };
        let mut fields = rest.split_whitespace();
        let state = fields.next();
        let _parent = fields.next();
        let group = fields.next().and_then(|g| g.parse::<u32>().ok());
        group == Some(pgid) && state != Some("Z")
    })
}

#[test]
fn r7_a_grandchild_that_holds_the_pipes_does_not_hold_the_call_back() {
    let dir = project(&small_files(5));
    let (_keep, helper) = stub("SLEEP 60 &\nexec SLEEP 60");
    let (host, provider) = host(dir.path(), &helper);
    let stop = Arc::new(AtomicBool::new(false));
    let pids = watch(&provider, &stop, Some);
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let ctx = CallContext::new(Instant::now() + Duration::from_millis(300), &cancel);
    let err = host.call("code.exports", json!({}), &ctx).unwrap_err();
    let late = started.elapsed().saturating_sub(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    let pids = pids.join().unwrap();
    println!("returned {late:?} after its deadline");
    assert!(err.message.contains("stopped"), "{err:?}");
    assert!(late < Duration::from_secs(2), "{late:?}");
    assert!(!pids.is_empty());
    for pid in pids {
        assert!(gone(pid));
        // The kill is sent before the call returns; the kernel may take a moment to end the group.
        let until = Instant::now() + Duration::from_millis(500);
        while group_alive(pid) && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!group_alive(pid), "the grandchild of the worker was left running");
    }
}

#[test]
fn r7_a_thread_that_cannot_be_started_leaves_no_zombie_and_does_not_disable_the_provider() {
    let dir = project(&small_files(5));
    let (host, provider) = host(dir.path(), WORKER);
    provider.fail_next_parser_thread();
    let err = call_in(&host, 30).unwrap_err();
    assert_eq!(code_of(&err), "parser_unavailable", "{err:?}");
    let pid = provider.last_parser_pid().expect("a worker was started");
    assert!(gone(pid), "the worker of the failed start is still there (a zombie if /proc says Z)");
    assert_eq!(call_in(&host, 30).unwrap()["exports"].as_array().unwrap().len(), 5);
}

fn parallel_calls(host: &Arc<ToolHost>, names: &[String]) -> Vec<Result<Value, HostError>> {
    let barrier = Arc::new(std::sync::Barrier::new(names.len()));
    let calls: Vec<_> = names
        .iter()
        .map(|name| {
            let (host, barrier, name) = (host.clone(), barrier.clone(), name.clone());
            thread::spawn(move || {
                barrier.wait();
                exports_of(&host, &name, 60)
            })
        })
        .collect();
    calls.into_iter().map(|c| c.join().unwrap()).collect()
}

#[test]
fn r8_healthy_files_that_calls_meet_at_once_are_parsed_exactly_once() {
    for round in 0..10 {
        let dir = project(&small_files(40));
        let (host, provider) = host(dir.path(), WORKER);
        let names: Vec<String> = (0..20).map(|i| format!("f{i}.ts")).collect();
        for result in parallel_calls(&host, &names) {
            result.unwrap();
        }
        assert_eq!(provider.parser_requests(), 40, "round {round}");
    }
}

/// A helper that is the faulty worker while `flag` exists and the real one after.
fn flagged(flag: &Path) -> (TempDir, String) {
    flagged_as(flag, "duplicate")
}

/// [`flagged`] for any mode of the faulty worker.
fn flagged_as(flag: &Path, mode: &str) -> (TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("helper.sh");
    let script = format!(
        "#!/bin/sh\nif [ -e {} ]; then exec {FAULTY} \"$@\" {mode} {}; else exec {WORKER} \"$@\"; fi\n",
        flag.display(),
        tool("sleep")
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let text = path.to_str().unwrap().to_owned();
    (dir, text)
}

#[test]
fn r8_a_protocol_error_is_not_kept_by_any_cache() {
    let dir = named(&[("a.ts", "a"), ("b.ts", "b"), ("c.ts", "c")]);
    let flag_dir = tempfile::tempdir().unwrap();
    let flag = flag_dir.path().join("faulty");
    fs::write(&flag, "").unwrap();
    let (_keep, helper) = flagged(&flag);
    let (host, provider) = host(dir.path(), &helper);
    let first = call_in(&host, 60).unwrap();
    assert_eq!(first["uncertain"][0]["file"], "b.ts", "{first}");
    assert_eq!(provider.parser_requests(), 3);
    fs::remove_file(&flag).unwrap();
    let second = call_in(&host, 60).unwrap();
    assert!(second["uncertain"].as_array().unwrap().is_empty(), "{second}");
    let status = |symbol: &str| {
        second["exports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["symbol"] == symbol)
            .map(|e| e["status"].clone())
    };
    assert_eq!(status("b.ts:b"), Some(json!("unreferenced")), "{second}");
    assert_eq!(provider.parser_requests(), 4, "only the file that was not read is asked for again");
}

#[test]
fn r8_a_duplicate_of_a_large_reply_is_found_at_once_and_does_not_block_the_pipes() {
    // The answer for `a.ts` is large, and so is the request for `b.ts`: with the answer sent twice, both sides
    // would be writing and neither reading.
    let many: Vec<String> = (0..12_000).map(|i| format!("a{i} = {i}")).collect();
    let files = vec![
        ("a.ts".to_owned(), format!("export const {}\n", many.join(", "))),
        ("b.ts".to_owned(), format!("export const value = 1\n// {}\n", "x".repeat(500_000))),
    ];
    let dir = project(&files);
    let (_keep, helper) = faulty("duplicate");
    let (host, provider) = host(dir.path(), &helper);
    let started = Instant::now();
    let result = call_in(&host, 60).unwrap();
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    assert_eq!(provider.parser_crashes(), 1);
    assert_eq!(result["uncertain"][0]["file"], "b.ts", "{result}");
}

#[test]
fn r8_the_third_file_that_kills_a_worker_is_remembered_too() {
    let (_keep, helper) = faulty("marker");
    let files: Vec<(String, String)> =
        (0..3).map(|i| (format!("bad{i}.ts"), format!("export const value = {i} // CRASH_ME\n"))).collect();
    let dir = project(&files);
    let (host, provider) = host(dir.path(), &helper);
    let err = call_in(&host, 60).unwrap_err();
    assert_eq!(code_of(&err), "parser_failed", "{err:?}");
    assert_eq!((provider.parser_requests(), provider.parser_crashes()), (3, 3));
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    File::options().write(true).open(&graph).unwrap().set_modified(later(120)).unwrap();
    let again = call_in(&host, 60).unwrap();
    assert_eq!(again["uncertain"].as_array().unwrap().len(), 3, "{again}");
    assert_eq!((provider.parser_requests(), provider.parser_crashes()), (3, 3), "nothing is sent again");
}

/// Files that all spell the same two names, which each exports.
fn same_names(count: usize, tail: &str, consumers: usize) -> TempDir {
    let mut files: Vec<(String, String)> = (0..count)
        .map(|i| {
            (
                format!("m{i}.ts"),
                format!("export const value = {i}\nexport function get() {{ return value }}\n{tail}"),
            )
        })
        .collect();
    // Files that sort last and spell the name without binding it: the only ones that count.
    for i in 0..consumers {
        files.push((format!("z{i}.ts"), format!("export const other{i} = 1\nsomething.value\n")));
    }
    let dir = project(&files);
    strip_symbols(dir.path(), |file| file.starts_with('z'));
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    let mut value: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
    let mut extra = Vec::new();
    for node in value["nodes"].as_array().unwrap().iter().filter(|n| n["label"] == "value") {
        let file = node["source_file"].as_str().unwrap().to_owned();
        let id = format!("g_{file}");
        extra.push((
            json!({ "id": id, "label": "get", "source_file": file, "source_location": "L2" }),
            json!({
                "source": format!("f_{file}"), "target": id, "relation": "defines",
                "source_file": file, "source_location": "L2"
            }),
        ));
    }
    for (node, edge) in extra {
        value["nodes"].as_array_mut().unwrap().push(node);
        value["edges"].as_array_mut().unwrap().push(edge);
    }
    fs::write(&graph, serde_json::to_vec(&value).unwrap()).unwrap();
    File::options().write(true).open(&graph).unwrap().set_modified(later(60)).unwrap();
    dir
}

/// Fails if a warm call costs far more than ten times as much on `large`, a project with ten times the files of `small`.
/// A cost that grows with the files is about 10 times as high there, one that grows with their square 100 times. A limit
/// in seconds would rather measure the machine: CI needs up to ten times as long as a desk. One undisturbed pair is
/// enough.
fn assert_not_quadratic(small: &ToolHost, large: &ToolHost) {
    let warm = |host: &ToolHost| cpu_time(|| call_in(host, 600).unwrap()).1;
    warm(small);
    let mut seen = Vec::new();
    while seen.len() < 3 {
        let (few, many) = (warm(small), warm(large));
        println!("warm call: {few:?}, with ten times the files {many:?}");
        if many < few * 35 {
            return;
        }
        seen.push((few, many));
    }
    panic!("the cost grows faster than the project: {seen:?}");
}

#[test]
fn r8_the_name_guard_does_not_read_every_file_that_spells_a_name_for_each_export() {
    let (few, many) = (same_names(600, "", 0), same_names(6000, "", 0));
    let (small, large) = (host(few.path(), WORKER).0, host(many.path(), WORKER).0);
    assert_eq!(call_in(&large, 300).unwrap()["exports"].as_array().unwrap().len(), 12_000);
    assert_not_quadratic(&small, &large);
}

fn tool(name: &str) -> String {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.exists())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

fn status_of(result: &Value, symbol: &str) -> Value {
    result["exports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["symbol"] == symbol)
        .unwrap_or_else(|| panic!("{symbol} is not in {result}"))["status"]
        .clone()
}

#[test]
fn r9_a_transient_result_never_reaches_an_index_another_call_can_use() {
    // `b.ts` uses `a.ts` through a namespace, so an index in which `b.ts` failed calls `a.ts:value` unused.
    let files = vec![
        ("a.ts".to_owned(), "export const value = 1\n".to_owned()),
        (
            "b.ts".to_owned(),
            "export const value = 2\nimport * as ns from './a'\nconsole.log(ns.value)\n".to_owned(),
        ),
        ("c.ts".to_owned(), "export const value = 3\n".to_owned()),
    ];
    let dir = project(&files);
    // The first worker answers `a.ts` and then twice; the second is slow to start, which is when the other call comes.
    let scripts = tempfile::tempdir().unwrap();
    let counter = scripts.path().join("started");
    let helper = scripts.path().join("helper.sh");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\nif [ ! -e {c} ]; then : > {c}; exec {FAULTY} \"$@\" duplicate; fi\n{s} 1\nexec {WORKER} \"$@\"\n",
            c = counter.display(),
            s = tool("sleep")
        ),
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    let (host, provider) = host(dir.path(), helper.to_str().unwrap());
    let first = {
        let host = host.clone();
        thread::spawn(move || call_in(&host, 60))
    };
    let until = Instant::now() + Duration::from_secs(20);
    while provider.parser_crashes() < 1 {
        assert!(Instant::now() < until, "the first call never met the bad answer");
        thread::sleep(Duration::from_millis(2));
    }
    // A call that gives up while the first still reads.
    let cancel = AtomicBool::new(false);
    let ctx = CallContext::new(Instant::now() + Duration::from_millis(100), &cancel);
    assert!(host.call("code.exports", json!({}), &ctx).is_err());
    first.join().unwrap().unwrap();
    // Later healthy calls must see what `b.ts` really says, as a host that never met the bad answer does.
    let (healthy, _) = self::host(dir.path(), WORKER);
    let expected = call_in(&healthy, 60).unwrap();
    assert_ne!(status_of(&expected, "a.ts:value"), json!("unreferenced"), "{expected}");
    for _ in 0..2 {
        let later = call_in(&host, 60).unwrap();
        assert_eq!(later, expected);
    }
}

#[test]
fn r9_an_answer_that_is_not_json_or_is_too_long_is_asked_for_again_after_recovery() {
    for mode in ["badjson", "oversized"] {
        let dir = named(&[("a.ts", "a"), ("b.ts", "b"), ("c.ts", "c")]);
        let flag_dir = tempfile::tempdir().unwrap();
        let flag = flag_dir.path().join("faulty");
        fs::write(&flag, "").unwrap();
        let (_keep, helper) = flagged_as(&flag, mode);
        let (host, provider) = host(dir.path(), &helper);
        // Every answer is bad, so three files in a row fail the call.
        let err = call_in(&host, 60).unwrap_err();
        assert_eq!(code_of(&err), "parser_failed", "{mode}: {err:?}");
        let asked = provider.parser_requests();
        fs::remove_file(&flag).unwrap();
        let graph = dir.path().join(DEFAULT_CODE_GRAPH);
        File::options().write(true).open(&graph).unwrap().set_modified(later(120)).unwrap();
        let result = call_in(&host, 60).unwrap();
        assert!(result["uncertain"].as_array().unwrap().is_empty(), "{mode}: {result}");
        assert_eq!(provider.parser_requests(), asked + 3, "{mode}: every file is asked for again");
    }
}

/// Removes the symbols the graph defines in the files that `unbound` says are not definers.
fn strip_symbols(dir: &Path, unbound: impl Fn(&str) -> bool) {
    let graph = dir.join(DEFAULT_CODE_GRAPH);
    let mut value: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
    let is_symbol = |v: &Value| v["label"] == "value" && unbound(v["source_file"].as_str().unwrap());
    value["nodes"].as_array_mut().unwrap().retain(|n| !is_symbol(n));
    value["edges"].as_array_mut().unwrap().retain(|e| !unbound(e["source_file"].as_str().unwrap()));
    fs::write(&graph, serde_json::to_vec(&value).unwrap()).unwrap();
    File::options().write(true).open(&graph).unwrap().set_modified(later(60)).unwrap();
}

#[test]
fn r9_a_filename_of_punctuation_only_is_reached_by_every_file_at_any_size() {
    // Forced, so that the files are found by reach whatever the sizes: the choice by size never takes this path for
    // a name nothing can be told of.
    let build = |others: usize, unbound: usize, way: Option<NameGuard>| {
        let mut files: Vec<(String, String)> =
            (0..others).map(|i| (format!("src/m{i}.ts"), format!("export const value = {i}\n"))).collect();
        files.push(("src/---.ts".to_owned(), "export const value = 0\n".to_owned()));
        files.push(("consumer.js".to_owned(), "const load = require\nload('./src/---').value\n".to_owned()));
        // Files that spell the name and bind nothing: more than the fast path of the name guard takes whole.
        for i in 0..unbound {
            files.push((format!("src/u{i}.js"), "export const other = 1\nsomething.value\n".to_owned()));
        }
        let dir = project(&files);
        strip_symbols(dir.path(), |file| file == "consumer.js" || file.starts_with("src/u"));
        let (host, provider) = host(dir.path(), WORKER);
        provider.force_name_guard(way);
        let result = call_in(&host, 120).unwrap();
        (status_of(&result, "src/---.ts:value"), provider.name_guard_selections())
    };
    let (few, used) = build(10, 3, Some(NameGuard::Reaching));
    assert!(used.0 > 0 && used.1 == 0, "the files were not found by reach: {used:?}");
    let (many, used) = build(80, 70, Some(NameGuard::Reaching));
    assert!(used.0 > 0 && used.1 == 0, "the files were not found by reach: {used:?}");
    let (counted, used) = build(80, 70, Some(NameGuard::Counting));
    assert!(used.1 > 0 && used.0 == 0, "the files were not found by the files that spell the name: {used:?}");
    assert_ne!(few, json!("unreferenced"));
    assert_eq!(few, many, "the verdict must not depend on how many files spell the name");
    assert_eq!(many, counted, "nor on the way the files are found");
}

/// The pipes (as `pipe:[inode]`) that process `pid` has open.
fn pipes_of(pid: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else { return Vec::new() };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| fs::read_link(e.path()).ok())
        .map(|l| l.to_string_lossy().into_owned())
        .filter(|l| l.starts_with("pipe:"))
        .collect()
}

#[test]
fn r9_descendants_that_escaped_the_group_do_not_keep_descriptors_and_threads_of_the_call() {
    let dir = project(&small_files(5));
    let ids = tempfile::tempdir().unwrap();
    let list = ids.path().join("pids");
    // A descendant in a session of its own holds both pipes for a few seconds.
    let (_keep, helper) = stub(&format!(
        "{} {} 4 &\necho $! >> {}\nexec {} 60",
        tool("setsid"),
        tool("sleep"),
        list.display(),
        tool("sleep")
    ));
    let (host, _) = host(dir.path(), &helper);
    for _ in 0..3 {
        let cancel = AtomicBool::new(false);
        let ctx = CallContext::new(Instant::now() + Duration::from_millis(150), &cancel);
        assert!(host.call("code.exports", json!({}), &ctx).is_err());
    }
    // The descendants are still there. What ader holds of their pipes (which other tests' workers do not
    // share) must be gone, and with it the threads that held it.
    let mut held: Vec<String> =
        fs::read_to_string(&list).unwrap().split_whitespace().flat_map(pipes_of).collect();
    let passed_on = passed_on();
    held.retain(|pipe| !passed_on.iter().any(|(_, target)| target == pipe));
    assert!(!held.is_empty(), "the descendants were not seen holding pipes");
    let ours = || pipes_of("self").into_iter().filter(|p| held.contains(p)).count();
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until && ours() > 0 {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ours(), 0, "ader still holds {} ends of the pipes of the descendants", ours());
}

#[test]
fn r9_the_name_guard_is_not_quadratic_when_every_module_may_reach_every_file() {
    // Each module has a relative import that names no file, so each may reach any file; every module declares the
    // same names, so only their own spellings are left.
    let (few, many) =
        (same_names(600, "import './missing'\n", 0), same_names(6000, "import './missing'\n", 0));
    let (small, large) = (host(few.path(), WORKER).0, host(many.path(), WORKER).0);
    assert_eq!(call_in(&large, 300).unwrap()["exports"].as_array().unwrap().len(), 12_000);
    assert_not_quadratic(&small, &large);
}

fn link(dir: &Path, importer: &str, imported: &str, line: u32) {
    link_as(dir, importer, imported, line, "imports_from");
}

fn link_as(dir: &Path, importer: &str, imported: &str, line: u32, relation: &str) {
    let graph = dir.join(DEFAULT_CODE_GRAPH);
    let mut value: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
    value["edges"].as_array_mut().unwrap().push(json!({
        "source": format!("f_{importer}"), "target": format!("f_{imported}"), "relation": relation,
        "source_file": importer, "source_location": format!("L{line}")
    }));
    fs::write(&graph, serde_json::to_vec(&value).unwrap()).unwrap();
    File::options().write(true).open(&graph).unwrap().set_modified(later(60)).unwrap();
}

/// `a.ts` is used by `b.ts` through a namespace, which is a statement of `b.ts` the graph records.
fn namespace_user() -> Vec<(String, String)> {
    vec![
        ("a.ts".to_owned(), "export const value = 1\n".to_owned()),
        (
            "b.ts".to_owned(),
            "export const value = 2\nimport * as ns from './a'\nconsole.log(ns.value)\n".to_owned(),
        ),
        ("c.ts".to_owned(), "export const value = 3\n".to_owned()),
    ]
}

fn reasons_of(result: &Value, file: &str) -> Value {
    result["uncertain"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["file"] == file)
        .map_or(json!(null), |u| u["reasons"].clone())
}

#[test]
fn r10_a_death_that_is_not_the_files_is_not_remembered() {
    for mode in ["truncate", "closein", "exit0"] {
        let dir = project(&namespace_user());
        link(dir.path(), "b.ts", "a.ts", 2);
        let (healthy, _) = self::host(dir.path(), WORKER);
        let expected = call_in(&healthy, 60).unwrap();
        assert_ne!(status_of(&expected, "a.ts:value"), json!("unreferenced"), "{mode}: {expected}");
        let flag_dir = tempfile::tempdir().unwrap();
        let flag = flag_dir.path().join("faulty");
        fs::write(&flag, "").unwrap();
        let (_keep, helper) = flagged_as(&flag, mode);
        let (host, provider) = self::host(dir.path(), &helper);
        let first = call_in(&host, 60).unwrap();
        assert_eq!((provider.parser_requests(), provider.parser_crashes()), (3, 1), "{mode}");
        // The importer that could not be read leaves what it imports uncertain, not unused.
        assert_ne!(status_of(&first, "a.ts:value"), json!("unreferenced"), "{mode}: {first}");
        fs::remove_file(&flag).unwrap();
        let second = call_in(&host, 60).unwrap();
        assert_eq!(second, expected, "{mode}");
        assert_eq!(
            provider.parser_requests(),
            4,
            "{mode}: only the file that was not read is asked for again"
        );
        let graph = dir.path().join(DEFAULT_CODE_GRAPH);
        File::options().write(true).open(&graph).unwrap().set_modified(later(120)).unwrap();
        assert_eq!(call_in(&host, 60).unwrap(), expected, "{mode}");
        assert_eq!(
            (provider.parser_requests(), provider.parser_crashes()),
            (7, 1),
            "{mode}: nothing is remembered"
        );
    }
}

#[test]
fn r10_replies_cut_short_three_times_in_a_row_are_not_remembered() {
    let dir = project(&namespace_user());
    link(dir.path(), "b.ts", "a.ts", 2);
    let (healthy, _) = self::host(dir.path(), WORKER);
    let expected = call_in(&healthy, 60).unwrap();
    let flag_dir = tempfile::tempdir().unwrap();
    let flag = flag_dir.path().join("faulty");
    fs::write(&flag, "").unwrap();
    let (_keep, helper) = flagged_as(&flag, "truncate-all");
    let (host, provider) = self::host(dir.path(), &helper);
    let err = call_in(&host, 60).unwrap_err();
    assert_eq!(code_of(&err), "parser_failed", "{err:?}");
    assert_eq!((provider.parser_requests(), provider.parser_crashes()), (3, 3));
    fs::remove_file(&flag).unwrap();
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    File::options().write(true).open(&graph).unwrap().set_modified(later(120)).unwrap();
    assert_eq!(call_in(&host, 60).unwrap(), expected);
    assert_eq!(provider.parser_requests(), 6, "all three files are read again");
}

#[test]
fn r10_a_file_that_failed_makes_what_the_graph_says_it_imports_uncertain() {
    let build = |parens: usize, linked: bool| {
        let mut files = namespace_user();
        files[1].1 = format!(
            "export const value = 2\nimport * as ns from './a'\nconsole.log(Object.values(ns)[0])\n// {}\n",
            "(".repeat(parens)
        );
        let dir = project(&files);
        if linked {
            link(dir.path(), "b.ts", "a.ts", 2);
        }
        let (host, _) = self::host(dir.path(), WORKER);
        let exports = call_in(&host, 60).unwrap();
        let cancel = AtomicBool::new(false);
        let references = host
            .call(
                "code.references",
                json!({ "symbol": "a.ts:value" }),
                &CallContext::new(Instant::now() + Duration::from_secs(60), &cancel),
            )
            .unwrap();
        (exports, references)
    };
    let (read, read_refs) = build(512, true);
    assert_eq!(status_of(&read, "a.ts:value"), json!("uncertain"), "{read}");
    assert_eq!(reasons_of(&read, "a.ts"), json!(["namespace_import"]), "{read}");
    let (failed, failed_refs) = build(513, true);
    assert_eq!(status_of(&failed, "a.ts:value"), json!("uncertain"), "{failed}");
    assert_eq!(reasons_of(&failed, "a.ts"), json!(["importer_unparsed"]), "{failed}");
    assert_eq!(reasons_of(&failed, "b.ts"), json!(["parse_error"]), "{failed}");
    assert!(
        failed_refs.to_string().contains("importer_unparsed"),
        "references say nothing of the failed importer: {failed_refs}"
    );
    assert!(read_refs.to_string().contains("namespace_import"), "{read_refs}");
    // The graph does not record the import, but the text of the failed file names `./a`: the scan of its text
    // makes it an importer all the same (see the r11 tests for what that finds and what it leaves alone).
    let (unrecorded, _) = build(513, false);
    assert_eq!(status_of(&unrecorded, "a.ts:value"), json!("uncertain"), "{unrecorded}");
    assert_eq!(reasons_of(&unrecorded, "a.ts"), json!(["importer_unparsed"]), "{unrecorded}");
}

#[test]
fn r10_the_name_guard_is_not_quadratic_when_the_few_files_that_count_sort_last() {
    // Every module reaches every file and binds the names; the 65 files that spell `value` without binding it
    // come last, and are all that counts.
    let (few, many) =
        (same_names(600, "import './missing'\n", 65), same_names(6000, "import './missing'\n", 65));
    let (small, large) = (host(few.path(), WORKER).0, host(many.path(), WORKER).0);
    assert_eq!(call_in(&large, 300).unwrap()["exports"].as_array().unwrap().len(), 12_065);
    assert_not_quadratic(&small, &large);
}

/// Calls `code.exports` on a project whose `b.ts` is `text`, with the nesting that makes the parser refuse it.
fn exports_with_failed_b(text: &str, link_to_a: Option<&str>) -> Value {
    let mut files = namespace_user();
    files[1].1 = format!("export const value = 2\n{text}\n// {}\n", "(".repeat(513));
    let dir = project(&files);
    if let Some(relation) = link_to_a {
        link_as(dir.path(), "b.ts", "a.ts", 2, relation);
    }
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap()
}

#[test]
fn r11_a_failed_importer_that_the_graph_records_as_dynamic_reports_both_reasons() {
    let result = exports_with_failed_b("import(name)", Some("dynamic_import"));
    assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{result}");
    assert_eq!(reasons_of(&result, "a.ts"), json!(["dynamic_import", "importer_unparsed"]), "{result}");
    // And one that is also unresolved says that too.
    let result = exports_with_failed_b("import x from 'some-package'", Some("imports_from"));
    assert_eq!(reasons_of(&result, "a.ts"), json!(["importer_unparsed"]), "{result}");
}

#[test]
fn r11_a_failed_file_may_import_what_its_text_names_though_the_graph_has_no_edge() {
    for (text, why) in [
        ("import('./a', { with: {} })", "dynamic import with options"),
        ("const a = require('./a')", "require"),
        ("const a = require(\"./a.ts\")", "require with an extension"),
        ("import(`./a`)", "template"),
    ] {
        let result = exports_with_failed_b(text, None);
        assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{why}: {result}");
        assert_eq!(reasons_of(&result, "a.ts"), json!(["importer_unparsed"]), "{why}: {result}");
        assert_eq!(reasons_of(&result, "b.ts"), json!(["parse_error"]), "{why}: {result}");
        // What the failed file does not name stays unreferenced.
        assert_eq!(status_of(&result, "c.ts:value"), json!("unreferenced"), "{why}: {result}");
    }
    // With the file read (512), the parser sees the same statement and says what it is.
    let mut files = namespace_user();
    files[1].1 = format!("export const value = 2\nimport('./a', {{ with: {{}} }})\n// {}\n", "(".repeat(512));
    let dir = project(&files);
    let (host, _) = self::host(dir.path(), WORKER);
    let read = call_in(&host, 60).unwrap();
    assert_eq!(reasons_of(&read, "a.ts"), json!(["dynamic_import"]), "{read}");
    // A failed file that names nothing that is a file of the project leaves every export alone.
    let result = exports_with_failed_b("import('./nowhere'); require('left-pad'); const s = 'x'", None);
    assert_eq!(status_of(&result, "a.ts:value"), json!("unreferenced"), "{result}");
    assert_eq!(status_of(&result, "c.ts:value"), json!("unreferenced"), "{result}");
}

#[test]
fn r11_what_a_failed_file_may_name_is_found_in_bounded_time_whatever_the_text() {
    // Quotes without end, quotes in comments and a megabyte of one character: the scan answers and ends.
    let hostile = format!("{}\n{}\n{}", "'".repeat(1 << 20), "`\"'".repeat(1 << 18), "\\".repeat(1 << 19));
    let started = Instant::now();
    let result = exports_with_failed_b(&hostile, None);
    assert_eq!(reasons_of(&result, "b.ts"), json!(["parse_error"]), "{result}");
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
}

#[test]
fn r11_an_answer_too_large_to_take_is_a_file_that_cannot_be_read_not_a_crash() {
    let mut files = namespace_user();
    files[1].1 = format!("{}// OVERSIZE\n", files[1].1);
    files.push(("d.ts".to_owned(), "export const value = 4\n// OVERSIZE d\n".to_owned()));
    files.push(("e.ts".to_owned(), "export const value = 5\n// OVERSIZE e\n".to_owned()));
    let dir = project(&files);
    link(dir.path(), "b.ts", "a.ts", 2);
    let flag_dir = tempfile::tempdir().unwrap();
    let flag = flag_dir.path().join("faulty");
    fs::write(&flag, "").unwrap();
    let (_keep, helper) = flagged_as(&flag, "tiny");
    let (host, provider) = self::host(dir.path(), &helper);
    // Three such files in a row are not a parser that dies.
    let result = call_in(&host, 60).unwrap();
    assert_eq!(provider.parser_crashes(), 0);
    for file in ["b.ts", "d.ts", "e.ts"] {
        assert_eq!(reasons_of(&result, file), json!(["parse_error"]), "{file}: {result}");
    }
    assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{result}");
    assert_eq!(reasons_of(&result, "a.ts"), json!(["importer_unparsed"]), "{result}");
    assert_eq!(status_of(&result, "c.ts:value"), json!("unreferenced"), "{result}");
    // The answer is the file's, kept like any other: nothing is asked of the worker again.
    let asked = provider.parser_requests();
    call_in(&host, 60).unwrap();
    assert_eq!(provider.parser_requests(), asked);
}

#[test]
fn r11_waiting_for_a_helper_that_is_alive_ends_with_the_call() {
    // The unfixed wait is 300 ms past the cutoff on every try; a busy machine delays one try by more than that
    // only now and then, so a try that meets the bound is enough.
    for kind in ["deadline", "cancel", "stop"] {
        let mut lates = Vec::new();
        for _try in 0..6 {
            let dir = project(&namespace_user());
            let flag_dir = tempfile::tempdir().unwrap();
            let flag = flag_dir.path().join("faulty");
            fs::write(&flag, "").unwrap();
            // The first reply is cut short and the helper stays alive: the call waits to see whether it exits.
            let (_keep, helper) = flagged_as(&flag, "truncate-all");
            let (host, provider) = self::host(dir.path(), &helper);
            let cutoff = Duration::from_millis(150);
            let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(false));
            let started = Instant::now();
            let deadline =
                if kind == "deadline" { started + cutoff } else { started + Duration::from_secs(60) };
            let ctx = CallContext { deadline, cancel: &cancel, stop: Some(&stop), seq: None };
            let err = thread::scope(|scope| {
                scope.spawn(|| {
                    thread::sleep(cutoff);
                    match kind {
                        "cancel" => cancel.store(true, Ordering::SeqCst),
                        "stop" => stop.store(true, Ordering::SeqCst),
                        _ => {}
                    }
                });
                host.call("code.exports", json!({}), &ctx).unwrap_err()
            });
            let late = started.elapsed().saturating_sub(cutoff);
            assert!(err.message.contains("stopped"), "{kind}: {err:?}");
            lates.push(late);
            if late >= Duration::from_millis(100) {
                continue;
            }
            assert_eq!(provider.parser_requests(), 1, "{kind}: the helper was asked");
            // Nothing is remembered of the file: once the helper is well, it is asked for every file.
            fs::remove_file(&flag).unwrap();
            let _ = call_in(&host, 60).unwrap();
            assert_eq!(provider.parser_requests(), 4, "{kind}");
            assert_eq!(provider.parser_crashes(), 0, "{kind}");
            break;
        }
        assert!(
            lates.iter().any(|l| *l < Duration::from_millis(100)),
            "{kind}: returned {lates:?} after the cutoff"
        );
    }
}

#[test]
fn r12_a_package_subpath_of_any_length_up_to_the_bound_is_found_in_a_failed_file() {
    for length in [20, 214, 215, 230, 512] {
        let spec = format!("@pkg/lib/{}", "x".repeat(length - "@pkg/lib/".len()));
        assert_eq!(spec.len(), length);
        let dir = named(&[("a.ts", "value"), ("b.ts", "other")]);
        fs::write(dir.path().join("package.json"), r#"{ "name": "@pkg/lib" }"#).unwrap();
        // `b.ts` is unreadable, spells `value` without binding it, and names a package that is the project.
        fs::write(
            dir.path().join("b.ts"),
            format!("import x from \"{spec}\"\nconsole.log(value)\n// {}\n", "(".repeat(513)),
        )
        .unwrap();
        let (host, _) = self::host(dir.path(), WORKER);
        let result = call_in(&host, 60).unwrap();
        assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{length}: {result}");
    }
}

/// A helper that is the faulty worker in `mode` (`die-on-gate`, `hello-on-gate`) while `flag` exists, with `gate` as
/// the file it waits for.
fn gated(flag: &Path, gate: &Path, mode: &str) -> (TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("helper.sh");
    let script = format!(
        "#!/bin/sh\nif [ -e {} ]; then exec {FAULTY} \"$@\" {mode} {}; else exec {WORKER} \"$@\"; fi\n",
        flag.display(),
        gate.display()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let text = path.to_str().unwrap().to_owned();
    (dir, text)
}

/// Waits until `ready` holds, for at most five seconds; `false` when it did not.
fn within_five_seconds(ready: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready() {
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

/// Runs `code.exports` with the call held by the provider at `at` (see `CodeProvider::hold_call`). `before` runs
/// on another thread first, while the helper is where the test needs it; once the call is held there, the call is
/// ended the way `kind` says and the hold ends with it, so the code after the hold sees a call that is over.
fn call_ended_at(
    host: &Arc<ToolHost>,
    provider: &Arc<CodeProvider>,
    at: HoldAt,
    kind: &str,
    before: impl FnOnce() + Send,
) -> (HostError, bool) {
    provider.hold_call(Some(at));
    let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let started = Instant::now();
    // The deadline is far enough for the helper to start and be asked, whatever the machine is doing.
    let deadline = started + Duration::from_secs(if kind == "deadline" { 2 } else { 60 });
    let ctx = CallContext { deadline, cancel: &cancel, stop: Some(&stop), seq: None };
    thread::scope(|scope| {
        let ender = scope.spawn(|| {
            before();
            if !within_five_seconds(|| provider.call_is_held()) {
                // Let the call end whatever happens, so that the test fails and does not hang.
                cancel.store(true, Ordering::SeqCst);
                return false;
            }
            match kind {
                "cancel" => cancel.store(true, Ordering::SeqCst),
                "stop" => stop.store(true, Ordering::SeqCst),
                _ => {}
            }
            true
        });
        let err = host.call("code.exports", json!({}), &ctx).unwrap_err();
        (err, ender.join().unwrap())
    })
}

#[test]
fn r12_an_exit_that_comes_after_the_call_was_stopped_is_not_the_files() {
    for kind in ["deadline", "cancel", "stop"] {
        let dir = project(&namespace_user());
        let flag_dir = tempfile::tempdir().unwrap();
        let flag = flag_dir.path().join("faulty");
        let gate = flag_dir.path().join("gate");
        fs::write(&flag, "").unwrap();
        let (_keep, helper) = gated(&flag, &gate, "die-on-gate");
        let (host, provider) = self::host(dir.path(), &helper);
        // The helper is let go once the request is out; the call is held when it looks for the cause of the exit,
        // and is stopped only then, so that the exit is always seen before the stop and judged after it.
        let (err, held) = call_ended_at(&host, &provider, HoldAt::Exit, kind, || {
            assert!(
                within_five_seconds(|| provider.parser_requests() > 0),
                "the helper was not asked in time"
            );
            fs::write(&gate, "").unwrap();
        });
        assert!(held, "{kind}: the call was never held at the exit");
        assert!(err.message.contains("stopped"), "{kind}: {err:?}");
        assert_eq!(provider.parser_requests(), 1, "{kind}");
        provider.hold_call(None);
        fs::remove_file(&flag).unwrap();
        let _ = call_in(&host, 60).unwrap();
        assert_eq!(provider.parser_requests(), 4, "{kind}: the file was remembered as one that kills");
    }
}

#[test]
fn r13_a_call_that_ends_while_the_helper_starts_sends_it_no_request() {
    for kind in ["deadline", "cancel", "stop"] {
        let dir = project(&namespace_user());
        let (host, provider) = self::host(dir.path(), WORKER);
        let (err, held) = call_ended_at(&host, &provider, HoldAt::Start, kind, || {});
        assert!(held, "{kind}: the call was never held after the start");
        assert!(err.message.contains("stopped"), "{kind}: {err:?}");
        assert_eq!(provider.parser_requests(), 0, "{kind}: a request went to a helper nobody waits for");
    }
}

/// `code.exports` of a project whose `b.ts` is unreadable and holds `body`.
fn failed_b(body: &str) -> Value {
    exports_with_failed_b(body, None)
}

#[test]
fn r14_what_a_failed_file_may_name_does_not_depend_on_quotes_lines_or_length() {
    // A path of exactly `length` bytes that ends in `a` and means `./a`: `./` segments and, for an even length, a
    // doubled slash.
    let path_of = |length: usize| {
        let path = if length % 2 == 1 {
            format!("{}a", "./".repeat((length - 1) / 2))
        } else {
            format!("{}/a", "./".repeat((length - 2) / 2))
        };
        assert_eq!(path.len(), length);
        path
    };
    let import = |path: &str| {
        format!("const ns = await import('{path}', {{with:{{}}}}); console.log(Object.values(ns));")
    };
    // Two halves of a template that is `length` bytes with its line break.
    let split = |length: usize, newline: &str| {
        let first = "./".repeat(128);
        let rest = length - newline.len() - first.len();
        let second = path_of(rest);
        let text = format!("{first}{newline}{second}");
        assert_eq!(text.len(), length);
        format!("await import(`{text}`, {{with:{{}}}})")
    };
    let cases: Vec<(String, String)> = vec![
        ("a regex with an apostrophe before it".into(), format!("const q = /'/; {}", import(&path_of(512)))),
        ("an apostrophe in a comment".into(), format!("/* don't */ {}", import(&path_of(512)))),
        ("a string with a newline escape".into(), format!("const n = '\\n'; {}", import(&path_of(512)))),
        (
            "an apostrophe in an earlier template".into(),
            format!("const t = `it's\nmore`; {}", import(&path_of(512))),
        ),
        ("a template split by a line feed".into(), "await import(`./a.\nts`, {with:{}})".into()),
        (
            "a template split by a carriage return and a line feed".into(),
            "await import(`./a.\r\nts`, {with:{}})".into(),
        ),
        ("a template of 514 bytes over two lines".into(), split(514, "\n")),
        ("a template of 514 bytes over two lines (CRLF)".into(), split(514, "\r\n")),
        (
            "a path of 512 bytes, with carriage returns around".into(),
            format!("\r\n{}\r\n", import(&path_of(512))),
        ),
        ("a path of 513 bytes".into(), import(&path_of(513))),
        ("a bare carriage return before it".into(), format!("const s = '\r{}", import(&path_of(512)))),
    ];
    for (why, text) in cases {
        let result = failed_b(&text);
        assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{why}: {result}");
        assert_eq!(reasons_of(&result, "a.ts"), json!(["importer_unparsed"]), "{why}: {result}");
        assert_eq!(status_of(&result, "c.ts:value"), json!("unreferenced"), "{why}: {result}");
    }
}

#[test]
fn r14_a_failed_file_may_name_a_directory_the_project_or_a_stem_of_punctuation() {
    // `import('.')` names the index of the directory, by no word.
    let dir = project(&[
        ("d/index.ts".to_owned(), "export const value = 1\n".to_owned()),
        ("x.ts".to_owned(), format!("import('..')\nexport const other = 2\n// {}\n", "(".repeat(513))),
        ("z.ts".to_owned(), "export const third = 3\n".to_owned()),
    ]);
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&result, "d/index.ts:value"), json!("uncertain"), "{result}");
    assert_eq!(reasons_of(&result, "d/index.ts"), json!(["importer_unparsed"]), "{result}");
    // A file named by punctuation only is spelled by every file.
    let dir = project(&[
        ("src/---.ts".to_owned(), "export const value = 1\n".to_owned()),
        ("x.ts".to_owned(), format!("export const other = 2\n// {}\n", "(".repeat(513))),
    ]);
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    assert_eq!(reasons_of(&result, "src/---.ts"), json!(["importer_unparsed"]), "{result}");
    // The package name of the project, with a subpath that is no word of any file.
    let dir = named(&[("a.ts", "value"), ("b.ts", "other")]);
    fs::write(dir.path().join("package.json"), r#"{ "name": "@pkg/lib" }"#).unwrap();
    fs::write(
        dir.path().join("b.ts"),
        format!("import x from '@pkg/lib/feature'\nexport const other = 1\n// {}\n", "(".repeat(513)),
    )
    .unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{result}");
    assert_eq!(reasons_of(&result, "a.ts"), json!(["importer_unparsed"]), "{result}");
}

#[test]
fn r14_the_reasons_a_result_can_give_are_in_its_schema() {
    // A reason that the code gives and the schema leaves out is a result the model's types call impossible.
    let source = include_str!("../src/code/mod.rs");
    for reason in
        ["dynamic_import", "namespace_import", "unresolved_import", "ambiguous_import", "importer_unparsed"]
    {
        assert!(source.contains(&format!("\"{reason}\",")), "{reason}");
    }
    assert!(!source.contains("importer_unscanned"));
}

/// A failed file: `text`, then the comment that the parser cannot read.
fn unreadable(text: &str) -> String {
    format!("{text}\n// {}\n", "(".repeat(513))
}

/// `code.exports` of a project of `files`: the status of `symbol` and the reasons of `file`.
fn verdict(files: &[(&str, String)], symbol: &str, file: &str) -> (Value, Value) {
    let files: Vec<(String, String)> = files.iter().map(|(f, t)| ((*f).to_owned(), t.clone())).collect();
    let dir = project(&files);
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    (status_of(&result, symbol), reasons_of(&result, file))
}

#[test]
fn r15_a_declaration_file_is_imported_without_its_d() {
    for (declaration, spelled) in [
        ("protocol.d.ts", "./protocol"),
        ("protocol.d.ts", "./protocol.js"),
        ("protocol.d.mts", "./protocol.mjs"),
        ("protocol.d.cts", "./protocol.cjs"),
        ("kid/index.d.ts", "./kid"),
    ] {
        let caller =
            unreadable(&format!("import type {{ Protocol }} from '{spelled}'\nconst pending: Protocol = x"));
        let (status, reasons) = verdict(
            &[(declaration, "export const value = 1\n".into()), ("caller.ts", caller)],
            &format!("{declaration}:value"),
            declaration,
        );
        assert_eq!(
            (status, reasons),
            (json!("uncertain"), json!(["importer_unparsed"])),
            "{declaration} as {spelled}"
        );
    }
}

#[test]
fn r15_a_name_of_any_length_is_a_name() {
    let long = "q".repeat(129);
    let japanese = "日本語".repeat(15);
    let directory = format!("{}/index.ts", "d".repeat(200));
    for (file, spelled) in [
        (format!("{long}.ts"), format!("./{long}")),
        (format!("{japanese}.ts"), format!("./{japanese}")),
        (directory, format!("./{}", "d".repeat(200))),
    ] {
        let caller = unreadable(&format!("require('{spelled}')"));
        let (status, reasons) = verdict(
            &[(&file, "export const value = 1\n".into()), ("caller.ts", caller)],
            &format!("{file}:value"),
            &file,
        );
        assert_eq!((status, reasons), (json!("uncertain"), json!(["importer_unparsed"])), "{}", file.len());
    }
}

#[test]
fn r15_a_path_that_ends_in_dots_may_be_the_index_of_a_directory() {
    for spelled in ["./kid/..", "./kid/../", "../x/..", ".", "./kid/./.."] {
        let caller = unreadable(&format!("const m = require(`{spelled}`)"));
        let (status, reasons) = verdict(
            &[("nested/index.js", "export const value = 1\n".into()), ("nested/caller.cjs", caller)],
            "nested/index.js:value",
            "nested/index.js",
        );
        assert_eq!((status, reasons), (json!("uncertain"), json!(["importer_unparsed"])), "{spelled}");
    }
}

#[test]
fn r15_names_are_compared_without_regard_to_case() {
    for (file, spelled) in
        [("parseURL.ts", "./parseurl"), ("group/Index.ts", "./group"), ("lower.ts", "./LOWER")]
    {
        let (status, reasons) = verdict(
            &[
                (file, "export const value = 1\n".into()),
                ("caller.ts", unreadable(&format!("import('{spelled}')"))),
            ],
            &format!("{file}:value"),
            file,
        );
        assert_eq!(
            (status, reasons),
            (json!("uncertain"), json!(["importer_unparsed"])),
            "{file} as {spelled}"
        );
    }
}

#[test]
fn r15_a_package_name_that_cannot_be_read_or_spelled_is_any_name() {
    let caller = |text: &str| unreadable(text);
    // A name of punctuation only, imported through `exports`.
    let dir = named(&[("a.ts", "value"), ("b.ts", "other")]);
    fs::write(dir.path().join("package.json"), r#"{ "name": "---" }"#).unwrap();
    fs::write(dir.path().join("b.ts"), caller("import x from '---/api'")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "a.ts:value"), json!("uncertain"));
    // A manifest with a byte order mark.
    let dir = named(&[("a.ts", "value"), ("b.ts", "other")]);
    fs::write(dir.path().join("package.json"), "\u{feff}{ \"name\": \"@pkg/lib\" }").unwrap();
    fs::write(dir.path().join("b.ts"), caller("import x from '@pkg/lib/feature'")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "a.ts:value"), json!("uncertain"));
    // A manifest of more than ader reads: it may name the project by anything.
    let dir = named(&[("a.ts", "value"), ("b.ts", "other")]);
    let manifest = format!("{{ \"name\": \"somewhere-else\", \"pad\": \"{}\" }}", "x".repeat(8_000_000));
    fs::write(dir.path().join("package.json"), manifest).unwrap();
    fs::write(dir.path().join("b.ts"), caller("import x from '@pkg/lib/feature'")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{result}");
    // A manifest that is readable and names nothing the failed file spells leaves the export alone.
    let dir = named(&[("a.ts", "value"), ("b.ts", "other")]);
    fs::write(dir.path().join("package.json"), r#"{ "name": "somewhere-else" }"#).unwrap();
    fs::write(dir.path().join("b.ts"), caller("import x from '@pkg/lib/feature'")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "a.ts:value"), json!("unreferenced"));
}

#[test]
fn r15_a_name_split_by_what_a_specifier_ignores_is_one_name() {
    // A URL drops tabs and line breaks, and a backslash that continues a line is no part of the string.
    for (spelled, why) in [
        ("./foo\nbar.mjs", "a line feed"),
        ("./foo\r\nbar.mjs", "a carriage return and a line feed"),
        ("./foo\tbar.mjs", "a tab"),
        ("./foo\\\nbar.mjs", "a continued line"),
        ("./fo\no\nbar.mjs", "several breaks"),
    ] {
        let (status, reasons) = verdict(
            &[
                ("foobar.mjs", "export const value = 1\n".into()),
                ("caller.mjs", unreadable(&format!("import(`{spelled}`)"))),
            ],
            "foobar.mjs:value",
            "foobar.mjs",
        );
        assert_eq!((status, reasons), (json!("uncertain"), json!(["importer_unparsed"])), "{why}");
    }
}

#[test]
fn r15_a_released_hold_is_not_held_and_a_later_call_is_served() {
    let dir = project(&namespace_user());
    let (host, provider) = self::host(dir.path(), WORKER);
    let (err, held) = call_ended_at(&host, &provider, HoldAt::Start, "cancel", || {});
    assert!(held && err.message.contains("stopped"), "{err:?}");
    assert!(!provider.call_is_held(), "the hold was released with the call");
    provider.hold_call(None);
    assert_eq!(call_in(&host, 60).unwrap()["exports"].as_array().unwrap().len(), 3);
    assert!(!provider.call_is_held());
}

#[test]
fn r15_matching_failed_files_does_not_grow_with_files_times_failed_files() {
    // Many files, a tenth of them unreadable; every other file names one of the failed ones by its own word.
    let many_files = |count: usize| {
        let text = |i: usize| match i % 10 {
            0 => unreadable(&format!("import('./m{}')", i + 1)),
            _ => format!("export const v{i} = {i}\n"),
        };
        project(&(0..count).map(|i| (format!("m{i}.ts"), text(i))).collect::<Vec<_>>())
    };
    let (few, many) = (many_files(1200), many_files(12_000));
    let (small, large) = (host(few.path(), WORKER).0, host(many.path(), WORKER).0);
    let exports = call_in(&large, 600).unwrap()["exports"].as_array().unwrap().len();
    assert!(exports >= 10_800, "{exports}");
    assert_not_quadratic(&small, &large);
}

/// [`verdict`] for a project that also has the plain files `extra` (a tsconfig, a manifest).
fn verdict_with(
    extra: &[(&str, &str)],
    files: &[(&str, String)],
    symbol: &str,
    file: &str,
) -> (Value, Value) {
    let files: Vec<(String, String)> = files.iter().map(|(f, t)| ((*f).to_owned(), t.clone())).collect();
    let dir = project(&files);
    for (name, text) in extra {
        fs::create_dir_all(dir.path().join(name).parent().unwrap()).unwrap();
        fs::write(dir.path().join(name), text).unwrap();
    }
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    (status_of(&result, symbol), reasons_of(&result, file))
}

fn uncertain_by_failed_importer() -> (Value, Value) {
    (json!("uncertain"), json!(["importer_unparsed"]))
}

#[test]
fn r16_a_path_that_ends_in_dots_and_any_number_of_slashes_may_be_an_index() {
    for (spelled, caller) in [
        (".//", "nested/caller.cjs"),
        (".///", "nested/caller.cjs"),
        ("..//", "nested/sub/caller.cjs"),
        ("..///", "nested/sub/caller.cjs"),
        ("./sub/..//", "nested/caller.cjs"),
    ] {
        let (status, reasons) = verdict(
            &[
                ("nested/index.js", "export const value = 1\n".into()),
                (caller, unreadable(&format!("const m = require(`{spelled}`)"))),
            ],
            "nested/index.js:value",
            "nested/index.js",
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{spelled} from {caller}");
    }
}

#[test]
fn r16_module_suffixes_name_a_file_without_them() {
    // A tsconfig with comments and a trailing comma, as TypeScript reads it.
    let tsconfig = "{ // platform files\n  \"compilerOptions\": { \"moduleSuffixes\": [\".ios\", \"\",], /* more */ }\n}\n";
    for (config, file, spelled) in [
        ("tsconfig.json", "Button.ios.ts", "./Button"),
        ("jsconfig.json", "Button.ios.ts", "./Button"),
        ("tsconfig.json", "ui/index.ios.ts", "./ui"),
    ] {
        let (status, reasons) = verdict_with(
            &[(config, tsconfig)],
            &[
                (file, "export const value = 1\n".into()),
                ("caller.ts", unreadable(&format!("import('{spelled}')"))),
            ],
            &format!("{file}:value"),
            file,
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{config}: {file} as {spelled}");
    }
    // Without the setting the suffix is part of the name, and nothing names this file.
    let (status, _) = verdict(
        &[
            ("Button.ios.ts", "export const value = 1\n".into()),
            ("caller.ts", unreadable("import('./Button')")),
        ],
        "Button.ios.ts:value",
        "Button.ios.ts",
    );
    assert_eq!(status, json!("unreferenced"));
}

#[test]
fn r16_a_declaration_of_a_file_that_is_not_script_is_imported_with_its_extension() {
    for (file, spelled) in [
        ("styles.d.css.ts", "./styles.css"),
        ("data.d.json.mts", "./data.json"),
        ("sheet.d.css.cts", "./sheet.css"),
        ("Styles.D.CSS.ts", "./styles.css"),
    ] {
        let (status, reasons) = verdict(
            &[
                (file, "export const value = 1\n".into()),
                ("caller.ts", unreadable(&format!("import '{spelled}'"))),
            ],
            &format!("{file}:value"),
            file,
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{file} as {spelled}");
    }
}

#[test]
fn r16_a_continued_line_of_any_kind_and_a_break_inside_dots_are_ignored() {
    for (spelled, why) in [
        ("./foo\\\u{2028}bar.mjs", "a backslash and U+2028"),
        ("./foo\\\u{2029}bar.mjs", "a backslash and U+2029"),
    ] {
        let (status, reasons) = verdict(
            &[
                ("foobar.mjs", "export const value = 1\n".into()),
                ("caller.mjs", unreadable(&format!("import(`{spelled}`)"))),
            ],
            "foobar.mjs:value",
            "foobar.mjs",
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{why}");
    }
    for (spelled, why) in [
        (".\\\n/", "a continued line"),
        (".\n/", "a line feed"),
        (".\t/", "a tab"),
        ("..\\\u{2028}/", "U+2028"),
    ] {
        let (status, reasons) = verdict(
            &[
                ("nested/index.js", "export const value = 1\n".into()),
                ("nested/sub/caller.cjs", unreadable(&format!("require(`{spelled}`)"))),
                ("nested/other/caller.cjs", unreadable("1")),
            ],
            "nested/index.js:value",
            "nested/index.js",
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{why}");
    }
}

#[test]
fn r16_names_are_compared_in_normal_form_and_by_full_case_folding() {
    let nfc = "caf\u{e9}";
    let nfd = "cafe\u{301}";
    for (file, spelled, why) in [
        (format!("{nfc}.ts"), format!("./{nfd}"), "NFC file, NFD import"),
        (format!("{nfd}.ts"), format!("./{nfc}"), "NFD file, NFC import"),
        ("\u{130}zmir.ts".to_owned(), "./i\u{307}zmir".to_owned(), "dotted capital I, decomposed"),
        ("i\u{307}zmir.ts".to_owned(), "./\u{130}ZMIR".to_owned(), "decomposed, dotted capital I"),
        ("Stra\u{df}e.ts".to_owned(), "./STRASSE".to_owned(), "sharp s, SS"),
        ("strasse.ts".to_owned(), "./Stra\u{df}e".to_owned(), "ss, sharp s"),
        ("a\u{3c2}.ts".to_owned(), "./a\u{3c3}".to_owned(), "final sigma, sigma"),
        ("a\u{3c3}.ts".to_owned(), "./A\u{3a3}".to_owned(), "sigma, capital sigma"),
    ] {
        let (status, reasons) = verdict(
            &[
                (&file, "export const value = 1\n".into()),
                ("caller.ts", unreadable(&format!("import('{spelled}')"))),
            ],
            &format!("{file}:value"),
            &file,
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{why}");
    }
}

#[test]
fn r16_a_config_that_cannot_be_parsed_may_name_the_project_by_anything() {
    for config in ["tsconfig.json", "jsconfig.json"] {
        let (status, reasons) = verdict_with(
            &[(config, "{\"")],
            &[("a.ts", "export const value = 1\n".into()), ("b.ts", unreadable("import x from 'left-pad'"))],
            "a.ts:value",
            "a.ts",
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{config}");
        // The same file written as the tools write it leaves a failed file that names nothing alone.
        let (status, _) = verdict_with(
            &[(config, "{ /* ok */ \"compilerOptions\": { \"strict\": true, }, }")],
            &[("a.ts", "export const value = 1\n".into()), ("b.ts", unreadable("import x from 'left-pad'"))],
            "a.ts:value",
            "a.ts",
        );
        assert_eq!(status, json!("unreferenced"), "{config}");
    }
}

#[test]
fn r17_a_folded_name_is_joined_from_the_raw_text() {
    // `cafe`, a continuation, then a combining acute accent spell `café` only once the pieces are joined and normalized.
    for spelled in ["./cafe\\\n\u{301}.mjs", "./cafe\t\u{301}.mjs", "./cafe\\\r\n\u{301}.mjs"] {
        let (status, reasons) = verdict(
            &[
                ("caf\u{e9}.mjs", "export const value = 42\n".into()),
                ("caller.mjs", unreadable(&format!("import('{spelled}')"))),
            ],
            "caf\u{e9}.mjs:value",
            "caf\u{e9}.mjs",
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{spelled:?}");
    }
}

const SUFFIXES: &str = "{\"compilerOptions\":{\"moduleSuffixes\":[\".ios\",\"\"]}}";

/// The status of `symbol` in a project of `files` and `extra` (which the graph does not know).
fn used(files: &[(&str, &str)], extra: &[(&str, &str)], symbol: &str) -> Value {
    let files: Vec<(&str, String)> = files.iter().map(|(f, t)| (*f, (*t).to_owned())).collect();
    verdict_with(extra, &files, symbol, "").0
}

#[test]
fn r17_a_suffixed_file_is_the_one_an_import_resolves_to() {
    let target = "export const value = 1\n";
    let caller = "import { value } from './Button'\nexport const other = value\n";
    let config = [("tsconfig.json", SUFFIXES)];
    assert_eq!(
        used(&[("Button.ios.ts", target), ("caller.ts", caller)], &config, "Button.ios.ts:value"),
        json!("used")
    );
    let native = "{\"compilerOptions\":{\"moduleSuffixes\":[\".native\",\"\"]}}";
    let ui = "import { value } from './ui'\nexport const other = value\n";
    assert_eq!(
        used(
            &[("ui/index.native.ts", target), ("caller.ts", ui)],
            &[("tsconfig.json", native)],
            "ui/index.native.ts:value"
        ),
        json!("used")
    );
}

#[test]
fn r17_a_declaration_file_is_the_one_an_import_resolves_to() {
    let target = "export const value = 1\n";
    for (file, spelled) in [
        ("protocol.d.ts", "./protocol.js"),
        ("protocol.d.ts", "./protocol"),
        ("styles.d.css.ts", "./styles.css"),
    ] {
        let caller = format!("import {{ value }} from '{spelled}'\nexport const other = value\n");
        assert_eq!(
            used(&[(file, target), ("caller.ts", &caller)], &[], &format!("{file}:value")),
            json!("used"),
            "{spelled}"
        );
    }
}

#[test]
fn r17_a_query_or_fragment_is_not_part_of_the_path() {
    let target = "export const value = 1\n";
    let hash = "import { value } from './target.mjs#blue'\nexport const other = value\n";
    assert_eq!(used(&[("target.mjs", target), ("caller.mjs", hash)], &[], "target.mjs:value"), json!("used"));
    let (status, reasons) = verdict(
        &[
            ("target.mjs", target.into()),
            ("caller.mjs", "export const other = import('./target.mjs?v=1')\n".into()),
        ],
        "target.mjs:value",
        "target.mjs",
    );
    assert_eq!((status, reasons), (json!("uncertain"), json!(["dynamic_import"])));
}

#[test]
fn r17_a_specifier_that_names_no_file_is_not_dropped() {
    let target = "export const value = 1\n";
    let (status, reasons) = verdict(
        &[
            ("panel.ts", target.into()),
            ("caller.ts", "import { value } from './panel.generated'\nexport const x = value\n".into()),
        ],
        "panel.ts:value",
        "panel.ts",
    );
    assert_eq!((status, reasons), (json!("uncertain"), json!(["unresolved_import"])));
    // A specifier that spells no file leaves the others unreferenced.
    let (status, reasons) = verdict(
        &[
            ("panel.ts", target.into()),
            ("caller.ts", "import { thing } from './nothing-here'\nexport const x = thing\n".into()),
        ],
        "panel.ts:value",
        "panel.ts",
    );
    assert_eq!((status, reasons), (json!("unreferenced"), json!(null)));
}

/// The status of `file:value` and the reasons of `file`, in a project of `files` (which the graph knows) and `extra`.
fn outcome(files: &[(&str, &str)], extra: &[(&str, &str)], file: &str) -> (Value, Value) {
    let files: Vec<(&str, String)> = files.iter().map(|(f, t)| (*f, (*t).to_owned())).collect();
    verdict_with(extra, &files, &format!("{file}:value"), file)
}

fn ambiguous() -> (Value, Value) {
    (json!("uncertain"), json!(["ambiguous_import"]))
}

fn used_for_sure() -> (Value, Value) {
    (json!("used"), json!(null))
}

const TARGET: &str = "export const value = 1\n";
const IMPORT_VALUE: &str = "import { value } from '%'\nexport const other = value\n";

fn importing(spec: &str) -> String {
    IMPORT_VALUE.replace('%', spec)
}

fn suffixes(list: &str) -> String {
    format!("{{\"compilerOptions\":{{\"moduleSuffixes\":{list}}}}}")
}

#[test]
fn r18_two_files_that_a_specifier_may_mean_are_both_uncertain() {
    let ios = suffixes("[\".ios\", \"\"]");
    let native = suffixes("[\".native\", \"\"]");
    // (files, configuration, specifier, the files that are the candidates)
    let cases: Vec<(Vec<&str>, &str, &str, &str)> = vec![
        (vec!["Button.ts", "Button.ios.tsx"], &ios, "./Button", "suffix and plain, other extension"),
        (vec!["ui/index.ts", "ui/index.native.tsx"], &native, "./ui", "directory index and its suffix"),
        (vec!["styles.d.css.ios.ts", "styles.d.css.ts"], &ios, "./styles.css", "arbitrary extension"),
        (vec!["protocol.js", "protocol.d.ts"], "{}", "./protocol.js", "declaration beside its source"),
        (vec!["lib/index.js", "lib.d.mts"], "{}", "./lib", "directory and declaration"),
        (vec!["target.mjs", "target.ios.mjs"], &ios, "./target.mjs?cache=1", "query and suffix"),
        (vec!["data#x.js", "data.js"], "{}", "./data#x.js", "a hash in the file name"),
        (vec!["lib.ts", "lib/index.ts"], "{}", "./lib", "file and directory"),
    ];
    for (files, config, spec, what) in cases {
        let mut listed: Vec<(&str, &str)> = files.iter().map(|f| (*f, TARGET)).collect();
        let caller = importing(spec);
        listed.push(("caller.ts", &caller));
        for file in &files {
            assert_eq!(outcome(&listed, &[("tsconfig.json", config)], file), ambiguous(), "{what}: {file}");
        }
    }
}

#[test]
fn r18_a_stylesheet_beside_its_declaration_leaves_the_declaration_uncertain() {
    let caller = importing("./styles.css");
    assert_eq!(
        outcome(
            &[("styles.d.css.ts", TARGET), ("caller.ts", &caller)],
            &[("styles.css", "body {}\n")],
            "styles.d.css.ts"
        ),
        ambiguous()
    );
}

#[test]
fn r18_one_file_that_a_specifier_can_only_mean_is_used() {
    let ios = suffixes("[\".iOS\", \"\"]");
    let cases: Vec<(&str, &str, &str)> = vec![
        ("Button.iOS.ts", "./Button", &ios),
        ("hello world.mjs", "./hello%20world.mjs", "{}"),
        ("target.mjs", "./target.mjs#blue", "{}"),
        ("proto.d.ts", "./proto", "{}"),
        ("proto.d.mts", "./proto", "{}"),
        ("proto.d.cts", "./proto", "{}"),
        ("proto.d.ts", "./proto.js", "{}"),
        ("proto.d.mts", "./proto.mjs", "{}"),
        ("proto.d.cts", "./proto.cjs", "{}"),
        ("styles.d.css.ts", "./styles.css", "{}"),
    ];
    for (file, spec, config) in cases {
        let caller = importing(spec);
        assert_eq!(
            outcome(&[(file, TARGET), ("caller.ts", &caller)], &[("tsconfig.json", config)], file),
            used_for_sure(),
            "{spec} for {file}"
        );
    }
}

#[test]
fn r18_an_absolute_path_and_a_file_url_name_a_file_of_the_project() {
    let dir =
        project(&[("target.ts".to_owned(), TARGET.to_owned()), ("caller.ts".to_owned(), String::new())]);
    let root = dir.path().to_str().unwrap().to_owned();
    for spec in [
        format!("{root}/target.ts"),
        format!("file://{root}/target.ts"),
        format!("file://{root}/target%2Ets"),
    ] {
        let caller = importing(&spec);
        fs::write(dir.path().join("caller.ts"), caller).unwrap();
        // Another file in the place of the one an earlier visit sealed is stale: each spelling is a visit of its own.
        let _ = fs::remove_dir_all(dir.path().join(".ader"));
        let (host, _) = self::host(dir.path(), WORKER);
        let result = call_in(&host, 60).unwrap();
        let status = status_of(&result, "target.ts:value");
        assert_eq!(status, json!("used"), "{spec}");
    }
}

#[test]
fn r18_a_directory_with_a_package_manifest_is_not_taken_for_its_index() {
    let caller = importing("./ui");
    let listed = [("ui/index.js", TARGET), ("caller.ts", caller.as_str())];
    let manifest = [("ui/package.json", "{\"type\":\"module\"}")];
    assert_eq!(outcome(&listed, &manifest, "ui/index.js"), ambiguous());
    // With no index to be it, the specifier still spells the files whose name it holds.
    let caller = importing("./panel/");
    let listed = [("src/panel.ts", TARGET), ("caller.ts", caller.as_str())];
    let manifest = [("panel/package.json", "{\"main\":\"../src/panel.ts\"}")];
    assert_eq!(
        outcome(&listed, &manifest, "src/panel.ts"),
        (json!("uncertain"), json!(["unresolved_import"]))
    );
}

#[test]
fn r18_an_import_type_is_a_use_of_the_module() {
    let caller = "export type Other = import('./target').T\n";
    assert_eq!(
        outcome(&[("target.ts", TARGET), ("caller.ts", caller)], &[], "target.ts"),
        (json!("uncertain"), json!(["namespace_import"]))
    );
}

#[test]
fn r18_a_name_that_is_parted_and_joined_keeps_the_words_of_both() {
    // Joined, `cafe` and an accent are `café`, which `cafe.mjs` does not spell; the joined text as it stands does.
    for (file, spelled) in [
        ("cafe.mjs", "./ca\\\nfe\\\n\u{301}.mjs"),
        // Parted by a break, the words are `cafe` and `x`: only the text as it stands spells `cafe.mjs`.
        ("cafe.mjs", "./cafe\\\nx.mjs"),
    ] {
        let (status, reasons) = verdict(
            &[(file, TARGET.into()), ("caller.mjs", unreadable(&format!("import('{spelled}')")))],
            &format!("{file}:value"),
            file,
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{spelled:?}");
    }
}

#[test]
fn r19_a_file_that_the_enumeration_misses_is_found_by_the_words_of_its_name() {
    let ios = suffixes("[\".ios\", \"\"]");
    // (the specifier, the files, the configuration): the first file is what a tool loads that the enumeration does not list.
    let cases: [(&str, [&str; 2], &str); 5] = [
        ("./widget.jsx", ["widget.ios.d.ts", "widget.jsx"], &ios),
        ("./button.tsx", ["button.ios.ts", "button.tsx"], &ios),
        ("./Widget.js", ["Widget.ios.jsx", "Widget.js"], &ios),
        ("./widget.jsx", ["widget.d.ts", "widget.jsx"], "{}"),
        ("./model.d.ts", ["model.ts", "model.d.ts"], "{}"),
    ];
    for (spec, files, config) in cases {
        let caller = importing(spec);
        let listed = [(files[0], TARGET), (files[1], TARGET), ("caller.ts", caller.as_str())];
        for file in files {
            assert_eq!(outcome(&listed, &[("tsconfig.json", config)], file), ambiguous(), "{spec}: {file}");
        }
    }
    // Only one file spells it: it is the one.
    let caller = importing("./widget.jsx");
    assert_eq!(
        outcome(
            &[("widget.ios.d.ts", TARGET), ("caller.ts", &caller)],
            &[("tsconfig.json", &ios)],
            "widget.ios.d.ts"
        ),
        used_for_sure()
    );
    // The words are those of one directory: a file of the same name elsewhere is not part of it.
    let listed = [("widget.ios.d.ts", TARGET), ("other/widget.jsx", TARGET), ("caller.ts", caller.as_str())];
    assert_eq!(
        outcome(&listed, &[("tsconfig.json", &ios)], "other/widget.jsx"),
        (json!("unreferenced"), json!(null))
    );
}

#[test]
fn r19_a_directory_is_its_index_whatever_the_suffix() {
    let native = suffixes("[\".native\", \"\"]");
    let caller = importing("./ui/");
    // `Index.ts` is the one that only the words of a name find, on a file system that tells case.
    let listed = [("ui/index.d.ts", TARGET), ("ui/Index.ts", TARGET), ("caller.ts", caller.as_str())];
    for file in ["ui/index.d.ts", "ui/Index.ts"] {
        assert_eq!(outcome(&listed, &[("tsconfig.json", &native)], file), ambiguous(), "{file}");
    }
}

#[test]
fn r19_a_candidate_that_the_listed_files_do_not_know_is_still_a_candidate() {
    // Each of these files is too long for kg to index, so it is not in the graph and only the enumeration finds it. Without it the
    // graph's file would be the one file the specifier can mean.
    let only_ios = suffixes("[\".ios\"]");
    let cases: [(&str, &str, &str, &str, &str); 3] = [
        ("./Button", "Button.ios.ts", "Button.ts", &only_ios, "the plain name beside a configured suffix"),
        ("./Foo.js", "Foo.ts", "Foo.tsx", "{}", "a .js import of a .tsx source"),
        (
            "./styles.css",
            "styles.d.css.ts",
            "styles.d.css.ios.ts",
            &only_ios,
            "a suffix after the arbitrary extension",
        ),
    ];
    let too_long = format!("// {}\n", "x".repeat(2_100_000));
    for (spec, listed_file, hidden, config, what) in cases {
        let caller = importing(spec);
        assert_eq!(
            outcome(
                &[(listed_file, TARGET), ("caller.ts", &caller)],
                &[("tsconfig.json", config), (hidden, &too_long)],
                listed_file
            ),
            ambiguous(),
            "{what}"
        );
    }
}

/// A project of `files` whose graph says that `from` imports `to`, at `line`.
fn project_with_import(files: &[(&str, &str)], from: &str, to: &str, line: u32) -> TempDir {
    let files: Vec<(String, String)> =
        files.iter().map(|(f, t)| ((*f).to_owned(), (*t).to_owned())).collect();
    let dir = project(&files);
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    let mut value: Value = serde_json::from_slice(&fs::read(&graph).unwrap()).unwrap();
    value["edges"].as_array_mut().unwrap().push(json!({
        "source": format!("f_{from}"), "target": format!("f_{to}"), "relation": "imports_from",
        "source_file": from, "source_location": format!("L{line}")
    }));
    fs::write(&graph, serde_json::to_vec(&value).unwrap()).unwrap();
    File::options().write(true).open(&graph).unwrap().set_modified(later(60)).unwrap();
    dir
}

#[test]
fn r19_an_import_that_may_be_several_files_does_not_make_a_fresh_graph_stale() {
    // The text, and the line of the statement that made the edge.
    for (caller, line) in [
        ("import { value } from './protocol.js'; console.log(value)\n", 1),
        ("import 'node:fs'\nimport { value } from './protocol.js'\nconsole.log(value)\n", 2),
        // The statement that made the edge names no file at all.
        ("import 'node:fs'\nimport { value } from './nothing/protocol.js'; console.log(value)\n", 2),
    ] {
        let dir = project_with_import(
            &[("protocol.js", TARGET), ("protocol.d.ts", TARGET), ("caller.ts", caller)],
            "caller.ts",
            "protocol.js",
            line,
        );
        let (host, _) = self::host(dir.path(), WORKER);
        let result = call_in(&host, 60).unwrap_or_else(|e| panic!("{caller:?}: {e:?}"));
        assert_ne!(status_of(&result, "protocol.js:value"), json!("unreferenced"), "{caller:?}");
    }
}

#[test]
fn r19_module_suffixes_are_inherited_through_extends() {
    let base = suffixes("[\".ios\", \"\"]");
    let caller = importing("./Button");
    let listed = [("Button.ios.ts", TARGET), ("caller.ts", caller.as_str())];
    let both = [("Button.ios.ts", TARGET), ("Button.ts", TARGET), ("caller.ts", caller.as_str())];
    let child = |extends: &str| format!("{{ \"extends\": {extends} }}");
    for (config, extra) in [
        (child("\"./base.json\""), vec![("base.json", base.as_str())]),
        (child("\"./base\""), vec![("base.json", base.as_str())]),
        (child("[\"./other\", \"./base.json\"]"), vec![("base.json", base.as_str()), ("other.json", "{}")]),
        (
            child("\"./configs/mid\""),
            vec![("configs/mid.json", "{ \"extends\": \"../base.json\" }"), ("base.json", base.as_str())],
        ),
    ] {
        let mut extra = extra;
        extra.push(("tsconfig.json", config.as_str()));
        assert_eq!(outcome(&listed, &extra, "Button.ios.ts"), used_for_sure(), "{config}");
        assert_eq!(outcome(&both, &extra, "Button.ios.ts"), ambiguous(), "{config}");
    }
    // What the child sets replaces what it extends.
    let caller = "import './Button'\nexport const other = 1\n";
    let listed = [("Button.ios.ts", TARGET), ("caller.ts", caller)];
    let android =
        "{ \"extends\": \"./base.json\", \"compilerOptions\": { \"moduleSuffixes\": [\".android\", \"\"] } }";
    assert_eq!(
        outcome(&listed, &[("tsconfig.json", android), ("base.json", base.as_str())], "Button.ios.ts"),
        (json!("unreferenced"), json!(null))
    );
}

#[test]
fn r19_a_config_that_extends_what_cannot_be_followed_may_name_anything() {
    for (config, extra) in [
        ("{ \"extends\": \"@tsconfig/node20/tsconfig.json\" }", vec![]),
        ("{ \"extends\": \"./missing.json\" }", vec![]),
        ("{ \"extends\": \"./a.json\" }", vec![("a.json", "{ \"extends\": \"./tsconfig.json\" }")]),
        ("{ \"extends\": \"./a.json\" }", vec![("a.json", "{ \"compilerOptions\": ")]),
    ] {
        let mut extra = extra;
        extra.push(("tsconfig.json", config));
        let (status, reasons) = verdict_with(
            &extra,
            &[("a.ts", TARGET.into()), ("caller.ts", unreadable("const nothing = 1"))],
            "a.ts:value",
            "a.ts",
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{config}");
    }
}

#[test]
fn r19_a_changed_base_changes_resolution_on_the_next_call() {
    let dir = ios_project(&[("tsconfig.json", r#"{"extends":"./base.json"}"#), ("base.json", "{}")]);
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "button.ts:value"), "used");
    fs::write(dir.path().join("base.json"), suffixes(r#"[".ios", ""]"#)).unwrap();
    assert_eq!(reasons_of(&call_in(&host, 60).unwrap(), "button.ts"), json!(["ambiguous_import"]));
}

#[test]
fn r19_an_import_type_in_a_comment_is_a_use_of_the_module() {
    let caller = "/** @type {import('./api.js').Payload} */\nexport const x = 1\n";
    assert_eq!(
        outcome(&[("api.d.ts", TARGET), ("caller.js", caller)], &[], "api.d.ts"),
        (json!("uncertain"), json!(["namespace_import"]))
    );
    // A line comment is not a doc comment.
    let caller = "// import('./api.js').Payload\nexport const x = 1\n";
    assert_eq!(
        outcome(&[("api.d.ts", TARGET), ("caller.js", caller)], &[], "api.d.ts"),
        (json!("unreferenced"), json!(null))
    );
}

#[test]
fn r19_a_failed_file_names_a_file_by_a_percent_encoded_path() {
    // On one line, and on several: the text is read as it is and as a specifier reads it.
    let on_one_line = format!("import {{ value }} from './hello%20world.mjs'; /* {} */", "(".repeat(513));
    let parted = unreadable("import { value } from './hello%\\\n20world.mjs'");
    for caller in [on_one_line, unreadable("import { value } from './hello%20world.mjs'"), parted] {
        let (status, reasons) = verdict(
            &[("hello world.mjs", TARGET.into()), ("caller.mjs", caller.clone())],
            "hello world.mjs:value",
            "hello world.mjs",
        );
        assert_eq!((status, reasons), uncertain_by_failed_importer(), "{caller:?}");
    }
}

#[test]
fn r19_a_longer_name_is_not_the_shorter_one() {
    // `./fr-CA.js` is `fr-CA.ts`; the words of `fr.ts` are among its words, and that is no way to it.
    let caller = importing("./fr-CA.js");
    let listed = [("fr.ts", TARGET), ("fr-CA.ts", TARGET), ("caller.ts", caller.as_str())];
    assert_eq!(outcome(&listed, &[], "fr-CA.ts"), used_for_sure());
    assert_eq!(outcome(&listed, &[], "fr.ts"), (json!("unreferenced"), json!(null)));
}

#[test]
fn r20_a_suffixed_declaration_is_found_by_its_literal_stem() {
    // tsc loads `theme.d.css.ios.ts` for `./theme.d.css.jsx`; `theme-d-css.ts` has the same words.
    let ios = suffixes("[\".ios\", \"\"]");
    let caller = importing("./theme.d.css.jsx");
    let listed = [("theme.d.css.ios.ts", TARGET), ("theme-d-css.ts", TARGET), ("caller.ts", caller.as_str())];
    for file in ["theme.d.css.ios.ts", "theme-d-css.ts"] {
        assert_eq!(outcome(&listed, &[("tsconfig.json", &ios)], file), ambiguous(), "{file}");
    }
    // A suffix that holds a `.d`.
    let d_web = suffixes("[\".d.web\", \"\"]");
    let caller = importing("./foo.jsx");
    let listed = [("foo.ts", TARGET), ("foo.d.web.ts", TARGET), ("caller.ts", caller.as_str())];
    for file in ["foo.ts", "foo.d.web.ts"] {
        assert_eq!(outcome(&listed, &[("tsconfig.json", &d_web)], file), ambiguous(), "{file}");
    }
}

#[test]
fn r20_a_statement_that_is_not_the_edge_s_does_not_excuse_a_name_that_resolves_to_nothing() {
    // The graph says `caller.ts` imports `a.ts` at line 1, where the statement names a package that nothing here
    // answers to; the other statements of the file are other statements.
    for (caller, files) in [
        ("import { value } from 'pkg'\nimport './generated.css'\n", vec![]),
        ("import { value } from 'pkg'\nimport { other } from './a.js'\n", vec![("a.d.ts", TARGET)]),
    ] {
        let mut listed = vec![("a.ts", TARGET), ("caller.ts", caller)];
        listed.extend(files);
        let dir = project_with_import(&listed, "caller.ts", "a.ts", 1);
        let (host, _) = self::host(dir.path(), WORKER);
        // The project is as the graph saw it, so the edge is no staleness: it is a reference that is not explained.
        let result = call_in(&host, 60).unwrap_or_else(|e| panic!("{caller:?}: {e:?}"));
        assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"), "{caller:?}");
        assert!(reasons_of(&result, "a.ts").as_array().unwrap().contains(&json!("graph_edge")), "{caller:?}");
    }
}

/// A project of `files` and `extra` whose graph is as old as they are, and not older.
fn settled(files: &[(&str, &str)], extra: &[(&str, &str)]) -> TempDir {
    settled_pinned(files, extra, &[])
}

/// A project that has never been opened in ader.
fn settled_bare(files: &[(&str, &str)], extra: &[(&str, &str)]) -> TempDir {
    settled_in(files, extra, &[], false)
}

/// [`settled`], with the time of the files of `pin` set to one old moment before the graph is stamped.
fn settled_pinned(files: &[(&str, &str)], extra: &[(&str, &str)], pin: &[&str]) -> TempDir {
    settled_in(files, extra, pin, true)
}

fn settled_in(files: &[(&str, &str)], extra: &[(&str, &str)], pin: &[&str], ader: bool) -> TempDir {
    let files: Vec<(String, String)> =
        files.iter().map(|(f, t)| ((*f).to_owned(), (*t).to_owned())).collect();
    let dir = project(&files);
    if ader {
        fs::create_dir(dir.path().join(".ader")).unwrap();
    }
    for (name, text) in extra {
        fs::create_dir_all(dir.path().join(name).parent().unwrap()).unwrap();
        fs::write(dir.path().join(name), text).unwrap();
    }
    let time = SystemTime::now() - Duration::from_secs(3600);
    for name in pin {
        File::options().write(true).open(dir.path().join(name)).unwrap().set_modified(time).unwrap();
    }
    thread::sleep(Duration::from_millis(60));
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    File::options().write(true).open(graph).unwrap().set_modified(SystemTime::now()).unwrap();
    thread::sleep(Duration::from_millis(60));
    dir
}

#[test]
fn r20_changing_an_extended_config_respects_overrides_and_the_last_base() {
    let ios = suffixes("[\".ios\", \"\"]");
    // (tsconfig, the extended files, the one that is tampered with)
    type Shape<'a> = (String, Vec<(&'a str, String)>, &'a str);
    let shapes: Vec<Shape> = vec![
        ("{ \"extends\": \"./base.json\" }".into(), vec![("base.json", "{\"a\":1}".into())], "base.json"),
        (
            "{ \"extends\": \"./base.json\", \"compilerOptions\": { \"moduleSuffixes\": [\".ios\"] } }"
                .into(),
            vec![("base.json", "{\"a\":1}".into())],
            "base.json",
        ),
        (
            "{ \"extends\": [\"./a.json\", \"./b.json\"] }".into(),
            vec![("a.json", "{\"a\":1}".into()), ("b.json", ios.clone())],
            "a.json",
        ),
    ];
    for (config, bases, victim) in shapes {
        for action in ["delete", "corrupt", "change"] {
            let mut extra: Vec<(&str, &str)> = vec![("tsconfig.json", config.as_str())];
            extra.extend(bases.iter().map(|(n, t)| (*n, t.as_str())));
            let dir = ios_project(&extra);
            let (host, _) = self::host(dir.path(), WORKER);
            call_in(&host, 60).unwrap_or_else(|e| panic!("{config} {action}: {e:?}"));
            drop(host);
            thread::sleep(Duration::from_millis(60));
            let path = dir.path().join(victim);
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            match action {
                "delete" => fs::remove_file(&path).unwrap(),
                other => {
                    let text =
                        if other == "corrupt" { "{ not json".to_owned() } else { "{\"a\":2}".to_owned() };
                    fs::write(&path, text).unwrap();
                    File::options().write(true).open(&path).unwrap().set_modified(modified).unwrap();
                }
            }
            // A later process: it has only what the first left in `.ader`.
            let (host, _) = self::host(dir.path(), WORKER);
            let result = call_in(&host, 60).unwrap();
            let expected =
                if config.contains("moduleSuffixes") || bases.len() == 2 { "uncertain" } else { "used" };
            assert_eq!(
                status_of(&result, "button.ts:value"),
                expected,
                "{config} {victim} {action}: {result}"
            );
        }
    }
}

#[test]
fn r21_a_literal_call_in_parentheses_is_the_call() {
    for (caller, reason) in [
        ("const m = (require)('./lib.mjs')\n", "namespace_import"),
        ("const m = require(('./lib.mjs'))\n", "namespace_import"),
        ("const m = ((require))((('./lib.mjs')))\n", "namespace_import"),
        ("const m = import(('./lib.mjs'))\n", "dynamic_import"),
        ("const m = import((('./lib.mjs')))\n", "dynamic_import"),
    ] {
        assert_eq!(
            outcome(&[("lib.mjs", TARGET), ("caller.mjs", caller)], &[], "lib.mjs"),
            (json!("uncertain"), json!([reason])),
            "{caller:?}"
        );
    }
}

#[test]
fn r21_a_resolved_statement_on_another_line_does_not_excuse_an_obsolete_edge() {
    // The graph says `caller.ts` imports `a.ts` at line 1, where `localpkg` named it; the package manifest is gone, and
    // the import of `./a` at line 2 is a different statement.
    let caller = "import { value } from 'localpkg'\nimport './a'\n";
    let dir = project_with_import(&[("a.ts", TARGET), ("caller.ts", caller)], "caller.ts", "a.ts", 1);
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&result, "a.ts:value"), json!("uncertain"));
    assert_eq!(reasons_of(&result, "a.ts"), json!(["graph_edge"]));
    // The statement that made the edge is the one that resolves.
    let caller = "import 'node:fs'\nimport { value } from './a'\n";
    let dir = project_with_import(&[("a.ts", TARGET), ("caller.ts", caller)], "caller.ts", "a.ts", 2);
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "a.ts:value"), json!("used"));
}

#[test]
fn r21_a_config_that_is_gone_before_the_first_visit_is_gone() {
    let ios = suffixes("[\".ios\", \"\"]");
    let caller = importing("./button");
    let files = [("button.ios.ts", TARGET), ("button.ts", TARGET), ("caller.ts", caller.as_str())];
    // (the config files, the one that goes)
    let shapes: [(Vec<(&str, &str)>, &str); 3] = [
        (vec![("tsconfig.json", ios.as_str())], "tsconfig.json"),
        (
            vec![("tsconfig.json", "{ \"extends\": \"./base.json\" }"), ("base.json", ios.as_str())],
            "base.json",
        ),
        (
            vec![
                ("tsconfig.json", "{ \"extends\": \"./conf/base.json\" }"),
                ("conf/base.json", ios.as_str()),
            ],
            "conf/base.json",
        ),
    ];
    for (extra, gone) in shapes {
        let dir = settled(&files, &extra);
        fs::remove_file(dir.path().join(gone)).unwrap();
        let (host, _) = self::host(dir.path(), WORKER);
        let result = call_in(&host, 60).unwrap();
        assert_eq!(status_of(&result, "button.ts:value"), "used", "{gone}: {result}");
    }
    // A project that never had one is fresh, also to a later process after the first left its state in `.ader`.
    let dir = settled(&files, &[]);
    for _ in 0..2 {
        let (host, _) = self::host(dir.path(), WORKER);
        call_in(&host, 60).unwrap();
    }
}

#[test]
fn r21_a_replaced_directory_is_not_taken_for_the_one_that_was_seen() {
    let caller = importing("./button");
    let files = [("button.ios.ts", TARGET), ("button.web.ts", TARGET), ("caller.ts", caller.as_str())];
    let ios = suffixes("[\".ios\", \"\"]");
    let web = suffixes("[\".web\", \"\"]");
    // Same size and time, so only the content tells them apart.
    let dir = settled_pinned(
        &files,
        &[
            ("tsconfig.json", "{ \"extends\": \"./conf/base.json\" }"),
            ("conf/base.json", &ios),
            ("next/base.json", &web),
        ],
        &["conf/base.json", "next/base.json"],
    );
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    drop(host);
    fs::rename(dir.path().join("conf"), dir.path().join("old")).unwrap();
    fs::rename(dir.path().join("next"), dir.path().join("conf")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    let result = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&result, "button.web.ts:value"), "used", "{result}");

    // The same for a source directory, whose replacement waits where kg does not look.
    let dir = settled_pinned(
        &[("src/a.ts", "export const value = 1\n")],
        &[("tmp/next/a.ts", "export const value = 2\n")],
        &["src/a.ts", "tmp/next/a.ts"],
    );
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    drop(host);
    fs::remove_dir_all(dir.path().join("src")).unwrap();
    fs::rename(dir.path().join("tmp/next"), dir.path().join("src")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    let err = call_in(&host, 60).unwrap_err();
    assert_eq!(err.fields["code"], "graph_stale", "{err:?}");
}

#[test]
fn r21_a_diamond_of_extends_is_read_once_per_file() {
    // Each of three configs at a level extends the three of the next: 3^11 paths, 33 files.
    let levels = 11;
    let mut extra: Vec<(String, String)> =
        vec![("tsconfig.json".into(), "{ \"extends\": [\"./a1\", \"./b1\", \"./c1\"] }".into())];
    for level in 1..=levels {
        for name in ["a", "b", "c"] {
            let text = if level == levels {
                "{}".to_owned()
            } else {
                let next = level + 1;
                format!("{{ \"extends\": [\"./a{next}\", \"./b{next}\", \"./c{next}\"] }}")
            };
            extra.push((format!("{name}{level}.json"), text));
        }
    }
    let extra: Vec<(&str, &str)> = extra.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
    let dir = settled(&[("a.ts", TARGET)], &extra);
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    let (_, took) = cpu_time(|| call_in(&host, 60).unwrap());
    println!("diamond: second call {took:?}");
    assert!(took < Duration::from_millis(100), "{took:?}");
}

/// [`host`] for a caller that may read `read` only.
fn host_reading(dir: &Path, read: &[&str]) -> (Arc<ToolHost>, Arc<CodeProvider>) {
    let mut config = Config::default();
    config.hooks.truncate_kb = 64 * 1024;
    config.allow.read = read.iter().map(|r| (*r).to_owned()).collect();
    let catalog = catalog_with_code(dir, &config).unwrap();
    let provider = Arc::new(CodeProvider::new(dir, &config).unwrap().with_parse_helper(WORKER.into()));
    let host = ToolHost::new(dir.to_path_buf(), &config, Redactor::default()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&Redactor::default()).unwrap());
    let host = host.with_catalog(catalog).unwrap().with_provider(Source::Code, provider.clone());
    (Arc::new(host), provider)
}

fn stale(result: Result<Value, HostError>, what: &str) -> HostError {
    let err = result.unwrap_err();
    assert_eq!(err.fields["code"], "graph_stale", "{what}: {err:?}");
    err
}

const IOS_FILES: [(&str, &str); 2] = [("button.ios.ts", TARGET), ("button.ts", TARGET)];

fn ios_project(extra: &[(&str, &str)]) -> TempDir {
    let caller = importing("./button");
    let mut files = IOS_FILES.to_vec();
    files.push(("caller.ts", caller.as_str()));
    settled(&files, extra)
}

fn bare_ios_project(extra: &[(&str, &str)]) -> TempDir {
    let caller = importing("./button");
    let mut files = IOS_FILES.to_vec();
    files.push(("caller.ts", caller.as_str()));
    settled_bare(&files, extra)
}

#[test]
fn r22_deleted_configs_are_absent_whenever_the_state_directory_was_made() {
    let ios = suffixes("[\".ios\", \"\"]");
    // No `.ader` before the build, and the call is made well after the deletion.
    let dir = bare_ios_project(&[("tsconfig.json", &ios)]);
    fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
    thread::sleep(Duration::from_millis(1200));
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "button.ts:value"), "used");

    // `.ader` made after the build, and the config deleted a moment after it.
    let dir = bare_ios_project(&[("tsconfig.json", &ios)]);
    fs::create_dir(dir.path().join(".ader")).unwrap();
    thread::sleep(Duration::from_millis(140));
    fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "button.ts:value"), "used");

    // Creating the state directory alone leaves the original config in effect.
    let dir = bare_ios_project(&[("tsconfig.json", &ios)]);
    fs::create_dir(dir.path().join(".ader")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(reasons_of(&call_in(&host, 60).unwrap(), "button.ts"), json!(["ambiguous_import"]));
}

#[test]
fn r22_a_config_that_goes_is_missed_by_no_call_whichever_process_makes_it() {
    let ios = suffixes("[\".ios\", \"\"]");
    let dir = ios_project(&[("tsconfig.json", &ios)]);
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    // The same process, which holds the index.
    fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "button.ts:value"), "used");
    // A new one.
    let (later_host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&later_host, 60).unwrap(), "button.ts:value"), "used");
}

#[test]
fn r22_a_config_the_caller_cannot_read_is_never_taken_for_one_that_is_absent() {
    let ios = suffixes("[\".ios\", \"\"]");
    let caller = importing("./button");
    let dir = settled(
        &[("src/button.ios.ts", TARGET), ("src/button.ts", TARGET), ("src/caller.ts", caller.as_str())],
        &[("tsconfig.json", &ios)],
    );
    let (narrow, _) = host_reading(dir.path(), &["src", ".planning/codebase"]);
    let before = call_in(&narrow, 60).unwrap();
    assert_eq!(before["coverage"]["complete"], false);
    assert!(!before.to_string().contains("tsconfig.json"));
    fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
    let (full, _) = self::host(dir.path(), WORKER);
    let current = call_in(&full, 60).unwrap();
    assert_eq!(current["coverage"]["complete"], true);
    assert_eq!(status_of(&current, "src/button.ts:value"), "used");
    assert_eq!(call_in(&narrow, 60).unwrap(), current);
}

#[test]
fn r22_a_nested_config_is_an_input_as_much_as_the_root_one() {
    let ios = suffixes("[\".ios\", \"\"]");
    let caller = importing("./button");
    for name in ["src/tsconfig.json", "src/jsconfig.json"] {
        let dir = settled(
            &[("src/button.ios.ts", TARGET), ("src/button.ts", TARGET), ("src/caller.ts", caller.as_str())],
            &[(name, &ios)],
        );
        let (host, _) = self::host(dir.path(), WORKER);
        call_in(&host, 60).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        fs::remove_file(dir.path().join(name)).unwrap();
        assert_eq!(status_of(&call_in(&host, 60).unwrap(), "src/button.ts:value"), "used", "{name}");
        let (later_host, _) = self::host(dir.path(), WORKER);
        assert_eq!(status_of(&call_in(&later_host, 60).unwrap(), "src/button.ts:value"), "used", "{name}");
        // Gone before any call has seen the project.
        let dir = settled(
            &[("src/button.ios.ts", TARGET), ("src/button.ts", TARGET), ("src/caller.ts", caller.as_str())],
            &[(name, &ios)],
        );
        fs::remove_file(dir.path().join(name)).unwrap();
        let (host, _) = self::host(dir.path(), WORKER);
        assert_eq!(status_of(&call_in(&host, 60).unwrap(), "src/button.ts:value"), "used", "{name}");
    }
}

#[test]
fn r22_an_extended_config_whose_directory_never_existed_is_not_a_change() {
    let dir =
        settled(&[("a.ts", TARGET)], &[("tsconfig.json", "{ \"extends\": \"./generated/base.json\" }")]);
    for _ in 0..2 {
        let (host, _) = self::host(dir.path(), WORKER);
        call_in(&host, 60).unwrap();
        call_in(&host, 60).unwrap();
    }
    // The base is still missing after an empty directory appears.
    fs::create_dir(dir.path().join("generated")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "a.ts:value"), "unreferenced");
}

#[test]
fn r22_a_directory_swapped_under_an_index_the_process_holds_is_stale() {
    // Same size and time, so nothing but the directory tells the two apart.
    let old = format!("// {}\n", "x".repeat(46));
    let new = format!("import '../a.mjs' // {}\n", "y".repeat(28));
    assert_eq!((old.len(), new.len()), (50, 50));
    let dir = settled_pinned(
        &[("a.mjs", TARGET), ("src/caller.mjs", &old)],
        &[("tmp/next/caller.mjs", &new)],
        &["src/caller.mjs", "tmp/next/caller.mjs"],
    );
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    fs::rename(dir.path().join("src"), dir.path().join("tmp/old")).unwrap();
    fs::rename(dir.path().join("tmp/next"), dir.path().join("src")).unwrap();
    stale(call_in(&host, 60), "the same process after the swap");
}

#[test]
fn r22_a_local_import_still_counts_after_a_manifest_is_deleted() {
    // The graph says `caller.ts` imports `a.ts` at line 1: `localpkg` made it, and its manifest is gone, or `./a` did.
    let caller = "import { value } from 'localpkg'; import './a'\n";
    let dir = project_with_import(&[("a.ts", TARGET), ("caller.ts", caller)], "caller.ts", "a.ts", 1);
    let (host, _) = self::host(dir.path(), WORKER);
    // A statement of the line places the edge, whichever made it.
    let result = call_in(&host, 60).unwrap();
    assert_ne!(status_of(&result, "a.ts:value"), json!("unreferenced"));
    // The manifest that made the edge is gone after the graph was built.
    let caller = "import { value } from 'localpkg'; import './a'\n";
    let dir = settled(
        &[("a.ts", TARGET), ("caller.ts", caller)],
        &[("package.json", "{ \"name\": \"localpkg\", \"exports\": \"./a.ts\" }")],
    );
    fs::remove_file(dir.path().join("package.json")).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    assert_ne!(status_of(&call_in(&host, 60).unwrap(), "a.ts:value"), "unreferenced");
    // One statement on the line, and it is the one that resolves.
    let caller = "import 'node:fs'\nimport { value } from './a'\n";
    let dir = project_with_import(&[("a.ts", TARGET), ("caller.ts", caller)], "caller.ts", "a.ts", 2);
    let (host, _) = self::host(dir.path(), WORKER);
    assert_eq!(status_of(&call_in(&host, 60).unwrap(), "a.ts:value"), json!("used"));
}

/// A project whose root config extends `first` and `second`, in that order, where the first reaches
/// `shared.json` as the end of a chain of 14 and the second is `shared.json`, which extends `leaf.json`.
fn deep_diamond(reversed: bool) -> TempDir {
    let ios = suffixes("[\".ios\", \"\"]");
    let mut extra: Vec<(String, String)> = Vec::new();
    let list =
        if reversed { "[\"./d1.json\", \"./shared.json\"]" } else { "[\"./shared.json\", \"./d1.json\"]" };
    extra.push(("tsconfig.json".into(), format!("{{ \"extends\": {list} }}")));
    for n in 1..=14 {
        let next = if n == 14 { "./shared.json".to_owned() } else { format!("./d{}.json", n + 1) };
        extra.push((format!("d{n}.json"), format!("{{ \"extends\": \"{next}\" }}")));
    }
    extra.push(("shared.json".into(), "{ \"extends\": \"./leaf.json\" }".into()));
    extra.push(("leaf.json".into(), ios));
    let extra: Vec<(&str, &str)> = extra.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
    settled_pinned(
        &[("button.ts", TARGET), ("button.web.ts", TARGET), ("caller.ts", &importing("./button"))],
        &extra,
        &["leaf.json"],
    )
}

#[test]
fn r22_a_config_at_the_end_of_a_deep_chain_is_an_input_whichever_way_the_chain_is_reached() {
    for reversed in [false, true] {
        let dir = deep_diamond(reversed);
        let (host, _) = self::host(dir.path(), WORKER);
        call_in(&host, 60).unwrap_or_else(|e| panic!("reversed {reversed}: {e:?}"));
        let leaf = dir.path().join("leaf.json");
        let modified = fs::metadata(&leaf).unwrap().modified().unwrap();
        fs::write(&leaf, "{\"compilerOptions\":{\"moduleSuffixes\":[\".web\",\"\"]}}").unwrap();
        File::options().write(true).open(&leaf).unwrap().set_modified(modified).unwrap();
        let current = call_in(&host, 60).unwrap();
        assert_eq!(reasons_of(&current, "button.web.ts"), json!(["ambiguous_import"]), "{reversed}");
        let (later_host, _) = self::host(dir.path(), WORKER);
        assert_eq!(call_in(&later_host, 60).unwrap(), current);
    }
}

#[test]
fn r22_a_chain_of_configs_beyond_the_cap_fails_the_call_visibly() {
    let list: Vec<String> = (0..5000).map(|n| format!("\"./c{n}.json\"")).collect();
    let root = format!("{{ \"extends\": [{}] }}", list.join(","));
    let mut extra: Vec<(String, String)> = vec![("tsconfig.json".into(), root)];
    extra.extend((0..5000).map(|n| (format!("c{n}.json"), "{}".to_owned())));
    let extra: Vec<(&str, &str)> = extra.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
    let dir = settled(&[("a.ts", TARGET)], &extra);
    let (host, _) = self::host(dir.path(), WORKER);
    let err = call_in(&host, 60).unwrap_err();
    assert_eq!(err.fields["code"], "config_chain_too_large", "{err:?}");
}

// Round 23: the inputs of the rule are what resolution looks at, and a disagreement of graph and resolver is no staleness.

fn host_configured(dir: &Path, tweak: impl FnOnce(&mut Config)) -> Arc<ToolHost> {
    let mut config = Config::default();
    config.hooks.truncate_kb = 64 * 1024;
    tweak(&mut config);
    let catalog = catalog_with_code(dir, &config).unwrap();
    let provider = Arc::new(CodeProvider::new(dir, &config).unwrap().with_parse_helper(WORKER.into()));
    let host = ToolHost::new(dir.to_path_buf(), &config, Redactor::default()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&Redactor::default()).unwrap());
    Arc::new(host.with_catalog(catalog).unwrap().with_provider(Source::Code, provider))
}

fn call_fn(host: &ToolHost, function: &str, args: Value) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(function, args, &CallContext::new(Instant::now() + Duration::from_secs(60), &cancel))
}

/// The graph of `dir` as `kg build` leaves it: written now, after everything the project holds, and with `.ader` there.
fn settle_graph(dir: &Path) {
    let _ = fs::create_dir(dir.join(".ader"));
    thread::sleep(Duration::from_millis(60));
    File::options()
        .write(true)
        .open(dir.join(DEFAULT_CODE_GRAPH))
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    thread::sleep(Duration::from_millis(60));
}

fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files.iter().map(|(f, t)| ((*f).to_owned(), (*t).to_owned())).collect()
}

/// Rewrites `path` with `text` of the same length, and its old time put back.
fn rewrite_in_place(path: &Path, text: &str) {
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    assert_eq!(fs::metadata(path).unwrap().len(), text.len() as u64);
    fs::write(path, text).unwrap();
    File::options().write(true).open(path).unwrap().set_modified(modified).unwrap();
}

#[test]
fn r23_a_line_with_a_builtin_and_the_import_that_resolves_is_used_before_and_after_a_rebuild() {
    let caller = "import 'node:fs'; import { value } from './a'; console.log(value)\n";
    let dir = project_with_import(&[("a.ts", TARGET), ("use.ts", caller)], "use.ts", "a.ts", 1);
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    for round in ["built", "rebuilt"] {
        let result = call_in(&host, 60).unwrap_or_else(|e| panic!("{round}: {e:?}"));
        assert_eq!(status_of(&result, "a.ts:value"), json!("used"), "{round}");
        let references = call_fn(&host, "code.references", json!({ "symbol": "a.ts:value" })).unwrap();
        assert!(references.to_string().contains("use.ts"), "{round}: {references}");
        let importers = call_fn(&host, "code.importers", json!({ "file": "a.ts" })).unwrap();
        assert!(importers.to_string().contains("use.ts"), "{round}: {importers}");
        // A rebuild that rewrites the graph.
        settle_graph(dir.path());
    }
}

#[test]
fn r23_a_symlinked_config_and_one_that_git_ignores_are_read_and_followed() {
    let ios = suffixes("[\".ios\", \"\"]");
    let web = suffixes("[\".web\", \"\"]");
    assert_eq!(ios.len(), web.len());
    let caller = importing("./button");
    for kind in ["link", "ignored"] {
        let dir = project(&owned(&[
            ("button.ios.ts", TARGET),
            ("button.ts", TARGET),
            ("caller.ts", caller.as_str()),
        ]));
        let edited = match kind {
            "link" => {
                fs::create_dir(dir.path().join(".config")).unwrap();
                fs::write(dir.path().join(".config/root.json"), &ios).unwrap();
                std::os::unix::fs::symlink(".config/root.json", dir.path().join("tsconfig.json")).unwrap();
                ".config/root.json"
            }
            _ => {
                let git =
                    std::process::Command::new("git").args(["init", "-q"]).current_dir(dir.path()).status();
                assert!(git.unwrap().success());
                fs::write(dir.path().join(".gitignore"), "tsconfig.json\n").unwrap();
                fs::write(dir.path().join("tsconfig.json"), &ios).unwrap();
                "tsconfig.json"
            }
        };
        settle_graph(dir.path());
        let (host, _) = self::host(dir.path(), WORKER);
        let result = call_in(&host, 60).unwrap_or_else(|e| panic!("{kind}: {e:?}"));
        assert_eq!(status_of(&result, "button.ios.ts:value"), json!("uncertain"), "{kind}: {result}");
        assert_eq!(reasons_of(&result, "button.ios.ts"), json!(["ambiguous_import"]), "{kind}");
        rewrite_in_place(&dir.path().join(edited), &web);
        let current = call_in(&host, 60).unwrap();
        assert_eq!(status_of(&current, "button.ts:value"), "used", "{kind}: {current}");
        let (cold, _) = self::host(dir.path(), WORKER);
        assert_eq!(call_in(&cold, 60).unwrap(), current);
    }
}

#[test]
fn r23_switching_a_link_updates_a_config_but_invalidates_a_changed_importer() {
    use std::os::unix::fs::symlink;
    let ios = suffixes("[\".ios\", \"\"]");
    let web = suffixes("[\".web\", \"\"]");
    let caller = importing("./button");
    let files = owned(&[("button.ios.ts", TARGET), ("button.ts", TARGET), ("caller.ts", caller.as_str())]);
    // base.json -> .cfg/pick.json -> ios.json, and then `mv .cfg/next.json .cfg/pick.json`.
    let dir = project(&files);
    fs::write(dir.path().join("tsconfig.json"), "{ \"extends\": \"./base.json\" }").unwrap();
    fs::create_dir(dir.path().join(".cfg")).unwrap();
    fs::write(dir.path().join(".cfg/ios.json"), &ios).unwrap();
    fs::write(dir.path().join(".cfg/web.json"), &web).unwrap();
    symlink("ios.json", dir.path().join(".cfg/pick.json")).unwrap();
    symlink("web.json", dir.path().join(".cfg/next.json")).unwrap();
    symlink(".cfg/pick.json", dir.path().join("base.json")).unwrap();
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    fs::rename(dir.path().join(".cfg/next.json"), dir.path().join(".cfg/pick.json")).unwrap();
    let current = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&current, "button.ts:value"), "used");
    let (cold, _) = self::host(dir.path(), WORKER);
    assert_eq!(call_in(&cold, 60).unwrap(), current);

    // The directory of an importer is a link that is set to another directory of the same files.
    let dir = project(&owned(&[("a.mjs", TARGET), ("src/caller.mjs", "// the first\n")]));
    // `tmp` is not walked, so the two directories are not files kg would index.
    fs::create_dir(dir.path().join("tmp")).unwrap();
    fs::rename(dir.path().join("src"), dir.path().join("tmp/real1")).unwrap();
    fs::create_dir(dir.path().join("tmp/real2")).unwrap();
    fs::write(dir.path().join("tmp/real2/caller.mjs"), "import '../../a.mjs'\n").unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    for name in ["tmp/real1/caller.mjs", "tmp/real2/caller.mjs"] {
        File::options().write(true).open(dir.path().join(name)).unwrap().set_modified(old).unwrap();
    }
    // `src` leads to `.hid/cur`, which leads to the first; the hidden directory is not walked, and is set to the second
    // without a change of the project's root or of any directory that holds a file of the graph.
    fs::create_dir(dir.path().join(".hid")).unwrap();
    symlink("../tmp/real1", dir.path().join(".hid/cur")).unwrap();
    symlink("../tmp/real2", dir.path().join(".hid/next")).unwrap();
    symlink(".hid/cur", dir.path().join("src")).unwrap();
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    fs::rename(dir.path().join(".hid/next"), dir.path().join(".hid/cur")).unwrap();
    stale(call_in(&host, 60), "importer's directory link, cached");
    let (cold, _) = self::host(dir.path(), WORKER);
    stale(call_in(&cold, 60), "importer's directory link, cold");
}

#[test]
fn r23_a_manifest_can_appear_in_a_directory_the_walk_leaves_out() {
    // `dist` is not walked and not in the graph; `./dist` is looked at.
    let caller = "import { value } from './dist'\nexport const other = value\n";
    let dir = project(&owned(&[("caller.js", caller)]));
    fs::create_dir(dir.path().join("dist")).unwrap();
    fs::write(dir.path().join("dist/index.js"), TARGET).unwrap();
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    call_in(&host, 60).unwrap();
    fs::write(dir.path().join("dist/package.json"), "{ \"main\": \"./index.js\" }").unwrap();
    let current = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&current, "caller.js:other"), "unreferenced");
    let (cold, _) = self::host(dir.path(), WORKER);
    assert_eq!(call_in(&cold, 60).unwrap(), current);
}

#[test]
fn r23_replacing_a_dangling_link_with_an_empty_directory_leaves_the_base_absent() {
    use std::os::unix::fs::symlink;
    let dir = project(&owned(&[("a.ts", TARGET)]));
    fs::write(dir.path().join("tsconfig.json"), "{ \"extends\": \"./generated/sub/base.json\" }").unwrap();
    symlink("never", dir.path().join("generated")).unwrap();
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    for _ in 0..2 {
        call_in(&host, 60).unwrap();
    }
    let (cold, _) = self::host(dir.path(), WORKER);
    call_in(&cold, 60).unwrap();
    // The link is replaced by a directory.
    fs::remove_file(dir.path().join("generated")).unwrap();
    fs::create_dir(dir.path().join("generated")).unwrap();
    let current = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&current, "a.ts:value"), "unreferenced");
    let (cold, _) = self::host(dir.path(), WORKER);
    assert_eq!(call_in(&cold, 60).unwrap(), current);
}

#[test]
fn r23_chmod_of_a_config_is_harmless_and_the_hint_cures_an_unsealed_source() {
    let ios = suffixes("[\".ios\", \"\"]");
    let dir = ios_project(&[("tsconfig.json", &ios)]);
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    // A change of mode only; kg then leaves a graph that is as it was alone, so its time is the same.
    fs::set_permissions(dir.path().join("tsconfig.json"), fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(reasons_of(&call_in(&host, 60).unwrap(), "button.ts"), json!(["ambiguous_import"]));
    let dir = ios_project(&[("tsconfig.json", &ios)]);
    fs::set_permissions(dir.path().join("button.ts"), fs::Permissions::from_mode(0o400)).unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    let err = stale(call_in(&host, 60), "unsealed source chmod");
    let hint = err.fields["hint"].as_str().unwrap();
    assert!(
        hint.contains(
            "rebuild with `draht-tools kg build`; if the graph did not change, `touch .planning/codebase/graph.json`"
        ),
        "{hint}"
    );
    // The hint followed: the graph is touched.
    thread::sleep(Duration::from_millis(60));
    File::options()
        .write(true)
        .open(dir.path().join(DEFAULT_CODE_GRAPH))
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    call_in(&host, 60).unwrap();
    let (cold, _) = self::host(dir.path(), WORKER);
    call_in(&cold, 60).unwrap();
}

#[test]
fn r23_a_new_report_is_harmless_and_a_neighbouring_config_is_read() {
    let dir = ios_project(&[]);
    thread::sleep(Duration::from_millis(60));
    fs::write(dir.path().join(".planning/codebase/KG_REPORT.md"), "# report\n").unwrap();
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    // A neighbouring input still counts independently of the outputs.
    thread::sleep(Duration::from_millis(60));
    fs::write(dir.path().join(".planning/codebase/tsconfig.json"), suffixes(r#"[".ios", ""]"#)).unwrap();
    assert_eq!(reasons_of(&call_in(&host, 60).unwrap(), "button.ts"), json!(["ambiguous_import"]));
}

#[test]
fn r23_a_config_beside_the_graph_or_in_the_root_with_the_graph_there_is_an_input() {
    let ios = suffixes("[\".ios\", \"\"]");
    let caller = importing("./button");
    let files = owned(&[("button.ios.ts", TARGET), ("button.ts", TARGET), ("caller.ts", caller.as_str())]);
    for first_visit in [false, true] {
        let dir = project(&files);
        fs::write(dir.path().join(".planning/codebase/tsconfig.json"), &ios).unwrap();
        settle_graph(dir.path());
        let (host, _) = self::host(dir.path(), WORKER);
        if first_visit {
            call_in(&host, 60).unwrap();
        }
        fs::remove_file(dir.path().join(".planning/codebase/tsconfig.json")).unwrap();
        assert_eq!(status_of(&call_in(&host, 60).unwrap(), "button.ts:value"), "used");
    }
    // The graph at the root of the project.
    for first_visit in [false, true] {
        let dir = project(&files);
        fs::write(dir.path().join("tsconfig.json"), &ios).unwrap();
        fs::rename(dir.path().join(DEFAULT_CODE_GRAPH), dir.path().join("graph.json")).unwrap();
        fs::remove_dir_all(dir.path().join(".planning")).unwrap();
        let _ = fs::create_dir(dir.path().join(".ader"));
        thread::sleep(Duration::from_millis(60));
        File::options()
            .write(true)
            .open(dir.path().join("graph.json"))
            .unwrap()
            .set_modified(SystemTime::now())
            .unwrap();
        thread::sleep(Duration::from_millis(60));
        let host = host_configured(dir.path(), |c| c.code.graph = Some("graph.json".into()));
        if first_visit {
            call_fn(&host, "code.exports", json!({})).unwrap();
        }
        fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
        assert_eq!(status_of(&call_in(&host, 60).unwrap(), "button.ts:value"), "used");
    }
}

#[test]
fn r23_an_importer_still_in_the_graph_counts_even_if_git_now_ignores_it() {
    let files = owned(&[("a.ts", TARGET), ("use.ts", &importing("./a"))]);
    let git = |dir: &Path| {
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap()
            .success());
    };
    // A .gitignore that ignores itself, and then also use.ts.
    let dir = project(&files);
    git(dir.path());
    fs::write(dir.path().join(".gitignore"), ".gitignore\n").unwrap();
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    let mut text = fs::read_to_string(dir.path().join(".gitignore")).unwrap();
    text.push_str("use.ts\n");
    fs::write(dir.path().join(".gitignore"), text).unwrap();
    let current = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&current, "a.ts:value"), "used");
    let (cold, _) = self::host(dir.path(), WORKER);
    assert_eq!(call_in(&cold, 60).unwrap(), current);
    // The repository's own exclude file.
    let dir = project(&files);
    git(dir.path());
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join(".git/info/exclude"))
        .unwrap()
        .write_all(b"use.ts\n")
        .unwrap();
    let current = call_in(&host, 60).unwrap();
    assert_eq!(status_of(&current, "a.ts:value"), "used");
    let (cold, _) = self::host(dir.path(), WORKER);
    assert_eq!(call_in(&cold, 60).unwrap(), current);
}

#[test]
fn r23_a_graph_edited_in_place_with_its_time_kept_is_read_again() {
    let dir = project(&owned(&[("a.ts", TARGET)]));
    settle_graph(dir.path());
    let (host, _) = self::host(dir.path(), WORKER);
    call_in(&host, 60).unwrap();
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    let text = fs::read_to_string(&graph).unwrap();
    // The same length, and not a graph.
    rewrite_in_place(&graph, &"x".repeat(text.len()));
    let err = call_in(&host, 60).unwrap_err();
    assert_eq!(err.fields["code"], "graph_invalid", "{err:?}");
}

#[path = "code_isolation/freshness.rs"]
mod freshness;
