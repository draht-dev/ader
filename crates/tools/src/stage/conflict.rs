//! Until the commit the overlay isolates every program write. A newer live
//! entry must therefore come from outside the call.
use std::collections::HashMap;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use ader_hooks::open_regular;
use ignore::gitignore::GitignoreBuilder;
use rustix::fs::{futimens, OFlags, Timespec, Timestamps, UTIME_NOW};

use super::{Change, Kind};

pub type Start = (i64, i64);

fn ctime(meta: &Metadata) -> Start {
    (meta.ctime(), meta.ctime_nsec())
}

/// Ask the filesystem for its time. A project without logs may have no .ader.
pub fn start(root: &Path, job: &Path) -> io::Result<Start> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(root.join(".ader"));
    let stamp = dir.and_then(|file| {
        let now = Timespec { tv_sec: 0, tv_nsec: UTIME_NOW };
        futimens(&file, &Timestamps { last_access: now, last_modification: now })?;
        file.metadata()
    });
    Ok(ctime(&stamp.or_else(|_| fs::symlink_metadata(job))?))
}

#[derive(Default)]
pub(super) struct Check {
    links: HashMap<(u64, u64), (u64, i64, i64)>,
    ignored: HashMap<PathBuf, bool>,
}

impl Check {
    /// Whether `live`, which is where `change` goes, is the work of somebody else and has to stay.
    pub fn keep(&mut self, home: &super::Home, change: &Change, live: &Metadata) -> bool {
        let newer = self.newer(live, home.started);
        if !newer && !live.is_dir() {
            return false;
        }
        // Before the look inside: an ignored directory can hold a hundred thousand files.
        let dir = if live.is_dir() { &change.path } else { change.path.parent().unwrap_or(&home.base) };
        if *self.ignored.entry(dir.to_owned()).or_insert_with(|| ignored(&home.base, dir)) {
            return false;
        }
        if !newer && !self.newer_inside(&change.path, home.started).unwrap_or(true) {
            return false;
        }
        match &change.kind {
            Kind::File if live.is_file() => !equal(change, live.len()).unwrap_or(false),
            Kind::Symlink(to) if live.is_symlink() => fs::read_link(&change.path).as_ref().ok() != Some(to),
            _ => true,
        }
    }

    // Moving one name aside changes ctime for its other hard links. Only
    // discount our own rename of an inode that predated the program.
    fn newer(&mut self, live: &Metadata, start: Start) -> bool {
        let newer = ctime(live) > start;
        if live.is_dir() || live.nlink() == 1 {
            return newer;
        }
        let id = (live.dev(), live.ino());
        let data = (live.len(), live.mtime(), live.mtime_nsec());
        if !newer {
            self.links.insert(id, data);
        }
        newer && self.links.get(&id) != Some(&data)
    }

    // Removing a directory or installing a whole tree is one journal entry.
    // Keep the original as a unit if any descendant changed. Never follow links.
    fn newer_inside(&mut self, dir: &Path, start: Start) -> io::Result<bool> {
        let mut pending = vec![dir.to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let meta = entry.metadata()?;
                if self.newer(&meta, start) {
                    return Ok(true);
                }
                if meta.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Ok(false)
    }
}

// Compare only a suspected conflict, in bounded space even for build output.
fn equal(change: &Change, len: u64) -> io::Result<bool> {
    let mut source = open_regular(OpenOptions::new().read(true), &change.upper)?;
    if source.metadata()?.len() != len {
        return Ok(false);
    }
    let mut live = open_regular(OpenOptions::new().read(true), &change.path)?;
    let (mut a, mut b) = ([0; 8192], [0; 8192]);
    loop {
        let n = source.read(&mut a)?;
        if n == 0 {
            return Ok(live.read(&mut b[..1])? == 0);
        }
        live.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

// Test directories from the root down. A pattern matching only the file
// (e.g. .env) never hands a user's edit to the program.
fn ignored(base: &Path, dir: &Path) -> bool {
    let Ok(relative) = dir.strip_prefix(base) else { return false };
    let mut here = base.to_owned();
    let mut rules = Vec::new();
    for part in relative {
        if !crate::fs::ignore_files_are_safe(&here) {
            return false;
        }
        let mut builder = GitignoreBuilder::new(&here);
        if here == base && !here.join(".git").is_symlink() && !here.join(".git/info").is_symlink() {
            builder.add(here.join(".git/info/exclude"));
        }
        builder.add(here.join(".gitignore"));
        let Ok(matcher) = builder.build() else { return false };
        rules.push(matcher);
        here.push(part);
        if rules
            .iter()
            .rev()
            .map(|m| m.matched(&here, true))
            .find(|m| !m.is_none())
            .is_some_and(|m| m.is_ignore())
        {
            return true;
        }
    }
    false
}
