//! Output collection: the model sees a bounded prefix, a file in the spill directory keeps everything.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Upper bound for the complete output kept on disk, so a printing loop cannot fill the disk.
const MAX_FULL_OUTPUT: u64 = 64 * 1024 * 1024;
/// Random characters in a spill file name, so the path cannot be guessed.
const NAME_RANDOM_BYTES: usize = 24;

pub(crate) struct Sink {
    cap: usize,
    spill_dir: PathBuf,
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
    Writing(BufWriter<File>, PathBuf),
    /// The full output could not be written; the cut text is all that remains.
    Lost,
}

pub(crate) struct Collected {
    pub text: String,
    pub omitted_bytes: u64,
    /// `None` when nothing was cut, or when the full output could not be kept.
    pub full_output: Option<PathBuf>,
}

/// Creates the spill file without following a symlink at `dir`, its parent or the file itself.
/// A link swapped in between the check and the open still wins; closing that needs `openat`.
fn create_spill_file(dir: &Path) -> std::io::Result<(File, PathBuf)> {
    let refuse = || std::io::Error::new(ErrorKind::PermissionDenied, "spill directory is behind a symlink");
    let is_link = |path: &Path| match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_symlink()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        if is_link(parent)? {
            return Err(refuse());
        }
    }
    if is_link(dir)? {
        return Err(refuse());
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
    pub fn new(cap: usize, spill_dir: PathBuf) -> Self {
        Self {
            cap,
            spill_dir,
            kept: String::new(),
            spill: Spill::Idle,
            total: 0,
            entries: 0,
            extra_omitted: 0,
        }
    }

    fn start_spill(&self) -> Spill {
        let Ok((file, path)) = create_spill_file(&self.spill_dir) else { return Spill::Lost };
        let mut writer = BufWriter::new(file);
        match writer.write_all(self.kept.as_bytes()) {
            Ok(()) => Spill::Writing(writer, path),
            Err(_) => {
                drop(writer);
                let _ = fs::remove_file(&path);
                Spill::Lost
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
        if let Spill::Writing(writer, path) = &mut self.spill {
            let separator = if self.total == 0 { "" } else { "\n" };
            if writer
                .write_all(separator.as_bytes())
                .and_then(|()| writer.write_all(full.as_bytes()))
                .is_err()
            {
                let path = path.clone();
                self.spill = Spill::Lost;
                let _ = fs::remove_file(path);
            }
        }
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
        if let Spill::Writing(writer, path) = &mut self.spill {
            if writer.write_all(piece.as_bytes()).is_err() {
                let path = path.clone();
                self.spill = Spill::Lost;
                let _ = fs::remove_file(path);
            }
        }
        self.total += piece.len() as u64;
        Ok(())
    }

    /// Never fails: a spill file that cannot be completed is deleted and the cut is reported
    /// without a path.
    pub fn finish(&mut self) -> Collected {
        let text = std::mem::take(&mut self.kept);
        let omitted_bytes = self.total - text.len() as u64 + self.extra_omitted;
        let full_output = match std::mem::replace(&mut self.spill, Spill::Lost) {
            Spill::Writing(mut writer, path) => match writer.flush() {
                Ok(()) => Some(path),
                Err(_) => {
                    drop(writer);
                    let _ = fs::remove_file(&path);
                    None
                }
            },
            Spill::Idle | Spill::Lost => None,
        };
        Collected { text, omitted_bytes, full_output }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_everything_below_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let mut sink = Sink::new(100, dir.path().to_path_buf());
        sink.push("a").unwrap();
        sink.push("b").unwrap();
        let out = sink.finish();
        assert_eq!((out.text.as_str(), out.omitted_bytes, out.full_output), ("a\nb", 0, None));
    }

    #[test]
    fn cuts_at_a_char_boundary_and_keeps_the_full_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut sink = Sink::new(5, dir.path().to_path_buf());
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
