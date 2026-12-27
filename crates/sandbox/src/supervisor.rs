//! The process between ader and the program. It exists so that no descendant outlives the
//! call: it is a child subreaper, so every orphan of the program becomes its child, and it
//! kills them all when the program is done or when ader asks it to stop. Where a delegated
//! cgroup exists it uses `cgroup.kill` as well. A cleanup that cannot be completed is an error
//! (exit [`crate::SETUP_EXIT`] with a message), never a silent success.

use std::fs::File;
use std::io::{self, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;

use rustix::process::{getpid, set_child_subreaper, set_parent_process_death_signal, setsid, Signal};
use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;

use crate::cgroup::Cgroup;
use crate::spec::{Backend, Spec};
use crate::{bwrap, fail, procs, APPLY, SETUP_EXIT, SETUP_FAILED};

/// Exit code after a SIGTERM from ader (128 + 15).
const TERMINATED: u8 = 143;

pub fn read_spec(path: &Path) -> Result<Spec, String> {
    let file = File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_reader(BufReader::new(file)).map_err(|e| format!("invalid job description: {e}"))
}

static STATUS: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Records a failure in the status file of this job (see [`crate::STATUS_FILE`]).
pub fn report(message: &str) {
    if let Some(path) = STATUS.get() {
        let _ = std::fs::write(path, format!("{message}\n"));
    }
}

type Shared = Arc<Mutex<Option<Cgroup>>>;

/// Hold the mount namespace until the program and bubblewrap have exited. Otherwise the
/// last descendant can spend seconds in exit_group writing back the overlay's backing disk.
/// The supervisor starts just one child. Only bubblewrap inherits these two pipe ends and
/// consumes them before the program runs. Failure to acquire a pin keeps the ordinary wait.
fn barrier(command: &mut Command) -> io::Result<impl FnOnce() -> Option<File>> {
    let (info, report) = io::pipe()?;
    let (block, mut release) = io::pipe()?;
    rustix::io::fcntl_setfd(&report, rustix::io::FdFlags::empty())?;
    rustix::io::fcntl_setfd(&block, rustix::io::FdFlags::empty())?;
    command.arg("--info-fd").arg(report.as_raw_fd().to_string());
    command.arg("--block-fd").arg(block.as_raw_fd().to_string());
    Ok(move || {
        drop((report, block));
        let mut messages = serde_json::Deserializer::from_reader(info).into_iter::<serde_json::Value>();
        let pin = messages
            .next()
            .and_then(Result::ok)
            .and_then(|msg| msg["child-pid"].as_u64())
            .and_then(|pid| File::open(format!("/proc/{pid}/ns/mnt")).ok());
        let _ = release.write_all(&[1]);
        pin
    })
}

/// Publish the program's status only with positive proof that there are no children left.
/// The host holds this private file open from before spawn. The program can write neither
/// the live lock file nor the host's pipes after this point. EOF wakes the output poller.
fn report_reaped(spec_file: &Path, code: u8) -> io::Result<()> {
    use rustix::process::{wait, WaitOptions};
    loop {
        match wait(WaitOptions::NOHANG) {
            Ok(Some(_)) | Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::CHILD) => break,
            _ => return Ok(()),
        }
    }
    let null = File::options().write(true).open("/dev/null")?;
    File::options().write(true).open(spec_file.with_file_name("lock"))?.write_all(&[code])?;
    rustix::stdio::dup2_stdout(&null)?;
    rustix::stdio::dup2_stderr(&null)?;
    Ok(())
}

/// Ends everything below this process.
fn cleanup(cgroup: &Shared) -> Result<(), String> {
    let mut problems = Vec::new();
    if let Some(cg) = cgroup.lock().unwrap_or_else(PoisonError::into_inner).take() {
        if let Err(e) = cg.kill_and_leave() {
            problems.push(e);
        }
    }
    if let Err(e) = procs::kill_descendants() {
        problems.push(e);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

pub fn run(spec_file: &Path) -> ExitCode {
    if let Some(dir) = spec_file.parent() {
        let _ = STATUS.set(dir.join(crate::STATUS_FILE));
    }
    // Before anything is started: from here on there is no terminal, and this process leads the group
    // that ader kills as its last resort.
    if let Err(e) = setsid() {
        return fail(&format!("cannot leave the session of the terminal: {e}"));
    }
    let spec = match read_spec(spec_file) {
        Ok(spec) => spec,
        Err(e) => return fail(&e),
    };
    let helper = match std::env::current_exe() {
        Ok(path) => path,
        Err(e) => return fail(&format!("cannot find my own executable: {e}")),
    };
    // ader's death ends this process, and so the program's tree, instead of leaving it behind.
    if let Err(e) = set_parent_process_death_signal(Some(Signal::TERM)) {
        return fail(&format!("cannot register the parent death signal: {e}"));
    }
    if let Err(e) = set_child_subreaper(Some(getpid())) {
        return fail(&format!("cannot become a subreaper: {e}"));
    }
    // Only the native backend needs it: bubblewrap's PID namespace already ends everything.
    let cgroup: Shared =
        Arc::new(Mutex::new(if spec.backend == Backend::Landlock { Cgroup::enter() } else { None }));

    let mut signals = match Signals::new([SIGTERM]) {
        Ok(signals) => signals,
        Err(e) => return fail(&format!("cannot handle SIGTERM: {e}")),
    };
    let on_term = cgroup.clone();
    // The SIGTERM thread reaps the program while it cleans up, so the main thread wait then fails:
    // not an error, but the thread finishing the call.
    let terminating = Arc::new(AtomicBool::new(false));
    let terminating_in_thread = terminating.clone();
    // A stop can race with startup. Only publish completion for an already started, pinned job.
    let pinned = Arc::new(OnceLock::<std::path::PathBuf>::new());
    let pinned_on_term = pinned.clone();
    let watcher = thread::Builder::new().name("sigterm".into()).spawn(move || {
        if signals.forever().next().is_some() {
            terminating_in_thread.store(true, Ordering::SeqCst);
            let code = match cleanup(&on_term) {
                Ok(()) => {
                    if let Some(file) = pinned_on_term.get() {
                        let _ = report_reaped(file, TERMINATED);
                    }
                    TERMINATED
                }
                Err(e) => {
                    let message = format!("cleanup after SIGTERM is incomplete: {e}");
                    eprintln!("{SETUP_FAILED} {message}");
                    report(&message);
                    SETUP_EXIT
                }
            };
            std::process::exit(i32::from(code));
        }
    });
    if let Err(e) = watcher {
        return fail(&format!("cannot start the signal thread: {e}"));
    }

    let mut pin_before_start = None;
    let mut command = match (spec.backend, &spec.bwrap) {
        (Backend::Landlock, _) => Command::new(&helper),
        (Backend::Bwrap, Some(bwrap)) => {
            let mut command = Command::new(bwrap.to_path());
            if !spec.overlays.is_empty() {
                pin_before_start = barrier(&mut command).ok();
            }
            command.args(bwrap::args(&spec, &helper, Some(spec_file)));
            command.arg(&helper);
            command
        }
        (Backend::Bwrap, None) => return fail("the job description names no bwrap"),
    };
    command.arg(APPLY).arg(spec_file).env_clear();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = cleanup(&cgroup);
            return fail(&format!("cannot start the sandbox: {e}"));
        }
    };
    let namespace = pin_before_start.and_then(|acquire| acquire());
    if namespace.is_some() {
        let _ = pinned.set(spec_file.to_owned());
    }
    let status = child.wait();
    // On SIGTERM the signal thread owns the report. Keep the namespace open until it exits.
    while (status.is_err() || namespace.is_some()) && terminating.load(Ordering::SeqCst) {
        thread::park();
    }
    if let Err(e) = cleanup(&cgroup) {
        return fail(&format!("cleanup is incomplete, a process may still be running: {e}"));
    }
    match status {
        Ok(status) => {
            let code = status.code().or_else(|| status.signal().map(|s| 128 + s)).unwrap_or(1);
            let code = u8::try_from(code).unwrap_or(1);
            if namespace.is_some() {
                // If notification fails, the host still gets the same status from waitpid.
                let _ = report_reaped(spec_file, code);
                drop(namespace);
            }
            ExitCode::from(code)
        }
        Err(e) => fail(&format!("waiting for the program failed: {e}")),
    }
}
