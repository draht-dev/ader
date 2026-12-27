//! OS sandbox for the programs `exec` starts (draht-dev/ader#13). See `docs/sandbox.md`.
//!
//! No `unsafe` and no `pre_exec`: the confinement is applied by a helper, which is the ader
//! binary started again with a hidden first argument (see [`dispatch`]). The chain for one call:
//!
//! ```text
//! ader -> helper "supervise" -> [bwrap ->] helper "apply" -> program
//! ```
//!
//! * `supervise` leaves the session of the user's terminal, is a child subreaper and kills every
//!   descendant when the program ends.
//! * `apply` restricts itself (Landlock, seccomp, `no_new_privs`) and replaces itself with the
//!   program, with the environment and working directory of the job description.
//!
//! Only Linux has backends. On other systems every `detect_*` function returns an error, so
//! callers refuse to run programs unless the user turned the sandbox off. Then [`own_session`] still
//! keeps them from the terminal, on every system.

#[cfg(target_os = "linux")]
mod bwrap;
#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
mod detect;
mod inherited;
#[cfg(target_os = "linux")]
mod native;
#[cfg(target_os = "linux")]
mod net;
#[cfg(target_os = "linux")]
mod procs;
#[cfg(target_os = "linux")]
mod seccomp;
mod session;
mod spec;
#[cfg(target_os = "linux")]
mod supervisor;

#[cfg(target_os = "linux")]
pub use detect::{detect_bwrap, detect_landlock, find_bwrap, validate_bwrap};
pub use inherited::{close_inherited, close_inherited_fd};
#[cfg(target_os = "linux")]
pub use net::Handoff;
pub use session::own_session;
pub use spec::{Backend, Net, Os, Overlay, Spec, View};

#[cfg(not(target_os = "linux"))]
mod unsupported;
#[cfg(not(target_os = "linux"))]
pub use unsupported::{detect_bwrap, detect_landlock, find_bwrap, validate_bwrap, Handoff};

use std::process::ExitCode;

/// First argument of the helper roles.
pub const SUPERVISE: &str = "__sandbox-run";
#[cfg(target_os = "linux")]
const APPLY: &str = "__sandbox-apply";
#[cfg(target_os = "linux")]
const PROBE: &str = "__sandbox-probe";
#[cfg(target_os = "linux")]
/// What a probe prints when it worked. An executable that is not a helper (a test binary that
/// ignores its arguments) exits 0 without it, and must not count as a working sandbox.
const PROBE_OK: &str = "ader-sandbox-probe: ok";

/// Prefix of the helper's own error messages on stderr. `exec` turns a program that exits with
/// [`SETUP_EXIT`] and starts its stderr like this into an error, not a program result.
pub const SETUP_FAILED: &str = "ader-sandbox:";
pub const SETUP_EXIT: u8 = 125;
/// Where a program with [`Net::Proxy`] finds ader's proxy. The port can be fixed: the program's network
/// namespace is its own.
pub const PROXY_ADDR: &str = "127.0.0.1:3128";
/// File next to the job description in which the supervisor records why a call failed, apart
/// from the program's own stderr: after the program wrote to stderr, a marker there proves nothing.
pub const STATUS_FILE: &str = "status";

/// Directories every program needs to run, mounted or granted read-only (and executable) when
/// they exist. `/etc` is a list of files, not the directory: it holds secrets on many systems.
pub const SYSTEM_READ: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/nix/store",
    "/run/current-system/sw",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/passwd",
    "/etc/group",
    // The address of `localhost`.
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/localtime",
    "/etc/os-release",
    "/etc/alternatives",
    "/etc/static",
    "/etc/ssl",
    "/etc/pki",
    "/etc/ca-certificates",
    "/etc/terminfo",
    "/etc/gitconfig",
    "/sys/devices/system/cpu",
];

#[cfg(target_os = "linux")]
/// Harmless `/proc` files, for Landlock, which has no per-process view of `/proc`: the rest of
/// `/proc` (other processes' `environ` and `mem`) stays closed. bubblewrap mounts its own `/proc`.
pub const PROC_FILES: &[&str] = &[
    "/proc/cpuinfo",
    "/proc/meminfo",
    "/proc/stat",
    "/proc/version",
    "/proc/loadavg",
    "/proc/uptime",
    "/proc/filesystems",
];

#[cfg(target_os = "linux")]
/// Device files programs commonly open, read and written.
pub const DEVICE_FILES: &[&str] =
    &["/dev/null", "/dev/zero", "/dev/full", "/dev/random", "/dev/urandom", "/dev/tty"];

#[cfg(target_os = "linux")]
fn fail(message: &str) -> ExitCode {
    eprintln!("{SETUP_FAILED} {message}");
    supervisor::report(message);
    ExitCode::from(SETUP_EXIT)
}

/// Runs a helper role if the first argument after the program name asks for one. Call it first
/// in `main`, before anything that reads the environment or arguments.
#[cfg(target_os = "linux")]
pub fn dispatch<I>(args: I) -> Option<ExitCode>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let mut args = args.into_iter().skip(1);
    let role = args.next()?;
    let rest: Vec<std::ffi::OsString> = args.collect();
    let role = role.to_str()?;
    let spec_file = || rest.first().map(std::path::PathBuf::from);
    Some(match role {
        session::START => session::start(rest.into_iter()),
        SUPERVISE => match spec_file() {
            Some(file) => supervisor::run(&file),
            None => fail("missing job description"),
        },
        APPLY => {
            let Some(file) = spec_file() else { return Some(fail("missing job description")) };
            let spec = match supervisor::read_spec(&file) {
                Ok(spec) => spec,
                Err(e) => return Some(fail(&e)),
            };
            if let Net::Proxy { .. } = spec.net {
                if let Err(e) = net::hand_over() {
                    return Some(fail(&e));
                }
            }
            if let Err(e) = detect::confine(&spec) {
                return Some(fail(&e));
            }
            let program = spec.program.to_path();
            let error = Command::new(&program)
                .arg0(&spec.argv0)
                .args(&spec.args)
                .env_clear()
                .envs(spec.env.iter().map(|(k, v)| (k.to_os_string(), v.to_os_string())))
                .current_dir(spec.cwd.to_path())
                .exec();
            fail(&format!("cannot start {}: {error}", program.display()))
        }
        PROBE => match rest.first().and_then(|a| a.to_str()) {
            Some(kind) => match detect::probe(kind) {
                Ok(()) => {
                    println!("{PROBE_OK}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e),
            },
            None => fail("missing probe kind"),
        },
        _ => return None,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn dispatch<I>(args: I) -> Option<ExitCode>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let mut args = args.into_iter().skip(1);
    (args.next()? == session::START).then(|| session::start(args))
}
