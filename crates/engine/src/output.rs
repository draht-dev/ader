//! Output collection: the model sees a bounded prefix, a file in the spill directory keeps everything.

use std::fs::{self, DirBuilder, File};
use std::io::{BufWriter, Write};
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

fn create_spill_file(dir: &Path) -> std::io::Result<(File, PathBuf)> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    // `tempfile` creates the file exclusively with mode 0600.
    tempfile::Builder::new()
        .prefix("ader-output-")
        .suffix(".txt")
        .rand_bytes(NAME_RANDOM_BYTES)
        .tempfile_in(dir)?
        .keep()
        .map_err(|e| e.error)
}

impl Sink {
    pub fn new(cap: usize, spill_dir: PathBuf) -> Self {
        Self { cap, spill_dir, kept: String::new(), spill: Spill::Idle, total: 0, entries: 0 }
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
            self.spill = match create_spill_file(&self.spill_dir) {
                Ok((file, path)) => {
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
                Err(_) => Spill::Lost,
            };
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
        let omitted_bytes = self.total - text.len() as u64;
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
