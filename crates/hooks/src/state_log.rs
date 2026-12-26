//! A log of ader's own in `<project>/.ader/` for writers outside this crate, opened like the audit log.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use rustix::fs::{fchmod, openat, statat, AtFlags, FileType, Mode, OFlags, CWD};

use crate::state::ensure_state_dir_in;
use crate::teardown::{inspect, place_of, Place};

/// Appends lines to `.ader/<name>`. The project root is opened once, so lines go to the project the task began in
/// whatever takes its place. Every line opens the log again, through descriptors: `.ader` or the log being a link, no
/// regular file or on another file system is an error, never a write somewhere else.
#[derive(Debug)]
pub struct StateLog {
    root: OwnedFd,
    home: Place,
    file: LogFile,
}

impl StateLog {
    pub fn new(project_root: &Path, name: &'static str) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let root = openat(CWD, project_root, flags, Mode::empty())?;
        let home = place_of(&root).ok_or_else(|| io::Error::other("cannot look at the project root"))?;
        Ok(Self { root, home, file: LogFile::new(name) })
    }

    /// Appends `line`, which ends in a line feed, making `.ader` and the file (mode 0600) if need be.
    pub fn append(&self, line: &[u8]) -> io::Result<()> {
        let ader = ensure_state_dir_in(&self.root, self.home)?;
        let mut file = self.file.open_in(&ader, self.home).map_err(|(e, _)| e)?;
        file.write_all(line)
    }

    /// A permission problem that did not stop logging, once per task.
    pub fn take_permissions_warning(&self) -> Option<String> {
        self.file.take_permissions_warning()
    }
}

/// The audit and cost logs share this check, including closing and cleanup lines.
#[derive(Debug)]
pub(crate) struct LogFile {
    name: &'static str,
    warning: OnceLock<String>,
    reported: AtomicBool,
}

impl LogFile {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { name, warning: OnceLock::new(), reported: AtomicBool::new(false) }
    }

    pub(crate) fn take_permissions_warning(&self) -> Option<String> {
        let warning = self.warning.get()?;
        (!self.reported.swap(true, Ordering::Relaxed)).then(|| warning.clone())
    }

    fn warn(&self, mode: Mode, why: impl std::fmt::Display) {
        self.warning.get_or_init(|| {
            format!(
                ".ader/{} has mode {:04o}. Could not set mode 0600 ({why}). Logging continues, \
                 but other users may have access.",
                self.name,
                mode.bits()
            )
        });
    }

    /// The caller has checked the directory against `home`. The error flag means the name is
    /// taken by something unsafe, so the audit log should stay off for the rest of the task.
    pub(crate) fn open_in(&self, ader: &OwnedFd, home: Place) -> Result<File, (io::Error, bool)> {
        let not_regular = || {
            let reason = format!(".ader/{} is not a regular file", self.name);
            (io::Error::new(io::ErrorKind::InvalidInput, reason), true)
        };
        let flags = OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC;
        let private = Mode::from_raw_mode(0o600);
        let fd = openat(ader, self.name, flags, private).map_err(|e| {
            // A link, a FIFO nobody reads or a directory fails the open with an error that does not say so.
            let taken = statat(ader, self.name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile);
            if taken {
                not_regular()
            } else {
                (e.into(), false)
            }
        })?;
        let checked_mode = || {
            let seen = inspect(&fd).map_err(|e| (io::Error::from(e), false))?;
            if seen.place != home {
                let reason = format!(".ader/{} is on another file system or a mount point", self.name);
                return Err((io::Error::other(reason), false));
            }
            if seen.kind != FileType::RegularFile {
                return Err(not_regular());
            }
            // Even chmod would affect the other name. Refuse before touching the file.
            if seen.linked {
                let reason = format!(".ader/{} has more than one hard link", self.name);
                return Err((io::Error::new(io::ErrorKind::InvalidInput, reason), true));
            }
            Ok(seen.mode)
        };
        let mode = checked_mode()?;
        if mode.intersects(Mode::RWXG | Mode::RWXO) {
            match fchmod(&fd, private) {
                Err(e) => self.warn(mode, e),
                Ok(()) => {
                    let after = checked_mode()?;
                    if after != private {
                        self.warn(after, "the file system did not apply the change");
                    }
                }
            }
        }
        Ok(File::from(fd))
    }
}
