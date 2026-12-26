//! Starts a program in a session of its own, for `backend = "off"`, on every system. The helper leaves
//! the session of the user's terminal and then becomes the program. So the program is ader's direct
//! child and leads its own process group, as if ader had started it, but it has no terminal to ask on.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

use rustix::io::Errno;
use rustix::process::setsid;

use crate::{SETUP_EXIT, SETUP_FAILED};

/// First argument of the helper; the program, its `argv[0]` and its arguments follow.
pub(crate) const START: &str = "__start";

/// The command that has `helper` become `program`. What the caller adds to it (arguments, directory,
/// environment, pipes) is the program's. If the program cannot be started, the helper exits with
/// [`SETUP_EXIT`] and [`SETUP_FAILED`] and the reason on stderr.
pub fn own_session(helper: &Path, program: &Path, argv0: &str) -> Command {
    let mut command = Command::new(helper);
    command.arg(START).arg(program).arg(argv0);
    command
}

pub(crate) fn start(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let why = match (setsid(), args.next(), args.next()) {
        (Ok(_), Some(program), _) if unknown_format(&program) => {
            std::io::Error::from(Errno::NOEXEC).to_string()
        }
        (Ok(_), Some(program), Some(argv0)) => {
            Command::new(program).arg0(argv0).args(args).exec().to_string()
        }
        (Err(e), ..) => format!("cannot leave the session of the terminal: {e}"),
        _ => "missing program".to_owned(),
    };
    eprintln!("{SETUP_FAILED} {why}");
    ExitCode::from(SETUP_EXIT)
}

/// Whether Linux refuses to run the file: text without a `#!` line. The `exec` of glibc would give it
/// to `sh`, but when ader starts it directly it is an error.
fn unknown_format(program: &OsStr) -> bool {
    let mut head = Vec::new();
    let read = File::open(program).and_then(|file| file.take(256).read_to_end(&mut head));
    cfg!(target_os = "linux") && read.is_ok() && !head.starts_with(b"#!") && !head.contains(&0)
}
