//! What time the program's files get in the project. Make, Cargo and others build something again when one of
//! its sources is newer. The times from the overlay mislead them in two cases: somebody else built from the old
//! sources before the program's changes arrived, or edited a file that the program had already looked at.
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{utimensat, AtFlags, Timespec, Timestamps, CWD, UTIME_OMIT};

use super::conflict::{mtime, Check, Time};
use super::{Kind, Stop, Ticker};

const SECOND: i128 = 1_000_000_000;
/// As many directory entries as the scan before the program looks at.
const MOST: usize = if cfg!(test) { 1_000 } else { 100_000 };

fn nanos((seconds, nanos): Time) -> i128 {
    i128::from(seconds) * SECOND + i128::from(nanos)
}

pub(super) struct Times {
    started: i128,
    now: i128,
    /// When somebody else first edited a file that Git does not ignore.
    edit: Option<i128>,
    /// Whether the program changed such a file, too.
    sources: bool,
}

impl Times {
    pub fn new(check: &mut Check<'_>, ticker: &Ticker<'_>) -> Result<Self, Stop> {
        // What is edited after this is newer than everything the program wrote.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_nanos() as i128);
        let mut times = Self { started: nanos(check.before.started), now, edit: None, sources: false };
        let mut built = false;
        for change in check.changes.iter().filter(|c| !c.inside && matches!(c.kind, Kind::File | Kind::Dir)) {
            ticker.tick()?;
            *(if check.is_built(change) { &mut built } else { &mut times.sources }) = true;
        }
        if built {
            times.edit = times.first_edit(check, ticker)?;
        }
        Ok(times)
    }

    fn first_edit(&self, check: &mut Check<'_>, ticker: &Ticker<'_>) -> Result<Option<i128>, Stop> {
        // Not only the write roots: sources can lie beside them.
        let bases: BTreeSet<&Path> = check.homes.iter().map(|home| home.base.as_path()).collect();
        let mut pending: Vec<_> = bases.into_iter().map(|base| (base, base.to_owned())).collect();
        let (mut first, mut seen) = (None, 0);
        while let Some((base, dir)) = pending.pop() {
            if dir.ends_with(".git") || dir.ends_with(".ader") || check.ignored.contains(base, &dir) {
                continue;
            }
            // What cannot be read here is no source of the program either.
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                ticker.tick()?;
                seen += 1;
                if seen > MOST {
                    // It may have been anywhere, and right after the start.
                    return Ok(Some(self.started + SECOND / 1000));
                }
                let Ok(meta) = entry.metadata() else { continue };
                let (path, time) = (entry.path(), nanos(mtime(&meta)));
                if meta.is_dir() {
                    pending.push((base, path));
                } else if time > self.started
                    && time < first.unwrap_or(self.now)
                    && !check.ignored.file(base, &path)
                {
                    first = Some(time);
                }
            }
        }
        Ok(first)
    }

    /// Sets the time of the new file at `path`, which still has the one from the overlay. The order in which the
    /// program wrote its files stays.
    pub fn set(&self, path: &Path, built: bool) -> io::Result<()> {
        if self.edit.is_none() && !self.sources {
            return Ok(());
        }
        let time = nanos(mtime(&fs::symlink_metadata(path)?));
        // Not from this run: unpacked from an archive, for example.
        if time <= self.started || time > self.now {
            return Ok(());
        }
        let time = match self.edit.filter(|_| built) {
            // Older than the edit, so that it is built again.
            Some(edit) => {
                self.started + (time - self.started) * (edit - self.started) / (self.now - self.started + 1)
            }
            // As new as its arrival. The last seconds of the program become microseconds.
            None => self.now - (self.now - time) / 1_000_000,
        };
        let time = Timespec { tv_sec: (time / SECOND) as i64, tv_nsec: (time % SECOND) as i64 };
        let access = Timespec { tv_sec: 0, tv_nsec: UTIME_OMIT };
        let times = Timestamps { last_access: access, last_modification: time };
        Ok(utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?)
    }
}
