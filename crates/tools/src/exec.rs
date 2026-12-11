//! `exec`: run an allowed program without a shell.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ader_engine::{CallContext, HostError};
use ader_hooks::{create_spill_file, is_secret_name, Redactor, Violation, ViolationKind};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::process::{kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions};
use serde_json::{json, Map, Value};

use crate::args::{Args, Spec};
use crate::paths::Sandbox;

const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 600;
/// How long to wait for the pipes after the child is gone. A process that left its group
/// can keep them open; its output is then cut at this point.
const PIPE_GRACE: Duration = Duration::from_secs(2);
/// Per stream, whatever `hooks.truncate_kb` says: past this the program is killed.
const HARD_CAP_BYTES: u64 = 64 << 20;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

pub const EXEC: Spec = Spec {
    function: "exec",
    shape: "{ cmd: string, args?: string[], cwd?: string, stdin?: string, timeout_s?: number }",
    known: &["cmd", "args", "cwd", "stdin", "timeout_s"],
};

/// An `allow.exec` name and the absolute program it resolves to, if PATH has one.
#[derive(Debug, Clone)]
pub struct Program {
    pub name: String,
    pub path: Option<PathBuf>,
}

/// Resolves each name once against `search_path`, skipping entries that are empty, relative or
/// inside the project (after canonicalization), so a script cannot get its own file run by
/// planting it where PATH looks.
pub fn resolve_programs(names: &[String], search_path: &OsStr, project_root: &Path) -> Vec<Program> {
    let dirs: Vec<PathBuf> = std::env::split_paths(search_path)
        .filter(|d| d.is_absolute())
        .filter_map(|d| d.canonicalize().ok())
        .filter(|d| !d.starts_with(project_root))
        .collect();
    let find = |name: &str| {
        dirs.iter().map(|d| d.join(name)).find(|candidate| {
            let executable =
                fs::metadata(candidate).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            // A link in a system directory must not lead back into the project either.
            executable && candidate.canonicalize().is_ok_and(|real| !real.starts_with(project_root))
        })
    };
    names.iter().map(|name| Program { name: name.clone(), path: find(name) }).collect()
}

pub struct ExecReq {
    cmd: String,
    program: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    stdin: Option<String>,
    timeout: Duration,
}

pub fn policy(sb: &Sandbox, programs: &[Program], args: &Value) -> Result<ExecReq, HostError> {
    let a = Args::parse(&EXEC, args)?;
    let cmd = a.string("cmd")?;
    let cmd_args = a.opt_string_list("args")?.unwrap_or_default();
    let cwd_raw = a.opt_string("cwd")?.unwrap_or_else(|| ".".into());
    let stdin = a.opt_string("stdin")?;
    let timeout_s = a.opt_u64("timeout_s")?.unwrap_or(DEFAULT_TIMEOUT_S);
    if !(1..=MAX_TIMEOUT_S).contains(&timeout_s) {
        return Err(a.error(format!("`timeout_s` must be between 1 and {MAX_TIMEOUT_S}")));
    }

    let Some(program) = programs.iter().find(|p| p.name == cmd) else {
        let hint = if programs.is_empty() {
            "No programs are allowed. Add program names to `exec` under [allow] in ader.toml to enable them."
                .to_string()
        } else {
            format!(
                "Allowed programs: {}. Pass a bare program name from this list.",
                programs.iter().map(|p| format!("`{}`", p.name)).collect::<Vec<_>>().join(", ")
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
    };
    let Some(path) = &program.path else {
        return Err(HostError::new(format!(
            "exec: `{cmd}` was not found on PATH (project-local, relative and empty PATH entries are ignored)"
        )));
    };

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
    Ok(ExecReq {
        cmd,
        program: path.clone(),
        args: cmd_args,
        cwd,
        stdin,
        timeout: Duration::from_secs(timeout_s),
    })
}

/// What the body needs from the host besides the request.
pub struct ExecEnv<'a> {
    pub project_root: &'a Path,
    pub redactor: &'a Redactor,
    /// `hooks.truncate_kb` in bytes.
    pub truncate_bytes: usize,
}

/// Runs the program on this thread: one poll loop feeds stdin and drains both pipes, so no
/// helper thread can outlive the call. Ends at exit, at the earlier of `timeout_s` and
/// `ctx.deadline` (the group is killed, `timed_out: true`), when a stream hits the hard cap
/// (killed, `output_cap_hit: true`) or when `ctx.cancel` is set (killed, an error).
pub fn body(req: ExecReq, env: &ExecEnv<'_>, ctx: &CallContext<'_>) -> Result<Value, HostError> {
    let start = Instant::now();
    let deadline = (start + req.timeout).min(ctx.deadline);
    if start >= deadline {
        return Err(HostError::new("exec: the script's time limit is already over"));
    }
    let mut command = Command::new(&req.program);
    command
        .arg0(&req.cmd)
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

    let setup = |what: &str, e: io::Error| HostError::new(format!("exec: cannot set up {what}: {e}"));
    let mut stdin = match (req.stdin, child.stdin.take()) {
        (Some(text), Some(pipe)) => {
            Some((nonblocking(pipe.into()).map_err(|e| setup("stdin", e))?, text.into_bytes(), 0usize))
        }
        _ => None,
    };
    let open = |pipe: Option<OwnedFd>| pipe.map(nonblocking).transpose();
    let mut out =
        Stream::new(open(child.stdout.take().map(Into::into)).map_err(|e| setup("stdout", e))?, env);
    let mut err =
        Stream::new(open(child.stderr.take().map(Into::into)).map_err(|e| setup("stderr", e))?, env);

    let pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    let kill_group = || {
        if let Some(pid) = pid {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    };
    let mut ended: Option<Instant> = None;
    let mut timed_out = false;
    loop {
        if ctx.cancel.load(Ordering::Relaxed) {
            kill_group();
            let _ = child.kill();
            let _ = child.wait();
            return Err(HostError::new("exec: cancelled; the program was killed"));
        }
        let now = Instant::now();
        if ended.is_none() {
            if exited(&mut child, pid) {
                // The program is gone but not yet reaped, so its group id cannot be reused:
                // kill what it left behind, such as a background process holding the pipes.
                kill_group();
                ended = Some(now);
            } else if now >= deadline {
                kill_group();
                timed_out = true;
                ended = Some(now);
            } else if out.cap_hit || err.cap_hit {
                kill_group();
                ended = Some(now);
            }
        }
        if let Some(at) = ended {
            if (out.pipe.is_none() && err.pipe.is_none()) || now.duration_since(at) >= PIPE_GRACE {
                break;
            }
        }

        let wait = POLL_INTERVAL.min(deadline.saturating_duration_since(now)).max(Duration::from_millis(1));
        wait_for_io(&out, &err, stdin.as_ref().map(|(f, _, _)| f), wait);
        let mut io_failed = |e: io::Error| {
            kill_group();
            let _ = child.wait();
            HostError::new(format!("exec: cannot save the program's output: {e}"))
        };
        out.drain().map_err(&mut io_failed)?;
        err.drain().map_err(&mut io_failed)?;
        if let Some((pipe, bytes, sent)) = &mut stdin {
            if feed(pipe, bytes, sent) {
                stdin = None;
            }
        }
    }
    drop(stdin);
    let status =
        child.wait().map_err(|e| HostError::new(format!("exec: waiting for the program failed: {e}")))?;

    let mut result = Map::new();
    result.insert("code".into(), json!(status.code()));
    let (stdout, out_cut) = out.finish(env, "", &mut result);
    let (stderr, err_cut) = err.finish(env, "stderr_", &mut result);
    result.insert("stdout".into(), stdout.into());
    result.insert("stderr".into(), stderr.into());
    result.insert("timed_out".into(), timed_out.into());
    let truncated = out_cut || err_cut;
    result.insert("truncated".into(), truncated.into());
    if out.cap_hit || err.cap_hit {
        result.insert("output_cap_hit".into(), true.into());
    }
    Ok(Value::Object(result))
}

fn nonblocking(fd: OwnedFd) -> io::Result<File> {
    fcntl_setfl(&fd, fcntl_getfl(&fd)? | OFlags::NONBLOCK)?;
    Ok(File::from(fd))
}

/// Whether the child has exited, without reaping it.
fn exited(child: &mut Child, pid: Option<Pid>) -> bool {
    match pid.map(|pid| {
        waitid(WaitId::Pid(pid), WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT)
    }) {
        Some(Ok(status)) => status.is_some(),
        _ => child.try_wait().ok().flatten().is_some(),
    }
}

fn wait_for_io(out: &Stream, err: &Stream, stdin: Option<&File>, timeout: Duration) {
    let mut fds = Vec::new();
    fds.extend(out.pipe.iter().map(|f| PollFd::new(f, PollFlags::IN)));
    fds.extend(err.pipe.iter().map(|f| PollFd::new(f, PollFlags::IN)));
    fds.extend(stdin.map(|f| PollFd::new(f, PollFlags::OUT)));
    let timeout = Timespec { tv_sec: 0, tv_nsec: i64::from(timeout.subsec_nanos()) };
    // An error (EINTR) just means the loop runs once more.
    let _ = poll(&mut fds, Some(&timeout));
}

/// Writes what the pipe takes. Returns true when stdin is done: all sent or the program is
/// not reading any more (not an error).
fn feed(pipe: &mut File, bytes: &[u8], sent: &mut usize) -> bool {
    while *sent < bytes.len() {
        match pipe.write(&bytes[*sent..]) {
            Ok(n) => *sent += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
    true
}

/// One output stream: the head in memory, everything past `truncate_bytes` in a spill file.
struct Stream {
    pipe: Option<File>,
    /// At most `truncate_bytes` plus the longest secret: the extra lets redaction see a
    /// secret that straddles the cut.
    head: Vec<u8>,
    head_cap: usize,
    cut_at: usize,
    total: u64,
    spill: Option<(File, String)>,
    project_root: std::path::PathBuf,
    cap_hit: bool,
}

impl Stream {
    fn new(pipe: Option<File>, env: &ExecEnv<'_>) -> Self {
        Self {
            pipe,
            head: Vec::new(),
            head_cap: env.truncate_bytes.saturating_add(env.redactor.max_secret_len()),
            cut_at: env.truncate_bytes,
            total: 0,
            spill: None,
            project_root: env.project_root.to_path_buf(),
            cap_hit: false,
        }
    }

    /// Reads what is available now; closes the stream at end of file or at the hard cap.
    fn drain(&mut self) -> io::Result<()> {
        let mut chunk = [0u8; 64 * 1024];
        while let Some(pipe) = &mut self.pipe {
            match pipe.read(&mut chunk) {
                Ok(0) => self.pipe = None,
                Ok(n) => {
                    let room = usize::try_from(HARD_CAP_BYTES - self.total).unwrap_or(usize::MAX);
                    self.accept(&chunk[..n.min(room)])?;
                    if n > room || self.total >= HARD_CAP_BYTES {
                        self.cap_hit = true;
                        self.pipe = None;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // A broken pipe is the end of the stream.
                Err(_) => self.pipe = None,
            }
        }
        Ok(())
    }

    fn accept(&mut self, chunk: &[u8]) -> io::Result<()> {
        let new_total = self.total + chunk.len() as u64;
        if self.spill.is_none() && new_total > self.cut_at as u64 {
            let (mut file, path) = create_spill_file(&self.project_root)?;
            file.write_all(&self.head)?;
            self.spill = Some((file, path));
        }
        if let Some((file, _)) = &mut self.spill {
            file.write_all(chunk)?;
        }
        let keep = self.head_cap.saturating_sub(self.head.len()).min(chunk.len());
        self.head.extend_from_slice(&chunk[..keep]);
        self.total = new_total;
        Ok(())
    }

    /// The text to return, redacted and cut to `truncate_bytes`; adds `<prefix>omitted_bytes`
    /// and `<prefix>full_output` (path relative to the project root) when it was cut; the flag
    /// says whether it was.
    /// `omitted_bytes` counts bytes of the full output not shown, so redaction that shortens
    /// text can make it off by the difference.
    fn finish(&self, env: &ExecEnv<'_>, prefix: &str, result: &mut Map<String, Value>) -> (String, bool) {
        let mut head: &[u8] = &self.head;
        if (head.len() as u64) < self.total {
            // The cut may split a character; drop the incomplete tail.
            if let Err(e) = std::str::from_utf8(head) {
                if e.error_len().is_none() {
                    head = &head[..e.valid_up_to()];
                }
            }
        }
        let mut text = env.redactor.redact_str(&String::from_utf8_lossy(head)).into_owned();
        let cut_needed = self.spill.is_some() || self.cap_hit;
        if cut_needed && text.len() > env.truncate_bytes {
            let mut cut = env.truncate_bytes;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
        }
        if cut_needed {
            result.insert(
                format!("{prefix}omitted_bytes"),
                self.total.saturating_sub(text.len() as u64).into(),
            );
            if let Some((_, path)) = &self.spill {
                result.insert(format!("{prefix}full_output"), path.clone().into());
            }
        }
        (text, cut_needed)
    }
}
