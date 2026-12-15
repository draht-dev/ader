//! The process between ader and the program. It exists so that no descendant outlives the
//! call: it is a child subreaper, so every orphan of the program becomes its child, and it
//! kills them all when the program is done or when ader asks it to stop. Where a delegated
//! cgroup exists it uses `cgroup.kill` as well. A cleanup that cannot be completed is an error
//! (exit [`crate::SETUP_EXIT`] with a message), never a silent success.

use std::fs::File;
use std::io::BufReader;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use rustix::process::{getpid, set_child_subreaper, set_parent_process_death_signal, Signal};
use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;

use crate::cgroup::Cgroup;
use crate::spec::{Backend, Spec};
use crate::{bwrap, fail, procs, APPLY, SETUP_EXIT, SETUP_FAILED};

/// Exit code after a SIGTERM from ader (128 + 15).
const TERMINATED: i32 = 143;

pub fn read_spec(path: &Path) -> Result<Spec, String> {
    let file = File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_reader(BufReader::new(file)).map_err(|e| format!("invalid job description: {e}"))
}

type Shared = Arc<Mutex<Option<Cgroup>>>;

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
    let watcher = thread::Builder::new().name("sigterm".into()).spawn(move || {
        if signals.forever().next().is_some() {
            let code = match cleanup(&on_term) {
                Ok(()) => TERMINATED,
                Err(e) => {
                    eprintln!("{SETUP_FAILED} cleanup after SIGTERM is incomplete: {e}");
                    i32::from(SETUP_EXIT)
                }
            };
            std::process::exit(code);
        }
    });
    if let Err(e) = watcher {
        return fail(&format!("cannot start the signal thread: {e}"));
    }

    let mut command = match (spec.backend, &spec.bwrap) {
        (Backend::Landlock, _) => Command::new(&helper),
        (Backend::Bwrap, Some(bwrap)) => {
            let mut command = Command::new(bwrap.to_path());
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
    let status = child.wait();
    if let Err(e) = cleanup(&cgroup) {
        return fail(&format!("cleanup is incomplete, a process may still be running: {e}"));
    }
    match status {
        Ok(status) => {
            let code = status.code().or_else(|| status.signal().map(|s| 128 + s)).unwrap_or(1);
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Err(e) => fail(&format!("waiting for the program failed: {e}")),
    }
}
