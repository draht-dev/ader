//! Output collection: the model sees a bounded prefix, a file in the spill directory keeps everything.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{openat, unlinkat, AtFlags, Mode, OFlags};

use crate::{SpillMask, SpillMaskFactory};

/// Upper bound for the spill file of one run, output and error text together, so a printing
/// loop cannot fill the disk. Output past it fails the script; error text past it is cut.
const MAX_FULL_OUTPUT: u64 = 64 * 1024 * 1024;
/// Random characters in a spill file name, so the path cannot be guessed.
const NAME_RANDOM_BYTES: usize = 24;

pub(crate) struct Sink {
    cap: usize,
    spill_dir: PathBuf,
    mask: Option<SpillMaskFactory>,
    spill_dir_fd: Option<Arc<OwnedFd>>,
    /// Most the spill file may hold: the per-file limit or what the caller allows, whichever is less.
    file_limit: u64,
    kept: String,
    spill: Spill,
    total: u64,
    entries: u64,
    /// Bytes cut from error text, which is shown next to the output rather than inside it.
    extra_omitted: u64,
}

enum Spill {
    /// The output still fits `cap`.
    Idle,
    /// The output outgrew `cap`; `kept` is final from then on.
    Writing(SpillFile),
    /// The full output could not be written; the cut text is all that remains.
    Lost,
}

/// The open spill file. Once `limit` is reached it stays as it is and takes no more.
struct SpillFile {
    writer: BufWriter<File>,
    path: PathBuf,
    limit: u64,
    written: u64,
    complete: bool,
    mask: Option<Box<dyn SpillMask>>,
}

impl SpillFile {
    /// Masks `text` and writes as much of it as fits, up to a character boundary.
    fn write(&mut self, text: &str) -> std::io::Result<()> {
        match &mut self.mask {
            Some(mask) => {
                let masked = mask.push(text);
                self.write_masked(&masked)
            }
            None => self.write_masked(text),
        }
    }

    /// Writes what the mask still holds back; the output is over.
    fn close(&mut self) -> std::io::Result<()> {
        let tail = self.mask.as_mut().map(|m| m.finish()).unwrap_or_default();
        self.write_masked(&tail)
    }

    fn write_masked(&mut self, text: &str) -> std::io::Result<()> {
        if !self.complete || text.is_empty() {
            return Ok(());
        }
        let room = self.limit - self.written;
        let mut fit = usize::try_from(room).map_or(text.len(), |room| room.min(text.len()));
        if fit < text.len() {
            self.complete = false;
            while !text.is_char_boundary(fit) {
                fit -= 1;
            }
        }
        self.writer.write_all(&text.as_bytes()[..fit])?;
        self.written += fit as u64;
        Ok(())
    }
}

pub(crate) struct Collected {
    pub text: String,
    pub omitted_bytes: u64,
    /// `None` when nothing was cut, or when the full output could not be kept.
    pub full_output: Option<PathBuf>,
    /// Bytes written to `full_output`, counted here so it holds whatever happens to the file later.
    pub written_bytes: u64,
    /// `full_output` holds everything that was cut.
    pub complete: bool,
}

/// Check all three levels of `.ader/tmp/<task>` before opening a spill file.
/// A link swapped in between the check and the open still wins; closing that needs `openat`.
fn create_spill_file(dir: &Path, held: Option<&OwnedFd>) -> std::io::Result<(File, PathBuf)> {
    if let Some(held) = held {
        // Relative to the descriptor the caller made the directory with: no name is resolved.
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        loop {
            let name: String =
                std::iter::repeat_with(fastrand::alphanumeric).take(NAME_RANDOM_BYTES).collect();
            let name = format!("ader-output-{name}.txt");
            match openat(held, &name, flags, Mode::from_raw_mode(0o600)) {
                Ok(fd) => return Ok((File::from(fd), dir.join(name))),
                Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    let refuse = || std::io::Error::new(ErrorKind::PermissionDenied, "spill directory is behind a symlink");
    let is_link = |path: &Path| match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_symlink()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    for part in dir.ancestors().take(3) {
        if is_link(part)? {
            return Err(refuse());
        }
    }
    // Only the last component: the caller creates the parent.
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(refuse());
    }
    loop {
        let name: String = std::iter::repeat_with(fastrand::alphanumeric).take(NAME_RANDOM_BYTES).collect();
        let path = dir.join(format!("ader-output-{name}.txt"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

impl Sink {
    pub fn new(
        cap: usize,
        spill_dir: PathBuf,
        spill_dir_fd: Option<Arc<OwnedFd>>,
        spill_bytes: u64,
        mask: Option<SpillMaskFactory>,
    ) -> Self {
        Self {
            cap,
            spill_dir,
            spill_dir_fd,
            mask,
            file_limit: spill_bytes.min(MAX_FULL_OUTPUT),
            kept: String::new(),
            spill: Spill::Idle,
            total: 0,
            entries: 0,
            extra_omitted: 0,
        }
    }

    fn start_spill(&self) -> Spill {
        if self.file_limit == 0 {
            return Spill::Lost;
        }
        let Ok((file, path)) = create_spill_file(&self.spill_dir, self.spill_dir_fd.as_deref()) else {
            return Spill::Lost;
        };
        let mut spill = SpillFile {
            writer: BufWriter::new(file),
            path,
            limit: self.file_limit,
            written: 0,
            complete: true,
            mask: self.mask.as_ref().map(SpillMaskFactory::make),
        };
        match spill.write(&self.kept) {
            Ok(()) => Spill::Writing(spill),
            Err(_) => {
                let SpillFile { writer, path, .. } = spill;
                drop(writer);
                self.discard(&path);
                Spill::Lost
            }
        }
    }

    /// Deletes a spill file this sink made, by the same route it made it.
    fn discard(&self, path: &Path) {
        match (&self.spill_dir_fd, path.file_name()) {
            (Some(held), Some(name)) => {
                let _ = unlinkat(&**held, name, AtFlags::empty());
            }
            _ => {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// Writes to the spill file; a failure deletes it and leaves only the cut text.
    fn write_spill(&mut self, pieces: &[&str]) {
        let Spill::Writing(file) = &mut self.spill else { return };
        if pieces.iter().try_for_each(|piece| file.write(piece)).is_err() {
            if let Spill::Writing(SpillFile { writer, path, .. }) =
                std::mem::replace(&mut self.spill, Spill::Lost)
            {
                drop(writer);
                self.discard(&path);
            }
        }
    }

    /// Bytes of output kept for the model so far.
    pub fn kept_len(&self) -> usize {
        self.kept.len()
    }

    /// Records the complete text of an error that was cut for the model: it goes to the spill
    /// file after the output, and `omitted` counts the bytes the model does not see.
    pub fn keep_error(&mut self, full: &str, omitted: u64) {
        self.extra_omitted += omitted;
        if matches!(self.spill, Spill::Idle) {
            self.spill = self.start_spill();
        }
        let separator = if self.total == 0 { "" } else { "\n" };
        self.write_spill(&[separator, full]);
    }

    /// Appends `text` on its own line.
    pub fn push(&mut self, text: &str) -> Result<(), String> {
        let separator = if self.entries == 0 { "" } else { "\n" };
        self.entries += 1;
        for piece in [separator, text] {
            self.push_piece(piece)?;
        }
        Ok(())
    }

    fn push_piece(&mut self, piece: &str) -> Result<(), String> {
        if self.total + piece.len() as u64 > MAX_FULL_OUTPUT {
            return Err(format!("output exceeds {} MiB", MAX_FULL_OUTPUT >> 20));
        }
        if matches!(self.spill, Spill::Idle) {
            if self.kept.len() + piece.len() <= self.cap {
                self.kept.push_str(piece);
                self.total += piece.len() as u64;
                return Ok(());
            }
            self.spill = self.start_spill();
            let mut fit = self.cap - self.kept.len();
            while !piece.is_char_boundary(fit) {
                fit -= 1;
            }
            self.kept.push_str(&piece[..fit]);
        }
        self.write_spill(&[piece]);
        self.total += piece.len() as u64;
        Ok(())
    }

    /// Never fails: a spill file that cannot be completed is deleted and the cut is reported
    /// without a path.
    pub fn finish(&mut self) -> Collected {
        let text = std::mem::take(&mut self.kept);
        let omitted_bytes = self.total - text.len() as u64 + self.extra_omitted;
        let (full_output, written_bytes, complete) = match std::mem::replace(&mut self.spill, Spill::Lost) {
            Spill::Writing(mut file) => match file.close().and_then(|()| file.writer.flush()) {
                Ok(()) => (Some(file.path), file.written, file.complete),
                Err(_) => {
                    drop(file.writer);
                    self.discard(&file.path);
                    (None, 0, false)
                }
            },
            Spill::Idle | Spill::Lost => (None, 0, false),
        };
        Collected { text, omitted_bytes, full_output, written_bytes, complete }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_everything_below_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let mut sink = Sink::new(100, dir.path().to_path_buf(), None, u64::MAX, None);
        sink.push("a").unwrap();
        sink.push("b").unwrap();
        let out = sink.finish();
        assert_eq!((out.text.as_str(), out.omitted_bytes, out.full_output), ("a\nb", 0, None));
    }

    #[test]
    fn cuts_at_a_char_boundary_and_keeps_the_full_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut sink = Sink::new(5, dir.path().to_path_buf(), None, u64::MAX, None);
        sink.push("aaé").unwrap(); // 4 bytes
        sink.push("éé").unwrap(); // separator + 4 bytes
        sink.push("tail").unwrap();
        let out = sink.finish();
        assert_eq!(out.text, "aaé\n");
        let path = out.full_output.unwrap();
        let full = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(full, "aaé\néé\ntail");
        assert_eq!(out.omitted_bytes, full.len() as u64 - out.text.len() as u64);
    }
}
