//! Descriptors passed in by ader's launcher. They predate any sandbox applied to a program.

use std::fs;
use std::os::fd::RawFd;

use nix::errno::Errno;
use nix::unistd::close;

#[cfg(target_os = "linux")]
const FDS: &str = "/proc/self/fd";
#[cfg(not(target_os = "linux"))]
const FDS: &str = "/dev/fd";

/// Call only at process entry, before opening files or starting threads. Keep standard I/O
/// and, in the main process only, the launcher's credential pipe until the handover ends.
pub fn close_inherited(keep: Option<RawFd>) -> Result<(), String> {
    let listing = |e| format!("cannot list inherited descriptors in {FDS}: {e}");
    let mut inherited = Vec::new();
    for entry in fs::read_dir(FDS).map_err(listing)? {
        let name = entry.map_err(listing)?.file_name();
        let fd = name
            .to_str()
            .and_then(|s| s.parse::<RawFd>().ok())
            .ok_or_else(|| format!("invalid descriptor number in {FDS}"))?;
        inherited.push(fd);
    }
    // Even an otherwise empty process has the directory itself open while listing it.
    if inherited.is_empty() {
        return Err(format!("cannot list inherited descriptors: {FDS} is empty"));
    }
    // The iterator has dropped the directory, so its number can already be closed.
    for fd in inherited {
        if fd > 2 && Some(fd) != keep {
            close_inherited_fd(fd)?;
        }
    }
    Ok(())
}

/// Close a descriptor inherited at startup that no Rust object owns, including a refused handover.
pub fn close_inherited_fd(fd: RawFd) -> Result<(), String> {
    match close(fd) {
        Ok(()) | Err(Errno::EBADF) => Ok(()),
        Err(e) => Err(format!("cannot close inherited descriptor {fd}: {e}")),
    }
}
