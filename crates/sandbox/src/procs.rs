//! Finding and ending the processes below this one.

use std::collections::HashMap;
use std::fs;
use std::time::Duration;

use rustix::process::{kill_process, wait, Pid, Signal, WaitOptions};

/// pid -> parent pid for every process whose `/proc/<pid>/stat` can be read.
fn parents() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else { return map };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        // "pid (comm) S ppid ...": comm may hold spaces and parentheses, so cut at the last ')'.
        let ppid =
            stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<u32>().ok());
        if let Some(ppid) = ppid {
            map.insert(pid, ppid);
        }
    }
    map
}

/// All processes below `root`, children and their children, found through parent links.
fn descendants(root: u32) -> Vec<u32> {
    let parents = parents();
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, _) in parents.iter().filter(|(_, p)| **p == parent) {
            found.push(*pid);
            frontier.push(*pid);
        }
    }
    found
}

/// Kills everything below this process and reaps what it can. This process is a child
/// subreaper, so a descendant whose parent died (a daemon, a `setsid` child) is one of its own
/// children, not init's, and is found here.
pub fn kill_descendants() {
    for _ in 0..200 {
        let found = descendants(std::process::id());
        if found.is_empty() {
            return;
        }
        for pid in found {
            if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
        while matches!(wait(WaitOptions::NOHANG), Ok(Some(_))) {}
        std::thread::sleep(Duration::from_millis(1));
    }
}
