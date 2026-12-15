//! Finding and ending the processes below this one.

use std::collections::HashMap;
use std::fs;
use std::time::Duration;

use rustix::process::{kill_process, wait, Pid, Signal, WaitOptions};

/// Rounds of "find, kill, reap" before giving up, 1 ms apart: a loaded host can take a while to
/// tear down a killed process tree.
const ROUNDS: usize = 3000;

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

/// Kills everything below this process and reaps what it can. This process is a child
/// subreaper, so a descendant whose parent died (a daemon, a `setsid` child, a double fork) is
/// one of its own children, not init's, and is found here. An error means that something may
/// still be running: the caller must report it.
pub fn kill_descendants() -> Result<(), String> {
    for _ in 0..ROUNDS {
        let found = descendants(std::process::id())?;
        if found.is_empty() {
            return Ok(());
        }
        for pid in found {
            if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
        while matches!(wait(WaitOptions::NOHANG), Ok(Some(_))) {}
        std::thread::sleep(Duration::from_millis(1));
    }
    let left = descendants(std::process::id())?;
    if left.is_empty() {
        return Ok(());
    }
    Err(format!("{} descendant process(es) survived SIGKILL (pids {left:?})", left.len()))
}
