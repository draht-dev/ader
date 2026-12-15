//! The process between ader and the program. It exists so that no descendant outlives the
//! call: it is a child subreaper, so every orphan of the program becomes its child, and it
//! kills them all when the program is done or when ader asks it to stop.

use std::fs::File;
use std::io::BufReader;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::thread;

use rustix::process::{getpid, set_child_subreaper, set_parent_process_death_signal, Signal};
use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;

use crate::spec::{Backend, Spec};
use crate::{bwrap, fail, procs, APPLY, SETUP_FAILED};

/// Exit code after a SIGTERM from ader (128 + 15).
const TERMINATED: i32 = 143;

pub fn read_spec(path: &Path) -> Result<Spec, String> {
    let file = File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_reader(BufReader::new(file)).map_err(|e| format!("invalid job description: {e}"))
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
    let _ = set_parent_process_death_signal(Some(Signal::TERM));
    if let Err(e) = set_child_subreaper(Some(getpid())) {
        return fail(&format!("cannot become a subreaper: {e}"));
    }
    match Signals::new([SIGTERM]) {
        Ok(mut signals) => {
            thread::spawn(move || {
                if signals.forever().next().is_some() {
                    procs::kill_descendants();
                    std::process::exit(TERMINATED);
                }
            });
        }
        Err(e) => return fail(&format!("cannot handle SIGTERM: {e}")),
    }

    let mut command = match (spec.backend, &spec.bwrap) {
        (Backend::Landlock, _) => Command::new(&helper),
        (Backend::Bwrap, Some(bwrap)) => {
            let mut command = Command::new(bwrap);
            command.args(bwrap::args(&spec, &helper, Some(spec_file)));
            command.arg(&helper);
            command
        }
        (Backend::Bwrap, None) => return fail("the job description names no bwrap"),
    };
    command.arg(APPLY).arg(spec_file).env_clear();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return fail(&format!("cannot start the sandbox: {e}")),
    };
    let status = child.wait();
    procs::kill_descendants();
    match status {
        Ok(status) => {
            let code = status.code().or_else(|| status.signal().map(|s| 128 + s)).unwrap_or(1);
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Err(e) => {
            eprintln!("{SETUP_FAILED} waiting for the program failed: {e}");
            ExitCode::from(crate::SETUP_EXIT)
        }
    }
}
