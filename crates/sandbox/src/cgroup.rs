//! A delegated cgroup v2 for one call, where the user owns one. `cgroup.kill` ends every
//! process in it at once, however it got there: the exact version of what the subreaper walk
//! in [`crate::procs`] does by inspection. Not available without delegation (a systemd user
//! session has it, a plain service does not); then the walk is used.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub struct Cgroup {
    child: PathBuf,
    parent: PathBuf,
}

impl Cgroup {
    /// Creates a cgroup below the one this process is in and moves this process into it, so
    /// that everything it starts is a member. `None` when the kernel or the permissions do not
    /// allow it; nothing is left behind then.
    pub fn enter() -> Option<Self> {
        let own = fs::read_to_string("/proc/self/cgroup").ok()?;
        let relative = own.lines().find_map(|l| l.strip_prefix("0::"))?;
        let parent = PathBuf::from("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
        if !parent.join("cgroup.kill").exists() && !parent.join("cgroup.procs").exists() {
            return None;
        }
        let child = parent.join(format!("ader-sandbox-{}", std::process::id()));
        fs::create_dir(&child).ok()?;
        if !child.join("cgroup.kill").exists()
            || fs::write(child.join("cgroup.procs"), std::process::id().to_string()).is_err()
        {
            let _ = fs::remove_dir(&child);
            return None;
        }
        Some(Self { child, parent })
    }

    /// Moves this process back out, kills what is left in the cgroup, waits until it is empty
    /// and removes it.
    pub fn kill_and_leave(self) -> Result<(), String> {
        fs::write(self.parent.join("cgroup.procs"), std::process::id().to_string())
            .map_err(|e| format!("cannot leave the cgroup: {e}"))?;
        fs::write(self.child.join("cgroup.kill"), "1")
            .map_err(|e| format!("cannot write cgroup.kill: {e}"))?;
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let events = fs::read_to_string(self.child.join("cgroup.events")).unwrap_or_default();
            if events.lines().any(|l| l == "populated 0") {
                return fs::remove_dir(&self.child).map_err(|e| format!("cannot remove the cgroup: {e}"));
            }
            if Instant::now() >= until {
                return Err("processes are still in the cgroup after cgroup.kill".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
