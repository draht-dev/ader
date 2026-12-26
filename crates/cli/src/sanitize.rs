//! Keeps terminal control sequences that came from a model, a script or a provider away from
//! the user's terminal: an OSC 52 clipboard write or a cursor movement is not text.

/// `text` without C0 and C1 control characters (`\n` and `\t` stay) and without whole escape
/// sequences: CSI (`ESC [` or U+009B), the string sequences OSC, DCS, SOS, PM and APC up to
/// their terminator (BEL, ST or U+009C), and the short two-or-three byte `ESC` forms. DEL goes
/// too. `\r` is a C0 character like the rest: it would let a line overwrite the one before it.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => out.push(c),
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    skip_csi(&mut chars);
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    skip_string(&mut chars);
                }
                Some(_) => skip_short_escape(&mut chars),
                None => {}
            },
            '\u{9b}' => skip_csi(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            c if c.is_control() || is_invisible_format(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Format characters (not controls) that reorder or hide text: the bidi embeddings, overrides and
/// isolates, the zero-width and directional marks, the word joiner, the BOM and the Arabic
/// letter mark. An error line could otherwise read differently from what it says.
fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}' | '\u{61c}')
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Parameter and intermediate bytes, then one final byte (0x40..=0x7E). Anything else ends
/// the sequence unconsumed, so it is judged like ordinary text.
fn skip_csi(chars: &mut Chars) {
    while let Some(&c) = chars.peek() {
        match c {
            '\u{20}'..='\u{3f}' => {
                chars.next();
            }
            '\u{40}'..='\u{7e}' => {
                chars.next();
                return;
            }
            _ => return,
        }
    }
}

/// Up to and including BEL, `ESC \` or U+009C. A newline ends an unterminated one (left in
/// place), so a missing terminator cannot swallow the rest of the text.
fn skip_string(chars: &mut Chars) {
    while let Some(&c) = chars.peek() {
        match c {
            '\n' => return,
            '\u{07}' | '\u{9c}' => {
                chars.next();
                return;
            }
            '\u{1b}' => {
                chars.next();
                if chars.peek() == Some(&'\\') {
                    chars.next();
                    return;
                }
            }
            _ => {
                chars.next();
            }
        }
    }
}

/// Intermediate bytes 0x20..=0x2F, then a final byte 0x30..=0x7E (`ESC c`, `ESC ( B`, `ESC 7`).
fn skip_short_escape(chars: &mut Chars) {
    while let Some(&c) = chars.peek() {
        match c {
            '\u{20}'..='\u{2f}' => {
                chars.next();
            }
            '\u{30}'..='\u{7e}' => {
                chars.next();
                return;
            }
            _ => return,
        }
    }
}

/// [`sanitize`] for text that arrives in pieces, so that a sequence split over two of them goes
/// whole too. Every sequence ends at a newline at the latest: from the first character of a line
/// that can start one, the line is held back until it is complete.
#[derive(Default)]
pub struct Stream {
    held: String,
}

impl Stream {
    pub fn push(&mut self, text: &str) -> String {
        self.held.push_str(text);
        let line = self.held.rfind('\n').map_or(0, |at| at + 1);
        let safe = self.held[line..].find(starts_sequence).map_or(self.held.len(), |at| line + at);
        let rest = self.held.split_off(safe);
        sanitize(&std::mem::replace(&mut self.held, rest))
    }

    /// What is still held back. The text is over.
    pub fn finish(&mut self) -> String {
        sanitize(&std::mem::take(&mut self.held))
    }
}

fn starts_sequence(c: char) -> bool {
    matches!(c, '\u{1b}' | '\u{9b}' | '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}')
}

/// One line, sanitised and at most `max` characters; a cut ends in `…`.
pub fn one_line(text: &str, max: usize) -> String {
    let clean = sanitize(text).replace(['\n', '\t'], " ");
    if clean.chars().count() <= max {
        return clean;
    }
    let mut cut: String = clean.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_newlines_tabs_and_unicode_stay() {
        let text = "ok\n\tnaïve – 日本語 😀\n";
        assert_eq!(sanitize(text), text);
    }

    #[test]
    fn c0_del_and_c1_characters_go() {
        assert_eq!(sanitize("a\0b\u{7}c\u{8}d\re\u{7f}f\u{85}g\u{80}h"), "abcdefgh");
    }

    #[test]
    fn bidi_and_zero_width_format_characters_go() {
        for c in [
            '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}',
            '\u{2069}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{2060}', '\u{feff}',
            '\u{61c}',
        ] {
            assert_eq!(sanitize(&format!("a{c}b")), "ab", "U+{:04X}", c as u32);
        }
        // The characters next to the ranges are ordinary text.
        assert_eq!(sanitize("\u{2029}\u{2065}\u{2010}\u{200a}"), "\u{2029}\u{2065}\u{2010}\u{200a}");
        assert_eq!(sanitize("\u{202e}txt.exe"), "txt.exe");
    }

    #[test]
    fn one_line_drops_format_characters_too() {
        assert_eq!(one_line("ok\u{202e}\u{200b} done", 300), "ok done");
    }

    #[test]
    fn csi_sequences_go_whole() {
        assert_eq!(sanitize("a\u{1b}[2K\u{1b}[1A\u{1b}[31;1mred\u{1b}[0m b"), "ared b");
        assert_eq!(sanitize("a\u{9b}2Kb"), "ab");
        // A byte that cannot belong to the sequence ends it and is judged on its own.
        assert_eq!(sanitize("a\u{1b}[12\nb"), "a\nb");
    }

    #[test]
    fn osc_52_clipboard_write_goes_whole_with_either_terminator() {
        assert_eq!(sanitize("x\u{1b}]52;c;aGVsbG8=\u{7}y"), "xy");
        assert_eq!(sanitize("x\u{1b}]52;c;aGVsbG8=\u{1b}\\y"), "xy");
        assert_eq!(sanitize("x\u{9d}52;c;aGVsbG8=\u{9c}y"), "xy");
        assert_eq!(sanitize("x\u{1b}Pq#0;2\u{1b}\\y\u{1b}_app\u{7}z"), "xyz");
    }

    #[test]
    fn an_unterminated_string_sequence_ends_at_the_line() {
        assert_eq!(sanitize("x\u{1b}]52;c;AAAA\nnext line"), "x\nnext line");
    }

    #[test]
    fn short_escapes_and_a_dangling_escape_go() {
        assert_eq!(sanitize("a\u{1b}cb\u{1b}(Bc\u{1b}7d\u{1b}"), "abcd");
    }

    #[test]
    fn a_stream_cut_anywhere_gives_the_text_the_whole_filter_gives() {
        let text = "a\u{1b}[31mred\u{1b}[0m\nx\u{1b}]52;c;aGVsbG8=\u{7}y\u{9d}0;t\u{9c}z\n\u{1b}]8;;open\nnext\u{1b}";
        let chars: Vec<char> = text.chars().collect();
        for size in 1..chars.len() {
            let mut stream = Stream::default();
            let mut out = String::new();
            for piece in chars.chunks(size) {
                out.push_str(&stream.push(&piece.iter().collect::<String>()));
            }
            out.push_str(&stream.finish());
            assert_eq!(out, sanitize(text), "pieces of {size}");
        }
    }

    #[test]
    fn a_stream_passes_plain_text_on_at_once() {
        let mut stream = Stream::default();
        assert_eq!((stream.push("no newline"), stream.push(" yet")), ("no newline".into(), " yet".into()));
    }

    #[test]
    fn one_line_is_capped_and_sanitised() {
        assert_eq!(one_line("a\u{1b}[2Kb\nc\td", 300), "ab c d");
        let long = "x".repeat(1000);
        let cut = one_line(&long, 300);
        assert_eq!(cut.chars().count(), 300);
        assert!(cut.ends_with('…'));
        assert_eq!(one_line(&"y".repeat(300), 300).chars().count(), 300);
    }
}
