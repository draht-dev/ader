//! Output collection: the model sees a bounded prefix, a temp file keeps everything.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

/// Upper bound for the complete output kept on disk, so a printing loop cannot fill the disk.
const MAX_FULL_OUTPUT: u64 = 64 * 1024 * 1024;

pub(crate) struct Sink {
    cap: usize,
    kept: String,
    /// Set once the output outgrew `cap`; `kept` is final from then on.
    spill: Option<(BufWriter<File>, PathBuf)>,
    total: u64,
    entries: u64,
}

pub(crate) struct Collected {
    pub text: String,
    pub omitted_bytes: u64,
    pub full_output: Option<PathBuf>,
}

impl Sink {
    pub fn new(cap: usize) -> Self {
        Self { cap, kept: String::new(), spill: None, total: 0, entries: 0 }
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
        if self.spill.is_none() {
            if self.kept.len() + piece.len() <= self.cap {
                self.kept.push_str(piece);
                self.total += piece.len() as u64;
                return Ok(());
            }
            let (file, path) = tempfile::Builder::new()
                .prefix("ader-output-")
                .suffix(".txt")
                .tempfile()
                .and_then(|f| f.keep().map_err(|e| e.error))
                .map_err(|e| format!("cannot create the full output file: {e}"))?;
            let mut writer = BufWriter::new(file);
            writer
                .write_all(self.kept.as_bytes())
                .map_err(|e| format!("cannot write the full output file: {e}"))?;
            let mut fit = self.cap - self.kept.len();
            while !piece.is_char_boundary(fit) {
                fit -= 1;
            }
            self.kept.push_str(&piece[..fit]);
            self.spill = Some((writer, path));
        }
        if let Some((writer, _)) = &mut self.spill {
            writer
                .write_all(piece.as_bytes())
                .map_err(|e| format!("cannot write the full output file: {e}"))?;
        }
        self.total += piece.len() as u64;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<Collected, String> {
        let text = std::mem::take(&mut self.kept);
        let omitted_bytes = self.total - text.len() as u64;
        let full_output = match self.spill.take() {
            Some((mut writer, path)) => {
                writer.flush().map_err(|e| format!("cannot write the full output file: {e}"))?;
                Some(path)
            }
            None => None,
        };
        Ok(Collected { text, omitted_bytes, full_output })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_everything_below_the_cap() {
        let mut sink = Sink::new(100);
        sink.push("a").unwrap();
        sink.push("b").unwrap();
        let out = sink.finish().unwrap();
        assert_eq!((out.text.as_str(), out.omitted_bytes, out.full_output), ("a\nb", 0, None));
    }

    #[test]
    fn cuts_at_a_char_boundary_and_keeps_the_full_text() {
        let mut sink = Sink::new(5);
        sink.push("aaé").unwrap(); // 4 bytes
        sink.push("éé").unwrap(); // separator + 4 bytes
        sink.push("tail").unwrap();
        let out = sink.finish().unwrap();
        assert_eq!(out.text, "aaé\n");
        let path = out.full_output.unwrap();
        let full = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(full, "aaé\néé\ntail");
        assert_eq!(out.omitted_bytes, full.len() as u64 - out.text.len() as u64);
    }
}
