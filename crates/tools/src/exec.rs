//! `exec`: run an allowed program without a shell.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ader_engine::HostError;
use ader_hooks::{is_secret_name, Violation, ViolationKind};
use rustix::process::{kill_process_group, Pid, Signal};
use serde_json::{json, Value};

use crate::args::{Args, Spec};
use crate::paths::Sandbox;

const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 600;
/// How long to wait for the pipes after the child is gone. A process that left its group
/// can keep them open; its output is then cut at this point.
const PIPE_GRACE: Duration = Duration::from_secs(2);

pub const EXEC: Spec = Spec {
    function: "exec",
    shape: "{ cmd: string, args?: string[], cwd?: string, stdin?: string, timeout_s?: number }",
    known: &["cmd", "args", "cwd", "stdin", "timeout_s"],
};

pub struct ExecReq {
    cmd: String,
    args: Vec<String>,
    cwd: PathBuf,
    stdin: Option<String>,
    timeout: Duration,
}

pub fn policy(sb: &Sandbox, allowed: &[String], args: &Value) -> Result<ExecReq, HostError> {
    let a = Args::parse(&EXEC, args)?;
    let cmd = a.string("cmd")?;
    let cmd_args = a.opt_string_list("args")?.unwrap_or_default();
    let cwd_raw = a.opt_string("cwd")?.unwrap_or_else(|| ".".into());
    let stdin = a.opt_string("stdin")?;
    let timeout_s = a.opt_u64("timeout_s")?.unwrap_or(DEFAULT_TIMEOUT_S);
    if !(1..=MAX_TIMEOUT_S).contains(&timeout_s) {
        return Err(a.error(format!("`timeout_s` must be between 1 and {MAX_TIMEOUT_S}")));
    }

    if cmd.contains('/') || !allowed.contains(&cmd) {
        let hint = if allowed.is_empty() {
            "No programs are allowed. Add program names to `exec` under [allow] in ader.toml to enable them."
                .to_string()
        } else {
            format!(
                "Allowed programs: {}. Pass a bare program name from this list.",
                allowed.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")
            )
        };
        return Err(Violation {
            kind: ViolationKind::Policy,
            rule: "allow.exec".into(),
            limit: None,
            used: None,
            message: format!("program `{cmd}` is not in allow.exec"),
            hint,
        }
        .into());
    }

    let cwd = sb.resolve(&cwd_raw, true)?;
    if !cwd.starts_with(sb.root()) {
        return Err(Violation {
            kind: ViolationKind::Policy,
            rule: "cwd".into(),
            limit: None,
            used: None,
            message: format!("cwd `{cwd_raw}` is outside the project"),
            hint: "Use a directory inside the project; paths are relative to the project root.".into(),
        }
        .into());
    }
    if !cwd.is_dir() {
        return Err(a.error(format!("`cwd` `{cwd_raw}` is not a directory")));
    }
    Ok(ExecReq { cmd, args: cmd_args, cwd, stdin, timeout: Duration::from_secs(timeout_s) })
}

pub fn body(req: ExecReq) -> Result<Value, HostError> {
    let mut command = Command::new(&req.cmd);
    command
        .args(&req.args)
        .current_dir(&req.cwd)
        .stdin(if req.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(is_secret_name) {
            command.env_remove(name);
        }
    }
    let mut child =
        command.spawn().map_err(|e| HostError::new(format!("exec: cannot start `{}`: {e}", req.cmd)))?;

    if let (Some(text), Some(mut pipe)) = (req.stdin, child.stdin.take()) {
        // A program that exits without reading its input closes the pipe: not an error.
        thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let stdout = child.stdout.take().map(capture);
    let stderr = child.stderr.take().map(capture);

    let (code, timed_out) = wait(&mut child, req.timeout)?;

    let deadline = Instant::now() + PIPE_GRACE;
    let collect = |c: Option<Capture>| {
        let Some(c) = c else { return String::new() };
        while !c.reader.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let bytes = c.buffer.lock().unwrap_or_else(|p| p.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (stdout, stderr) = (collect(stdout), collect(stderr));
    Ok(json!({
        "code": code,
        "stdout": stdout,
        "stderr": stderr,
        "timed_out": timed_out,
        "truncated": false,
    }))
}

struct Capture {
    buffer: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
}

/// Reads a pipe on its own thread, so neither stream can fill up and block the child.
fn capture(mut pipe: impl Read + Send + 'static) -> Capture {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let shared = Arc::clone(&buffer);
    let reader = thread::spawn(move || {
        let mut chunk = [0u8; 64 * 1024];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            shared.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&chunk[..n]);
        }
    });
    Capture { buffer, reader }
}

/// Waits for the child; on timeout kills its whole process group. Returns the exit code
/// (`None` when killed by a signal) and whether the timeout hit.
fn wait(child: &mut Child, timeout: Duration) -> Result<(Option<i32>, bool), HostError> {
    let deadline = Instant::now() + timeout;
    let wait_failed = |e| HostError::new(format!("exec: waiting for the program failed: {e}"));
    loop {
        if let Some(status) = child.try_wait().map_err(wait_failed)? {
            return Ok((status.code(), false));
        }
        if Instant::now() >= deadline {
            if let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            let _ = child.kill();
            let status = child.wait().map_err(wait_failed)?;
            return Ok((status.code(), true));
        }
        thread::sleep(Duration::from_millis(10));
    }
}
