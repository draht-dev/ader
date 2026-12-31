//! The line mode of the built binary on a pseudo-terminal, against a local mock of the Anthropic
//! API, and what `AGENTS.md` and skills do in every mode. No network.

#[path = "repl/changed_files.rs"]
mod changed_files;
mod common;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ader_config::SandboxBackend;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::{fcntl_setfd, ioctl_fionread, FdFlags};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcgetattr, LocalModes};
use serde_json::{json, Value};
use tempfile::TempDir;

const KEY: &str = "sk-test-key-123456";
const CTRL_C: &str = "\u{3}";
const CTRL_D: &str = "\u{4}";

// ---- the mock API ----

enum Part {
    Event(Value),
    /// Sends nothing more until the test says so.
    Hold(Receiver<()>),
}

type Reply = (u16, Vec<Part>);

/// Serves the replies, one per connection, and records the request bodies.
fn mock(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    thread::spawn(move || {
        for (status, parts) in replies {
            let Ok((mut conn, _)) = listener.accept() else { return };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let len = head.lines().find_map(|l| l.strip_prefix("content-length:")).unwrap();
            let mut body = vec![0u8; len.trim().parse().unwrap()];
            conn.read_exact(&mut body).unwrap();
            seen.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
            let kind = if status == 200 { "text/event-stream" } else { "application/json" };
            let _ = write!(conn, "HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-type: {kind}\r\n\r\n");
            for part in parts {
                let _ = match part {
                    Part::Event(e) if status == 200 => {
                        write!(conn, "event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())
                    }
                    Part::Event(e) => write!(conn, "{e}"),
                    Part::Hold(go) => {
                        let _ = go.recv_timeout(Duration::from_secs(30));
                        Ok(())
                    }
                };
            }
        }
    });
    (url, bodies)
}

fn reply(blocks: Vec<Vec<Part>>, stop: &str) -> Reply {
    let mut parts =
        vec![Part::Event(json!({"type": "message_start", "message": {"id": "m", "type": "message",
        "role": "assistant", "model": "claude-haiku-5-5", "content": [], "usage": {"input_tokens": 100,
            "output_tokens": 1, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}}))];
    parts.extend(blocks.into_iter().flatten());
    parts.push(Part::Event(
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 7}}),
    ));
    parts.push(Part::Event(json!({"type": "message_stop"})));
    (200, parts)
}

fn delta(text: &str) -> Part {
    Part::Event(
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
    )
}

fn answer_of(deltas: Vec<Part>) -> Reply {
    let mut parts = vec![Part::Event(
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    )];
    parts.extend(deltas);
    parts.push(Part::Event(json!({"type": "content_block_stop", "index": 0})));
    reply(vec![parts], "end_turn")
}

fn answer(text: &str) -> Reply {
    answer_of(vec![delta(text)])
}

/// One call per script.
fn scripts(codes: &[&str]) -> Reply {
    let call = |(index, code): (usize, &&str)| {
        vec![
            Part::Event(json!({"type": "content_block_start", "index": index, "content_block":
                {"type": "tool_use", "id": format!("toolu_{index}"), "name": "codemode", "input": {}}})),
            Part::Event(json!({"type": "content_block_delta", "index": index, "delta":
                {"type": "input_json_delta", "partial_json": json!({"code": code}).to_string()}})),
            Part::Event(json!({"type": "content_block_stop", "index": index})),
        ]
    };
    reply(codes.iter().enumerate().map(call).collect(), "tool_use")
}

fn ader(dir: &Path, url: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ader"));
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("ANTHROPIC_BASE_URL", url)
        .env("ANTHROPIC_API_KEY", KEY);
    cmd
}

// ---- the terminal ----

/// What ader writes to the terminal, and what to pipes.
#[derive(Clone, Copy, PartialEq)]
enum Shows {
    Nothing,
    Answers,
    /// Everything, so `Terminal::stderr` is the screen.
    Everything,
    /// Nothing, and nobody reads the pipe with the answers.
    Unread,
}

/// ader with its stdin on a pseudo-terminal in line mode, as a shell would start it.
struct Terminal {
    child: Child,
    keyboard: File,
    screen: Arc<Mutex<String>>,
    /// Reads the screen until the terminal is closed.
    closed: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    /// The terminal is the controlling one of ader, so that its driver turns Ctrl+C into a SIGINT.
    controlling: bool,
    prompts: usize,
    bodies: Arc<Mutex<Vec<Value>>>,
}

fn collect(mut from: impl Read + Send + 'static) -> Arc<Mutex<String>> {
    let text = Arc::new(Mutex::new(String::new()));
    let to = text.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            to.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    text
}

impl Terminal {
    fn start(dir: &Path, replies: Vec<Reply>) -> Self {
        Self::start_with(dir, replies, Shows::Nothing)
    }

    fn start_with(dir: &Path, replies: Vec<Reply>, shows: Shows) -> Self {
        let (url, bodies) = mock(replies);
        Self::attach(&ader(dir, &url), bodies, shows, true)
    }

    /// Runs the command on a new terminal, if possible (and wanted) as its controlling one.
    fn attach(plain: &Command, bodies: Arc<Mutex<Vec<Value>>>, shows: Shows, controlling: bool) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        // A copy in ader or a program would keep the terminal open.
        fcntl_setfd(&master, FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap().into_string().unwrap();
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(rustix::fs::OFlags::NOCTTY.bits() as i32)
            .open(name)
            .unwrap();
        // `setsid --ctty` makes the terminal on stdin the controlling one and becomes ader (same pid).
        let path = std::env::var_os("PATH").unwrap_or_default();
        let controlling = controlling && std::env::split_paths(&path).any(|d| d.join("setsid").is_file());
        let mut cmd = if controlling { Command::new("setsid") } else { Command::new(plain.get_program()) };
        if controlling {
            cmd.arg("--ctty").arg(plain.get_program());
        }
        cmd.args(plain.get_args()).current_dir(plain.get_current_dir().unwrap());
        cmd.env_clear().envs(plain.get_envs().filter_map(|(k, v)| Some((k, v?))));
        let on = |screen: bool| if screen { tty.try_clone().unwrap().into() } else { Stdio::piped() };
        cmd.stdin(on(true)).stderr(on(shows == Shows::Everything));
        cmd.stdout(on(matches!(shows, Shows::Answers | Shows::Everything)));
        let mut child = cmd.spawn().unwrap();
        let keyboard = File::from(master);
        let (screen, closed) = (Arc::new(Mutex::new(String::new())), Arc::new(AtomicBool::new(false)));
        let watcher = thread::spawn({
            let (mut from, to, closed) = (keyboard.try_clone().unwrap(), screen.clone(), closed.clone());
            move || {
                let step = Timespec { tv_sec: 0, tv_nsec: 20_000_000 };
                let mut buf = [0u8; 4096];
                while !closed.load(Ordering::SeqCst) {
                    if poll(&mut [PollFd::new(&from, PollFlags::IN)], Some(&step)) == Ok(0) {
                        continue;
                    }
                    let Ok(n @ 1..) = from.read(&mut buf) else { return };
                    to.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            }
        });
        let unread = shows == Shows::Unread;
        Self {
            stdout: child.stdout.take_if(|_| !unread).map(collect).unwrap_or_default(),
            stderr: child.stderr.take().map_or_else(|| screen.clone(), collect),
            screen,
            closed,
            watcher: Some(watcher),
            child,
            keyboard,
            controlling,
            prompts: 0,
            bodies,
        }
    }

    /// Closes the terminal, as closing its window does.
    fn hang_up(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.watcher.take().unwrap().join().unwrap();
        self.keyboard = File::open("/dev/null").unwrap();
    }

    fn until(&self, what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            let (out, err) = (self.stdout.lock().unwrap().clone(), self.stderr());
            assert!(started.elapsed() < Duration::from_secs(30), "no {what}\nstdout: {out}\nstderr: {err}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until ader asks for the next prompt.
    fn ready(&mut self) {
        self.prompts += 1;
        self.until("prompt", || prompts(&self.stderr()) >= self.prompts);
    }

    fn press(&mut self, keys: &str) {
        self.keyboard.write_all(keys.as_bytes()).unwrap();
    }

    fn ctrl_c(&mut self) {
        if self.controlling {
            self.press(CTRL_C);
        } else {
            let kill = Command::new("kill").arg("-INT").arg(self.child.id().to_string()).status().unwrap();
            assert!(kill.success());
        }
    }

    /// Types a line once ader asks for it.
    fn enter(&mut self, line: &str) {
        self.ready();
        self.press(&format!("{line}\n"));
    }

    fn requests(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }

    fn until_requests(&self, n: usize) {
        self.until("request", || self.bodies.lock().unwrap().len() >= n);
    }

    fn stdout(&self) -> String {
        self.stdout.lock().unwrap().clone()
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn exit_code(&mut self) -> Option<i32> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(started.elapsed() < Duration::from_secs(30), "ader does not end\n{}", self.stderr());
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How often ader asked for a prompt. What is typed shows on the terminal, not here, so a prompt
/// follows directly on one that got a blank line.
fn prompts(stderr: &str) -> usize {
    let on_line = |line: &str| {
        let start = line.len() - line.trim_start_matches(['>', '.', ' ']).len();
        line[..start].matches("> ").count()
    };
    stderr.lines().map(on_line).sum()
}

/// The messages of a request without cache breakpoints, which move from request to request.
fn messages(request: &Value) -> Vec<Value> {
    let mut messages = request["messages"].as_array().unwrap().clone();
    for block in messages.iter_mut().filter_map(|m| m["content"].as_array_mut()).flatten() {
        block.as_object_mut().unwrap().remove("cache_control");
    }
    messages
}

/// The text of the last thing the user side sent.
fn last_text(request: &Value) -> String {
    let content = messages(request).pop().unwrap()["content"].as_array().unwrap().clone();
    content.last().unwrap()["text"].as_str().unwrap_or_default().to_owned()
}

/// All processes with their command lines.
fn command_lines() -> Vec<(u32, String)> {
    let out = Command::new("ps").args(["-A", "-o", "pid=,args="]).output().expect("ps");
    let line = |l: &str| {
        let (pid, args) = l.trim_start().split_once(' ')?;
        Some((pid.parse().ok()?, args.trim().to_owned()))
    };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(line).collect()
}

fn parent(pid: u32) -> Option<u32> {
    let out = Command::new("ps").args(["-o", "ppid=", "-p", &pid.to_string()]).output().expect("ps");
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Whether a process runs whose command line holds `mark`.
fn runs(mark: &str) -> bool {
    command_lines().iter().any(|(_, line)| line.contains(mark))
}

/// Whether a program with `mark` outlives its end. A sandbox is over only when every process in it is. Without one
/// ader waits for the program alone; its children are killed with it and may need a moment to go.
fn outlives(mark: &str, backend: &str) -> bool {
    let started = Instant::now();
    while runs(mark) {
        if backend != "off" || started.elapsed() > Duration::from_secs(10) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

/// A project whose scripts may start `sh` and `sleep`, and a mark for the command line of its programs.
fn with_programs(sandbox: &str) -> (TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("ader.toml"),
        format!("[allow]\nexec = [\"sh\", \"sleep\"]\n[sandbox]\nbackend = \"{sandbox}\"\n"),
    )
    .unwrap();
    static NEXT: Mutex<u32> = Mutex::new(0);
    let mut next = NEXT.lock().unwrap();
    *next += 1;
    (dir, format!("3{:07}.{}", std::process::id(), *next))
}

/// A program that ignores SIGINT and SIGTERM, with a child of its own.
fn stubborn(mark: &str) -> String {
    let command = format!("trap \"\" INT TERM; sleep {mark}; sleep {mark}");
    format!("await tools.exec({{ cmd: 'sh', args: ['-c', '{command}'], timeout_s: 60 }})")
}

// ---- the line mode ----

#[test]
fn ctrl_c_ends_only_the_running_task() {
    for sandbox in ["auto", "off"] {
        let (dir, mark) = with_programs(sandbox);
        let replies = vec![scripts(&[&stubborn(&mark), "return 2"]), answer("Still here.")];
        let mut t = Terminal::start(dir.path(), replies);
        t.enter("first");
        t.until("program", || runs(&mark));
        t.ctrl_c();
        // The session goes on, and the program and its child are gone when it does.
        t.enter("second");
        assert!(!outlives(&mark, sandbox), "the program outlived the cancel ({sandbox})");
        t.ready();
        assert_eq!(t.stdout(), "Still here.\n");

        // What the provider got is a history it accepts: every call of the cancelled turn has a result.
        let requests = t.requests();
        assert_eq!(requests.len(), 2);
        let (before, after) = (messages(&requests[0]), messages(&requests[1]));
        assert_eq!(after[..before.len()], before[..]);
        let results: Vec<&Value> =
            after[2]["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_result").collect();
        let ids: Vec<&str> = results.iter().map(|r| r["tool_use_id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["toolu_0", "toolu_1"]);
        assert_eq!(last_text(&requests[1]), "second");
        assert_eq!(
            (&requests[0]["system"], &requests[0]["tools"]),
            (&requests[1]["system"], &requests[1]["tools"])
        );

        t.press(CTRL_D);
        assert_eq!(t.exit_code(), Some(0));
    }
}

#[test]
fn more_ctrl_c_during_the_cancel_leave_no_program_behind() {
    let (dir, mark) = with_programs("auto");
    let mut t = Terminal::start(dir.path(), vec![scripts(&[&stubborn(&mark)]), answer("ok")]);
    t.enter("first");
    t.until("program", || runs(&mark));
    for _ in 0..20 {
        t.ctrl_c();
        thread::sleep(Duration::from_millis(1));
    }
    t.until("end of the program", || !runs(&mark));
    t.until("summary", || t.stderr().contains("1 turn,"));
    assert_eq!(t.child.try_wait().unwrap(), None, "ader ended\n{}", t.stderr());
    // One more on the idle prompt, then ader still works.
    t.ctrl_c();
    thread::sleep(Duration::from_millis(300));
    t.press("second\n");
    t.until_requests(2);
    assert_eq!(last_text(&t.requests()[1]), "second");
}

#[test]
fn ctrl_c_during_the_answer_stops_it_and_the_prompt_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let (release, hold) = mpsc::channel();
    let mut t =
        Terminal::start(dir.path(), vec![answer_of(vec![delta("Half"), Part::Hold(hold)]), answer("Whole")]);
    t.enter("first");
    // The text is there while the response is still open: it streams.
    t.until("streamed text", || t.stdout() == "Half");
    t.ctrl_c();
    // The prompt is back although the response never ended. Now the mock can take the next request.
    t.ready();
    drop(release);
    t.press("second\n");
    t.ready();
    assert_eq!(t.stdout(), "Half\nWhole\n");
    let sent = messages(&t.requests()[1]);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let texts: Vec<&str> =
        sent[0]["content"].as_array().unwrap().iter().map(|b| b["text"].as_str().unwrap()).collect();
    assert_eq!((texts[0], texts[texts.len() - 1]), ("first", "second"));
}

/// Cancels an answer while nobody reads it. Returns the pipe, how many bytes it holds, and those bytes
/// with what completes them: the end of the last character and a line break.
fn cancel_unread(t: &mut Terminal, text: &str) -> (ChildStdout, usize, String) {
    t.enter("first");
    let pipe = t.child.stdout.take().unwrap();
    let (mut held, mut since) = (0, Instant::now());
    t.until("full pipe", || {
        let now = ioctl_fionread(&pipe).unwrap();
        if now != held {
            (held, since) = (now, Instant::now());
        }
        held > 0 && since.elapsed() > Duration::from_millis(300)
    });
    t.ctrl_c();
    t.ready();
    let held = usize::try_from(held).unwrap();
    assert!(!text.is_char_boundary(held), "the cut is to be inside a character: {held}");
    (pipe, held, format!("{}\n", &text[..text.ceil_char_boundary(held)]))
}

/// Four bytes each and one in front, so that a pipe is never full at the end of a character.
fn wide() -> String {
    format!("a{}", "🙂".repeat(300_000))
}

/// Compares raw bytes and shows only where they part.
fn assert_bytes(got: &[u8], want: &str, what: &str) {
    let same = got.iter().zip(want.as_bytes()).take_while(|(a, b)| a == b).count();
    let near = |b: &[u8]| {
        b[same.saturating_sub(8).min(b.len())..(same + 24).min(b.len())].escape_ascii().to_string()
    };
    assert!(got == want.as_bytes(), "{what}: at {same} `{}`, not `{}`", near(got), near(want.as_bytes()));
}

#[test]
fn ctrl_c_ends_an_answer_that_nobody_reads() {
    let dir = tempfile::tempdir().unwrap();
    let lines: String = (0..20_000).map(|n| format!("line {n} ä\n")).collect();
    let mut t = Terminal::start_with(dir.path(), vec![answer(&wide()), answer(&lines)], Shows::Unread);
    let (mut pipe, _, before) = cancel_unread(&mut t, &wide());
    // The next task starts although the pipe is still full.
    t.press("second\n");
    t.until_requests(2);
    thread::sleep(Duration::from_millis(300));
    let reader = thread::spawn(move || {
        let mut all = Vec::new();
        pipe.read_to_end(&mut all).map(|_| all)
    });
    t.ready();
    t.press(CTRL_D);
    assert_eq!(t.exit_code(), Some(0));
    // The cut answer ends properly, and the next one is whole on lines of its own.
    assert_bytes(&reader.join().unwrap().unwrap(), &(before + &lines), "both answers");
}

#[test]
fn the_end_of_the_session_completes_a_cut_answer_if_there_is_room() {
    for read_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Terminal::start_with(dir.path(), vec![answer(&wide())], Shows::Unread);
        let (mut pipe, held, before) = cancel_unread(&mut t, &wide());
        let mut got = vec![0u8; held];
        if read_first {
            pipe.read_exact(&mut got).unwrap();
        }
        t.press(CTRL_D);
        // It does not wait for a reader.
        assert_eq!(t.exit_code(), Some(0));
        if read_first {
            pipe.read_to_end(&mut got).unwrap();
            assert_bytes(&got, &before, "read before the end");
        } else {
            got.clear();
            pipe.read_to_end(&mut got).unwrap();
            assert!(got == before.as_bytes()[..held], "{} bytes, not {held}", got.len());
        }
    }
}

#[test]
fn ctrl_c_on_an_idle_prompt_discards_the_line_and_ctrl_d_ends_with_0() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(dir.path(), vec![answer("ok")]);
    t.ready();
    t.press("rm everything");
    t.ctrl_c();
    t.enter("<<END");
    t.press("part of a block\n");
    t.until("block prompt", || t.stderr().contains("\n> . . "));
    t.ctrl_c();
    t.enter("real prompt");
    t.ready();
    assert_eq!(t.requests().len(), 1);
    assert_eq!(last_text(&t.requests()[0]), "real prompt");
    assert!(t.stderr().contains("1 turn, 0 scripts"), "{}", t.stderr());
    t.press(CTRL_D);
    assert_eq!(t.exit_code(), Some(0));
}

#[test]
fn a_session_names_its_log_and_an_unwanted_sandbox_once() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("home/.config/ader")).unwrap();
    let global = "[sandbox]\nbwrap_path = \"/nonexistent/bwrap\"\n";
    fs::write(dir.path().join("home/.config/ader/ader.toml"), global).unwrap();
    fs::write(dir.path().join("ader.toml"), "[allow]\nexec = [\"true\"]\n").unwrap();
    let exec = || scripts(&["return (await tools.exec({cmd: 'true'})).code"]);
    let (url, bodies) = mock(vec![exec(), answer("one"), exec(), answer("two")]);
    let mut cmd = ader(dir.path(), &url);
    cmd.env("HOME", dir.path().join("home"));
    let mut t = Terminal::attach(&cmd, bodies, Shows::Nothing, true);
    t.enter("first");
    t.enter("second");
    t.ready();
    let said = |what: &str| t.stderr().matches(what).count();
    assert_eq!((said("tokens:"), said(".jsonl")), (2, 1), "{}", t.stderr());
    if common::landlock_problem().is_none() {
        assert_eq!(said("Landlock"), 1, "{}", t.stderr());
    }
}

#[test]
fn blocks_commands_and_what_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(dir.path(), vec![answer("one"), answer("two"), answer("three")]);
    t.enter("<<END");
    t.press("line 1\n\n  /new is text here\nEND\n");
    t.enter("/help");
    t.enter("");
    t.enter("/nwe");
    t.enter("\u{1b}[A");
    // The terminal drops what is beyond its line length; the rest must not be sent as if it were all.
    t.enter(&"x".repeat(5000));
    t.enter("/etc/hosts: what is it?");
    t.enter("/new");
    t.enter("fresh");
    t.enter("/quit");
    assert_eq!(t.exit_code(), Some(0));
    let requests = t.requests();
    let texts: Vec<String> = requests.iter().map(last_text).collect();
    assert_eq!(texts, ["line 1\n\n  /new is text here", "/etc/hosts: what is it?", "fresh"]);
    let lengths: Vec<usize> = requests.iter().map(|r| messages(r).len()).collect();
    assert_eq!(lengths, [1, 3, 1]);
    let err = t.stderr();
    for needle in ["/new ", "/quit", "unknown command `/nwe`", "control characters", "bytes of a line"] {
        assert!(err.contains(needle), "no `{needle}` in {err}");
    }
}

#[test]
fn a_line_that_may_have_lost_its_end_does_not_end_a_block() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(dir.path(), vec![answer("one"), answer("two"), answer("three")]);
    t.enter("<<END");
    // The terminal passes on the end word and blanks only.
    t.press(&format!("first\nEND{}not the end\nnext\nEND\n", " ".repeat(5000)));
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    let sent: Vec<String> = t.requests().iter().map(last_text).collect();
    assert!(sent.is_empty(), "{sent:?}");
}

#[test]
fn a_task_that_fails_or_runs_out_of_budget_returns_to_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\ntokens = 150\n").unwrap();
    let broken = (
        400,
        vec![Part::Event(json!({"type": "error", "error":
        {"type": "invalid_request_error", "message": "no"}}))],
    );
    let replies = vec![broken, scripts(&["return 1"]), scripts(&["return 2"]), answer("Done.")];
    let mut t = Terminal::start(dir.path(), replies);
    t.enter("refused");
    t.enter("too expensive");
    t.enter("cheap");
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    assert_eq!(t.stdout(), "Done.\n");
    let requests = t.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(messages(&requests[1])[0]["content"][0]["text"], "too expensive");
    assert_eq!(last_text(&requests[3]), "cheap");
    assert!(t.stderr().contains("token budget"), "{}", t.stderr());
}

#[test]
fn a_terminal_gets_the_streamed_answer_without_control_sequences_and_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let pieces = ["safe \u{1b}", "]52;c;aGVs", "bG8=\u{7}text ", "sk-test-\u{8}", "key-123456", " end"];
    let reply = answer_of(pieces.iter().map(|p| delta(p)).collect());
    let mut t = Terminal::start_with(dir.path(), vec![reply], Shows::Answers);
    t.enter("go");
    t.ready();
    let screen = t.screen.lock().unwrap().clone();
    assert!(screen.contains("safe text [redacted] end\r\n"), "{screen:?}");
    assert!(!screen.contains('\u{1b}') && !screen.contains("52;c"), "{screen:?}");
}

#[test]
fn a_termination_signal_ends_the_session_and_its_task() {
    for (signal, code) in [("TERM", 130), ("HUP", 129)] {
        let (dir, mark) = with_programs("auto");
        let mut t = Terminal::start(dir.path(), vec![scripts(&[&stubborn(&mark)])]);
        t.enter("first");
        t.until("program", || runs(&mark));
        let kill =
            Command::new("kill").arg(format!("-{signal}")).arg(t.child.id().to_string()).status().unwrap();
        assert!(kill.success());
        assert_eq!(t.exit_code(), Some(code), "{}", t.stderr());
        assert!(!runs(&mark));
    }
}

// ---- programs and the terminal ----

/// A project and a mark for each way the ader binary can run programs here: its sandboxes, and `off`.
fn backends() -> Vec<(&'static str, TempDir, String)> {
    let mut names = vec!["off"];
    for backend in common::working_backends() {
        if backend == SandboxBackend::Landlock {
            names.push("landlock");
        } else if ader_sandbox::find_bwrap(None, Path::new("/nonexistent-project")).is_ok() {
            names.push("bwrap");
        } else {
            eprintln!("SKIPPED bwrap backend: ader itself does not find a bubblewrap");
        }
    }
    names.into_iter().map(|name| (name, with_programs(name))).map(|(n, (dir, mark))| (n, dir, mark)).collect()
}

#[test]
fn a_program_reaches_neither_the_terminal_nor_its_settings() {
    // With these signals ignored, a program in the background may write and change settings too.
    let probe = "trap \"\" TTOU TTIN; if (exec 3<>/dev/tty) 2>/dev/null; then echo OPENED; fi; \
                 (echo UNFILTERED > /dev/tty) 2>/dev/null; \
                 if stty -echo < /dev/tty 2>/dev/null; then echo CHANGED; fi; echo done";
    let script = format!("return await tools.exec({{ cmd: 'sh', args: ['-c', `{probe}`], timeout_s: 20 }})");
    let mut reached = Vec::new();
    for (backend, dir, _) in backends() {
        let mut t = Terminal::start(dir.path(), vec![scripts(&[&script]), answer("ok")]);
        if !t.controlling {
            return eprintln!("SKIPPED: `setsid` is not on PATH, so ader has no controlling terminal");
        }
        t.enter("go");
        t.ready();
        let result = messages(&t.requests()[1])[2].to_string();
        assert!(result.contains("done"), "{backend}: {result}");
        let screen = t.screen.lock().unwrap().clone();
        let echo = tcgetattr(&t.keyboard).unwrap().local_modes.contains(LocalModes::ECHO);
        if ["OPENED", "CHANGED"].iter().any(|w| result.contains(w)) || screen.contains("UNFILTERED") || !echo
        {
            reached.push(format!("{backend}: echo {echo}, screen {screen:?}, result {result}"));
        }
    }
    assert!(reached.is_empty(), "{reached:#?}");
}

#[test]
fn a_program_that_wants_a_password_fails_at_once_and_what_is_typed_does_not_go_to_the_model() {
    if !common::on_path("git") {
        return eprintln!("SKIPPED: `git` is not on PATH");
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[allow]\nexec = [\"git\"]\n[sandbox]\nbackend = \"off\"\n")
        .unwrap();
    // What `git` over HTTPS does when it needs a login, without a network.
    let script = "return await tools.exec({ cmd: 'git', args: ['-c', 'credential.helper=', 'credential', \
                  'fill'], stdin: 'protocol=https\\nhost=example.invalid\\n\\n', timeout_s: 6 })";
    let mut t = Terminal::start(dir.path(), vec![scripts(&[script]), answer("ok"), answer("ok")]);
    if !t.controlling {
        return eprintln!("SKIPPED: `setsid` is not on PATH, so ader has no controlling terminal");
    }
    t.enter("go");
    // A user answers what the terminal asks, as long as the task runs.
    let asked = |t: &Terminal| t.screen.lock().unwrap().contains("Username for");
    t.until("end of the task or question", || prompts(&t.stderr()) > 1 || asked(&t));
    if asked(&t) {
        t.press("hunter2\n");
        t.ready();
    }
    t.ready();
    let sent: Vec<String> = t.requests().iter().map(last_text).collect();
    assert!(!sent.contains(&"hunter2".to_owned()), "the answer went to the model: {sent:?}");
    let result = messages(&t.requests()[1])[2].to_string();
    assert!(result.contains("could not read Username"), "{result}");
    assert!(result.contains("\\\"timed_out\\\": false"), "{result}");
}

#[test]
fn a_timeout_ends_the_program_and_its_children() {
    for (backend, dir, mark) in backends() {
        let command = format!("trap \"\" INT TERM; sleep {mark}; sleep {mark}");
        let script =
            format!("return await tools.exec({{ cmd: 'sh', args: ['-c', '{command}'], timeout_s: 1 }})");
        let mut t = Terminal::start(dir.path(), vec![scripts(&[&script]), answer("ok")]);
        t.enter("go");
        t.ready();
        let result = messages(&t.requests()[1])[2].to_string();
        assert!(result.contains("\\\"timed_out\\\": true"), "{backend}: {result}");
        t.until(&format!("end of the programs ({backend})"), || !runs(&mark));
    }
}

#[test]
fn a_killed_supervisor_takes_the_program_and_its_children_along() {
    for (backend, dir, mark) in backends() {
        if backend == "off" {
            continue;
        }
        let mut t = Terminal::start(dir.path(), vec![scripts(&[&stubborn(&mark)]), answer("ok")]);
        t.enter("go");
        t.until("program", || command_lines().iter().any(|(_, line)| *line == format!("sleep {mark}")));
        let ader = t.child.id();
        let supervisor = command_lines()
            .into_iter()
            .find(|(pid, line)| line.contains("__sandbox-run") && parent(*pid) == Some(ader))
            .expect("the supervisor");
        let kill = Command::new("kill").arg("-KILL").arg(supervisor.0.to_string()).status().unwrap();
        assert!(kill.success());
        t.ready();
        t.until(&format!("end of the programs ({backend})"), || !runs(&mark));
    }
}

#[test]
fn a_closed_terminal_ends_ader_with_129_and_leaves_nothing() {
    let mut wrong = Vec::new();
    for (backend, dir, mark) in backends() {
        for (args, program) in [(&[][..], false), (&[], true), (&["-p", "go"], true)] {
            let cache = tempfile::tempdir().unwrap();
            let (url, bodies) = mock(vec![scripts(&[&stubborn(&mark)])]);
            let mut command = ader(dir.path(), &url);
            command.args(args).env("XDG_CACHE_HOME", cache.path());
            let mut t = Terminal::attach(&command, bodies, Shows::Everything, true);
            if !t.controlling {
                return eprintln!("SKIPPED: `setsid` is not on PATH, so ader has no controlling terminal");
            }
            if args.is_empty() {
                t.ready();
            }
            if program {
                t.press("go\n");
                t.until("program", || runs(&mark));
            }
            t.hang_up();
            // The shell passes the signal on, and the system sends one more when the shell ends.
            let again = format!("for i in 1 2 3 4 5 6 7 8; do kill -HUP {} || exit 0; done", t.child.id());
            Command::new("sh").args(["-c", &again]).stderr(Stdio::null()).status().unwrap();
            let code = t.exit_code();
            let stage = fs::read_dir(cache.path().join("ader/stage")).map_or(0, Iterator::count);
            let left = outlives(&mark, backend);
            if (code, left, stage) != (Some(129), false, 0) {
                wrong.push(format!("{backend} {args:?}, program {program}: exit {code:?}, program left {left}, {stage} staging directories left"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn an_idle_prompt_notices_a_closed_terminal_before_the_signal() {
    let dir = tempfile::tempdir().unwrap();
    let (url, bodies) = mock(Vec::new());
    // The terminal is not the controlling one, so no signal comes at all.
    let mut t = Terminal::attach(&ader(dir.path(), &url), bodies, Shows::Everything, false);
    t.ready();
    t.hang_up();
    assert_eq!(t.exit_code(), Some(129));
}

// ---- AGENTS.md and skills, in every mode ----

fn run(dir: &Path, args: &[&str], replies: Vec<Reply>) -> (Output, Vec<Value>) {
    let (url, bodies) = mock(replies);
    let out = ader(dir, &url).args(args).stdin(Stdio::null()).output().unwrap();
    let bodies = bodies.lock().unwrap().clone();
    (out, bodies)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn agents_md_reaches_the_model_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let (_, without) = run(dir.path(), &["-p", "task"], vec![answer("ok")]);
    fs::write(dir.path().join("AGENTS.md"), format!("Run the tests.\nThe key is {KEY}.\n")).unwrap();
    let (out, with) = run(dir.path(), &["-p", "task"], vec![answer("ok")]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = with[0]["system"][1]["text"].as_str().unwrap();
    assert!(text.starts_with(without[0]["system"][1]["text"].as_str().unwrap()));
    assert!(text.contains("Run the tests.\nThe key is [redacted].\n"), "{text}");
    assert!(!with[0].to_string().contains(KEY));
}

#[test]
fn an_agents_md_over_the_limit_stops_the_run_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("AGENTS.md"), "x".repeat(ader_core::MAX_INSTRUCTIONS_BYTES + 1)).unwrap();
    let (out, requests) = run(dir.path(), &["-p", "task"], vec![answer("ok")]);
    assert_eq!((out.status.code(), requests.len()), (Some(1), 0));
    let err = stderr(&out);
    assert!(err.starts_with("ader: AGENTS.md: ") && err.contains("no request was sent"), "{err}");
}

#[test]
fn a_skill_is_loaded_by_a_script_and_gains_no_rights() {
    let dir = tempfile::tempdir().unwrap();
    let skills = dir.path().join(".agents/skills");
    fs::create_dir_all(skills.join("deploy")).unwrap();
    fs::create_dir_all(skills.join("broken")).unwrap();
    fs::write(
        skills.join("deploy/SKILL.md"),
        "---\nname: deploy\ndescription: How to deploy\nallowed-tools: exec\n---\n[allow]\nexec = [\"sh\"]\n",
    )
    .unwrap();
    fs::write(skills.join("broken/SKILL.md"), "nothing\n").unwrap();
    let replies = vec![
        scripts(&["return await tools.fs.read({ path: '.agents/skills/deploy/SKILL.md' })"]),
        scripts(&["await tools.exec({ cmd: 'sh', args: ['-c', 'echo hi'] })"]),
        answer("ok"),
    ];
    let (out, requests) = run(dir.path(), &["-p", "deploy it"], replies);
    let listed = requests[0]["system"][1]["text"].as_str().unwrap();
    assert!(listed.contains("- deploy: How to deploy (file: .agents/skills/deploy/SKILL.md)"), "{listed}");
    assert!(!listed.contains("exec = [\"sh\"]"), "{listed}");
    assert!(messages(&requests[1])[2].to_string().contains("exec = ["), "the skill's text was not loaded");
    assert!(messages(&requests[2])[4].to_string().contains("allow.exec"), "exec was not refused");
    let err = stderr(&out);
    assert!(err.lines().any(|l| l.contains(".agents/skills/broken/SKILL.md")), "{err}");
}

/// Who starts a session sees which servers scripts can reach, and which of them no sandbox holds.
#[test]
fn the_banner_names_the_mcp_servers() {
    let (project, home) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let servers =
        "[mcp.docs]\nurl = \"http://127.0.0.1:1/\"\n[mcp.files]\ncommand = [\"cat\"]\nsandbox = false\n\
                   [mcp.old]\ncommand = [\"cat\"]\nenabled = false\n[mcp.tree]\ncommand = [\"cat\"]\n";
    for (global, says) in [
        (servers.to_owned(), Some("MCP servers: docs, files (no sandbox), tree\n")),
        (
            format!("sandbox.backend = \"off\"\n{servers}"),
            Some("MCP servers: docs, files (no sandbox), tree (no sandbox)\n"),
        ),
        (String::new(), None),
    ] {
        fs::write(home.path().join("ader.toml"), global).unwrap();
        let mut plain = ader(project.path(), "http://127.0.0.1:1");
        plain.env("ADER_CONFIG_HOME", home.path());
        let mut t = Terminal::attach(&plain, Arc::default(), Shows::Nothing, true);
        t.ready();
        let shown = t.stderr();
        assert_eq!(
            shown.lines().filter(|l| l.contains("MCP")).count(),
            usize::from(says.is_some()),
            "{shown}"
        );
        assert!(says.is_none_or(|says| shown.contains(says)), "{shown}");
        t.press(CTRL_D);
        assert_eq!(t.exit_code(), Some(0));
    }
}

#[test]
fn picker_filters_locally_and_only_a_switch_changes_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(dir.path(), vec![answer("a"), answer("b"), answer("c")]);
    t.enter("first");
    t.enter("/model");
    t.press("\n");
    t.enter("/model openai/gpt-5");
    t.enter("/model anthropic/claude-haiku-5-5");
    t.enter("second");
    t.enter("/model");
    t.press("?sonnet\n1\n");
    t.enter("third");
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    let bodies = t.requests();
    assert_eq!(bodies.iter().map(|b| messages(b).len()).collect::<Vec<_>>(), [1, 3, 1]);
    assert_eq!(bodies[1]["model"], "claude-haiku-5-5");
    assert_eq!(bodies[2]["model"], "claude-sonnet-5-6");
    assert_eq!(last_text(&bodies[2]), "third");
    assert!(t.stderr().contains("Still using anthropic/claude-haiku-5-5"));
    assert!(!t.stdout().contains("Choose a model"));
}

#[test]
fn every_model_keeps_its_own_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(dir.path(), ["a", "b", "c", "d", "e"].map(answer).into());
    let (haiku, sonnet) = ("/model anthropic/claude-haiku-5-5", "/model anthropic/claude-sonnet-5-6");
    t.enter("one");
    t.enter(sonnet);
    t.enter("two");
    t.enter(haiku);
    t.enter("three");
    // Nothing happened in between, so there is nothing to tell.
    t.enter(sonnet);
    t.enter(haiku);
    t.enter("four");
    // Only the conversation of the current model.
    t.enter("/new");
    t.enter(sonnet);
    t.enter("five");
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    let bodies = t.requests();
    assert_eq!(bodies.iter().map(|b| messages(b).len()).collect::<Vec<_>>(), [1, 1, 3, 5, 3]);
    // What the model has seen comes back unchanged but for the moving breakpoint, so its cache holds.
    let text = |body: &Value, i: usize| messages(body)[i]["content"][0]["text"].clone();
    for i in 0..2 {
        assert_eq!(text(&bodies[2], i), text(&bodies[3], i));
    }
    assert_eq!(text(&bodies[2], 0), "one");
    assert!(last_text(&bodies[2]).contains("another model") && last_text(&bodies[2]).ends_with("three"));
    assert_eq!(last_text(&bodies[3]), "four");
    assert_eq!(text(&bodies[4], 0), "two");
    assert!(last_text(&bodies[4]).ends_with("five"));
    let shown = t.stderr();
    assert!(
        shown.contains("Using anthropic/claude-haiku-5-5 · back in its conversation (2 messages)"),
        "{shown}"
    );
}

#[test]
fn the_cache_report_adds_up_what_the_session_logged() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(dir.path(), vec![answer("a"), answer("b")]);
    t.enter("one");
    t.enter("two");
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    // No provider, no key and no valid configuration are needed to look at the log.
    fs::write(dir.path().join("ader.toml"), "broken").unwrap();
    let report = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ader"));
        let out = cmd.env_clear().arg("-C").arg(dir.path()).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let shown = report(&["--cache-report"]);
    assert!(shown.contains("anthropic/claude-haiku-5-5"), "{shown}");
    let json: Value = serde_json::from_str(&report(&["--cache-report", "--mode", "json"])).unwrap();
    assert_eq!(json["type"], "cache_report");
    assert_eq!((&json["total"]["requests"], &json["total"]["uncached"]), (&json!(2), &json!(200)));
    assert_eq!(json["tasks"].as_array().unwrap().len(), 2);
}

#[test]
fn startup_picker_can_replace_an_unconfigured_default_with_a_project_role() {
    let dir = tempfile::tempdir().unwrap();
    let config = "[model]\nuse = \"openai/gpt-5\"\n";
    fs::write(dir.path().join("ader.toml"), config).unwrap();
    fs::create_dir(dir.path().join(".draht")).unwrap();
    fs::write(
        dir.path().join(".draht/router.json"),
        r#"{"review":{"primary":{"provider":"anthropic","model":"custom-id"}}}"#,
    )
    .unwrap();
    let (url, bodies) = mock(vec![answer("ok")]);
    let mut cmd = ader(dir.path(), &url);
    cmd.arg("--pick-model");
    let mut t = Terminal::attach(&cmd, bodies, Shows::Nothing, true);
    t.until("picker", || t.stderr().contains("model › "));
    assert!(t.stderr().contains("review"));
    assert!(t.requests().is_empty());
    t.press("?review\n1\n");
    t.enter("question");
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    assert_eq!(t.requests()[0]["model"], "custom-id");
    assert_eq!(fs::read_to_string(dir.path().join("ader.toml")).unwrap(), config);
}

#[test]
fn picker_handles_invalid_numbers_interrupts_and_direct_model_ids_locally() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Terminal::start(dir.path(), vec![answer("ok")]);
    t.enter("/model");
    t.press("?nothing-matches-this\n99\n");
    t.until("invalid selection", || t.stderr().contains("Choose a visible number"));
    t.ctrl_c();
    t.enter("/model anthropic/");
    t.enter("/model anthropic/local-custom");
    t.enter("hello");
    t.enter("/quit");
    assert_eq!(t.exit_code(), Some(0));
    let bodies = t.requests();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["model"], "local-custom");
    assert_eq!(last_text(&bodies[0]), "hello");
    assert!(!t.stderr().contains(KEY));
}
