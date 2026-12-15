//! Finding and ending the processes below this one.

use std::collections::HashMap;
use std::fs;
use std::time::{Duration, Instant};

use rustix::process::{kill_process, wait, Pid, Signal, WaitOptions};

/// How long cleanup keeps trying: a loaded host can take a while to tear down a killed tree.
/// The caller that waits for the supervisor allows more than this.
pub const PATIENCE: Duration = Duration::from_secs(8);

/// pid -> parent pid for every live process whose `/proc/<pid>/stat` can be read. A process that
/// ends while we look is skipped; a `/proc` that cannot be listed is an error, because then
/// nothing can be found and "no descendants" would be a guess.
fn parents() -> Result<HashMap<u32, u32>, String> {
    let entries = fs::read_dir("/proc").map_err(|e| format!("cannot list /proc: {e}"))?;
    let mut map = HashMap::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        // "pid (comm) S ppid ...": comm may hold spaces and parentheses, so cut at the last ')'.
        // A zombie is dead already; it only waits for its parent to reap it.
        let ppid = stat.rsplit_once(')').and_then(|(_, rest)| {
            let mut fields = rest.split_whitespace();
            let state = fields.next()?;
            if state == "Z" {
                return None;
            }
            fields.next()?.parse::<u32>().ok()
        });
        if let Some(ppid) = ppid {
            map.insert(pid, ppid);
        }
    }
    if map.is_empty() {
        return Err("no process is listed in /proc".into());
    }
    Ok(map)
}

/// All processes below `root`, children and their children, found through parent links.
fn descendants(root: u32) -> Result<Vec<u32>, String> {
    let parents = parents()?;
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, _) in parents.iter().filter(|(_, p)| **p == parent) {
            found.push(*pid);
            frontier.push(*pid);
        }
    }
    Ok(found)
}

/// What is known about a process that would not die, for the error message.
fn describe(pid: u32) -> String {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let fields: Vec<&str> =
        stat.rsplit_once(')').map(|(_, rest)| rest.split_whitespace().collect()).unwrap_or_default();
    // After the command name: state, ppid, ..., starttime is field 22 overall (index 19 here).
    let get = |i: usize| fields.get(i).copied().unwrap_or("?");
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    format!("pid {pid} `{}` state {} ppid {} started at tick {}", comm.trim(), get(0), get(1), get(19))
}

/// Kills everything below this process and reaps what it can. This process is a child
/// subreaper, so a descendant whose parent died (a daemon, a `setsid` child, a double fork) is
/// one of its own children, not init's, and is found here. An error means that something may
/// still be running: the caller must report it. It names each survivor with its state, parent
/// and start time, and every signal that could not be sent.
pub fn kill_descendants() -> Result<(), String> {
    let until = Instant::now() + PATIENCE;
    let mut signal_errors: Vec<String> = Vec::new();
    loop {
        let found = descendants(std::process::id())?;
        if found.is_empty() {
            return Ok(());
        }
        if Instant::now() >= until {
            // A task with SIGKILL pending never returns to user mode: whatever keeps it in the
            // kernel (a mount or namespace teardown on a loaded host, or waiting for such a
            // task in its own PID namespace) is not a running program any more.
            let alive: Vec<u32> = found.iter().copied().filter(|p| !dying(*p)).collect();
            if alive.is_empty() && signal_errors.is_empty() {
                return Ok(());
            }
            let left: Vec<String> = found.iter().map(|p| describe(*p)).collect();
            let mut message = format!(
                "{} descendant process(es) survived SIGKILL for {:?}: {}",
                left.len(),
                PATIENCE,
                left.join("; ")
            );
            if !signal_errors.is_empty() {
                message.push_str(&format!("; signal errors: {}", signal_errors.join(", ")));
            }
            return Err(message);
        }
        for pid in found {
            match i32::try_from(pid).ok().and_then(Pid::from_raw) {
                Some(raw) => {
                    if let Err(e) = kill_process(raw, Signal::KILL) {
                        // A process that ended on its own is not an error.
                        if e != rustix::io::Errno::SRCH && signal_errors.len() < 8 {
                            signal_errors.push(format!("kill {pid}: {e}"));
                        }
                    }
                }
                None => signal_errors.push(format!("invalid pid {pid}")),
            }
        }
        while matches!(wait(WaitOptions::NOHANG), Ok(Some(_))) {}
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether `status` (the text of `/proc/<pid>/status`) shows SIGKILL as pending, for the task
/// or for its process.
fn sigkill_pending(status: &str) -> bool {
    const SIGKILL_BIT: u64 = 1 << 8;
    status
        .lines()
        .filter_map(|l| l.strip_prefix("SigPnd:").or_else(|| l.strip_prefix("ShdPnd:")))
        .filter_map(|v| u64::from_str_radix(v.trim(), 16).ok())
        .any(|mask| mask & SIGKILL_BIT != 0)
}

/// Whether the kernel is already ending the task: the `PF_EXITING` flag (field 9 of `stat`).
fn exiting(stat: &str) -> bool {
    const PF_EXITING: u64 = 0x4;
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(6)?.parse::<u64>().ok())
        .is_some_and(|flags| flags & PF_EXITING != 0)
}

/// Whether the task can no longer run user code: it is exiting, or SIGKILL is pending for it.
fn dying(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| exiting(&s))
        || fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|s| sigkill_pending(&s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_sigkill_is_read_from_either_mask() {
        assert!(sigkill_pending("Name:\tx\nSigPnd:\t0000000000000000\nShdPnd:\t0000000000000100\n"));
        assert!(sigkill_pending("SigPnd:\t0000000000000100\nShdPnd:\t0000000000000000\n"));
        assert!(!sigkill_pending("SigPnd:\t0000000000004000\nShdPnd:\t0000000000000000\n"));
        assert!(!sigkill_pending("Name:\tx\n"));
    }

    #[test]
    fn a_normal_process_is_not_dying() {
        assert!(!dying(std::process::id()));
    }

    #[test]
    fn the_exiting_flag_is_read_from_stat() {
        assert!(exiting("12 (a b) D 1 12 12 0 -1 4194308 1 0"));
        assert!(!exiting("12 (a b) S 1 12 12 0 -1 4194304 1 0"));
    }
}
