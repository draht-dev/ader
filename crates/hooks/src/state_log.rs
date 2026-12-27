//! A log of ader's own in `<project>/.ader/` for writers outside this crate, opened like the audit log.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{openat, statat, AtFlags, FileType, Mode, OFlags, CWD};

use crate::state::ensure_state_dir_in;
use crate::teardown::{place_and_regular, place_of, Place};

/// Appends lines to `.ader/<name>`. The project root is opened once, so lines go to the project the task began in
/// whatever takes its place. Every line opens the log again, through descriptors: `.ader` or the log being a link, no
/// regular file or on another file system is an error, never a write somewhere else.
#[derive(Debug)]
pub struct StateLog {
    root: OwnedFd,
    home: Place,
    name: &'static str,
}

impl StateLog {
    pub fn new(project_root: &Path, name: &'static str) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let root = openat(CWD, project_root, flags, Mode::empty())?;
        let home = place_of(&root).ok_or_else(|| io::Error::other("cannot look at the project root"))?;
        Ok(Self { root, home, name })
    }

    /// Appends `line`, which ends in a line feed, making `.ader` and the file (mode 0600) if need be.
    pub fn append(&self, line: &[u8]) -> io::Result<()> {
        let ader = ensure_state_dir_in(&self.root, self.home)?;
        let not_regular = || {
            io::Error::new(io::ErrorKind::InvalidInput, format!(".ader/{} is not a regular file", self.name))
        };
        let flags = OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC;
        let fd = openat(&ader, self.name, flags, Mode::from_raw_mode(0o600)).map_err(|e| {
            // A link, a FIFO nobody reads or a directory fails the open with an error that does not say so.
            let taken = statat(&ader, self.name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile);
            if taken {
                not_regular()
            } else {
                e.into()
            }
        })?;
        match place_and_regular(&fd) {
            Some((place, true)) if place == self.home => File::from(fd).write_all(line),
            Some((place, false)) if place == self.home => Err(not_regular()),
            _ => Err(io::Error::other(format!(
                ".ader/{} is on another file system or a mount point",
                self.name
            ))),
        }
    }
}
