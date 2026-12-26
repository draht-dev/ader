//! Incremental Server-Sent Events parser. Input arrives in arbitrary byte chunks.

/// Longest line, and longest event data, accepted.
const MAX_BUFFER: usize = 16 * 1024 * 1024;
/// What a line has besides its data.
const DATA_FIELD: &str = "data: ";

pub struct SseParser {
    buf: Vec<u8>,
    /// `buf[..scanned]` holds no line terminator, so a rescan starts here.
    scanned: usize,
    /// The previous line ended in a bare `\r` at the end of the buffer; a following `\n`
    /// belongs to that terminator.
    skip_lf: bool,
    /// The data of the event so far, its lines joined with `\n`.
    data: Option<String>,
    /// The `event:` name given since the last event was dispatched, and the one of the event dispatched last.
    name: Option<String>,
    last_name: Option<String>,
    /// Longest line, and longest data as joined.
    line_limit: usize,
    limit: usize,
    /// Whether a line was read yet: a byte order mark may only be where the stream begins, and is refused there.
    started: bool,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::with_limit(MAX_BUFFER)
    }
}

impl SseParser {
    fn with_limit(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            scanned: 0,
            skip_lf: false,
            data: None,
            name: None,
            last_name: None,
            line_limit: limit,
            limit,
            started: false,
        }
    }

    /// For events whose data is a message of at most `limit` bytes: the field name in front of it is not counted.
    pub fn with_data_limit(limit: usize) -> Self {
        Self { line_limit: limit.saturating_add(DATA_FIELD.len()), ..Self::with_limit(limit) }
    }

    /// Adds input. The size of a line is checked as the line is consumed (see [`SseParser::next_event`]), never on
    /// what a read happened to bring, so the outcome does not depend on where the reads were cut.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The `event:` name of the event [`SseParser::next_event`] returned last, if it had one.
    pub(crate) fn event_name(&self) -> Option<&str> {
        self.last_name.as_deref()
    }

    /// Bytes pushed that no line has consumed yet.
    pub(crate) fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Drops all but the first `keep` unconsumed bytes: what lies beyond is never read.
    pub(crate) fn keep_buffered(&mut self, keep: usize) {
        self.buf.truncate(keep);
    }

    /// The last line ended in a bare `\r` at the end of the input: a `\n` that comes next belongs to it.
    pub(crate) fn lf_pending(&self) -> bool {
        self.skip_lf && self.buf.is_empty()
    }

    /// The input ended inside an event or inside a line (a field name cut off, a `data` line without its terminator):
    /// what is missing may have held the usage.
    pub(crate) fn unfinished(&self) -> bool {
        self.data.is_some() || !self.buf.is_empty()
    }

    /// Next complete event's `data` payload (multi-line data joined with `\n`).
    /// The `event:` name is ignored: the API repeats it as `type` inside the JSON.
    /// Lines end in `\n`, `\r\n` or a bare `\r`, as the SSE spec says.
    pub fn next_event(&mut self) -> Result<Option<String>, String> {
        loop {
            if self.skip_lf && !self.buf.is_empty() {
                if self.buf[0] == b'\n' {
                    self.buf.drain(..1);
                }
                self.skip_lf = false;
            }
            let Some(rel) = self.buf[self.scanned..].iter().position(|&b| b == b'\n' || b == b'\r') else {
                self.scanned = self.buf.len();
                // Whatever is left is the start of one line, and it is already too long.
                if self.buf.len() > self.line_limit {
                    return Err(format!("SSE line too large (over {} bytes)", self.limit));
                }
                return Ok(None);
            };
            let end = self.scanned + rel;
            if end > self.line_limit {
                return Err(format!("SSE line too large (over {} bytes)", self.limit));
            }
            let cr = self.buf[end] == b'\r';
            let mut consumed = end + 1;
            if cr {
                match self.buf.get(consumed) {
                    Some(b'\n') => consumed += 1,
                    Some(_) => {}
                    None => self.skip_lf = true,
                }
            }
            // Only whole lines are decoded, so a multi-byte char split across reads is safe. A line that is not valid
            // UTF-8 is an error, never repaired: the replacement character would change what was sent.
            let raw = &self.buf[..end];
            if !self.started && raw.starts_with(b"\xEF\xBB\xBF") {
                return Err("the stream begins with a byte order mark".to_owned());
            }
            self.started = true;
            let Ok(line) = std::str::from_utf8(raw).map(str::to_owned) else {
                return Err("the stream holds bytes that are not valid UTF-8".to_owned());
            };
            self.buf.drain(..consumed);
            self.scanned = 0;
            if line.is_empty() {
                let name = self.name.take();
                if let Some(data) = self.data.take() {
                    self.last_name = name;
                    return Ok(Some(data));
                }
            } else if let Some(rest) = line.strip_prefix("data:").or_else(|| (line == "data").then_some("")) {
                // A line with the field name alone is a data field with an empty value (the SSE spec).
                let rest = rest.strip_prefix(' ').unwrap_or(rest);
                // The line end that joins it to the line before counts too, or empty lines would never add up.
                let joined = self.data.as_ref().map_or(0, |data| data.len() + 1) + rest.len();
                if joined > self.limit {
                    return Err(format!("SSE event too large (over {} bytes)", self.limit));
                }
                match &mut self.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(rest);
                    }
                    None => self.data = Some(rest.to_owned()),
                }
            } else if let Some(rest) = line.strip_prefix("event:") {
                self.name = Some(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
            }
            // `id:`, `retry:` and `:` comments carry nothing we use.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(p: &mut SseParser) -> Vec<String> {
        std::iter::from_fn(|| p.next_event().unwrap()).collect()
    }

    const STREAM: &str = "event: ping\ndata: {\"a\":\"é😀\"}\n\n: comment\r\nevent: x\r\ndata: one\r\ndata: two\r\n\r\ndata:nospace\n\n";
    /// The same events with bare `\r` terminators, mixed with the other two forms.
    const CR_STREAM: &str = "event: ping\rdata: {\"a\":\"é😀\"}\r\r: comment\revent: x\r\ndata: one\rdata: two\r\n\rdata:nospace\n\r";

    fn expected() -> Vec<String> {
        vec!["{\"a\":\"é😀\"}".into(), "one\ntwo".into(), "nospace".into()]
    }

    #[test]
    fn whole_input() {
        let mut p = SseParser::default();
        p.push(STREAM.as_bytes());
        assert_eq!(drain(&mut p), expected());
    }

    #[test]
    fn the_event_name_belongs_to_the_event_it_precedes() {
        let mut p = SseParser::default();
        p.push(b"event: one\ndata: a\n\ndata: b\n\nevent: lost\n\nevent: three\r\nevent: four\ndata: c\n\n");
        let mut got = Vec::new();
        while let Some(d) = p.next_event().unwrap() {
            got.push((p.event_name().map(str::to_owned), d));
        }
        let some = |n: &str, d: &str| (Some(n.to_owned()), d.to_owned());
        assert_eq!(got, [some("one", "a"), (None, "b".to_owned()), some("four", "c")]);
    }

    #[test]
    fn bare_cr_whole_input() {
        let mut p = SseParser::default();
        p.push(CR_STREAM.as_bytes());
        assert_eq!(drain(&mut p), expected());
    }

    #[test]
    fn split_at_every_byte_position() {
        for stream in [STREAM, CR_STREAM] {
            let bytes = stream.as_bytes();
            for cut in 0..=bytes.len() {
                let mut p = SseParser::default();
                let mut got = Vec::new();
                p.push(&bytes[..cut]);
                got.extend(drain(&mut p));
                p.push(&bytes[cut..]);
                got.extend(drain(&mut p));
                assert_eq!(got, expected(), "cut at {cut} in {stream:?}");
            }
        }
    }

    #[test]
    fn one_byte_at_a_time() {
        for stream in [STREAM, CR_STREAM] {
            let mut p = SseParser::default();
            let mut got = Vec::new();
            for b in stream.as_bytes() {
                p.push(&[*b]);
                got.extend(drain(&mut p));
            }
            assert_eq!(got, expected());
        }
    }

    #[test]
    fn crlf_split_after_cr_is_one_terminator() {
        // "\r" then "\n" arriving separately must not yield an extra blank line (event end).
        let mut p = SseParser::default();
        p.push(b"data: a\r");
        assert!(drain(&mut p).is_empty());
        p.push(b"\ndata: b\r\n\r\n");
        assert_eq!(drain(&mut p), ["a\nb"]);
    }

    #[test]
    fn incomplete_event_is_not_emitted() {
        let mut p = SseParser::default();
        p.push(b"data: partial\n");
        assert_eq!(drain(&mut p), Vec::<String>::new());
    }

    #[test]
    fn a_line_beyond_the_limit_is_an_error_wherever_the_reads_are_cut() {
        // The line is checked as it is consumed: 64 bytes pass, 65 fail, however the input arrives.
        for (len, fails) in [(64, false), (65, true)] {
            let mut bytes = vec![b':'; len];
            bytes.extend_from_slice(b"\ndata: ok\n\n");
            for cut in 0..=bytes.len() {
                let mut p = SseParser::with_limit(64);
                let mut got = Vec::new();
                let mut failed = false;
                for part in [&bytes[..cut], &bytes[cut..]] {
                    p.push(part);
                    loop {
                        match p.next_event() {
                            Ok(Some(d)) => got.push(d),
                            Ok(None) => break,
                            Err(_) => {
                                failed = true;
                                break;
                            }
                        }
                    }
                }
                assert_eq!(failed, fails, "{len} bytes, cut at {cut}");
                assert_eq!(got.is_empty(), fails, "{len} bytes, cut at {cut}");
            }
        }
        // An unterminated line is too long as soon as it is.
        let mut p = SseParser::with_limit(64);
        p.push(&[b'x'; 40]);
        assert!(p.next_event().is_ok());
        p.push(&[b'x'; 40]);
        assert!(p.next_event().is_err());
        // Within the limit nothing is rejected, however many lines pass through.
        let mut p = SseParser::with_limit(64);
        for _ in 0..100 {
            p.push(b"data: abcdefghij\n\n");
            assert_eq!(drain(&mut p), ["abcdefghij"]);
        }
    }

    /// The data as joined is what a reader has to hold, so its line ends count, and an event of nothing else too.
    #[test]
    fn the_line_ends_between_data_lines_count() {
        let taken = |mut parser: SseParser, lines: &[String]| {
            parser.push((lines.join("\n") + "\n\n").as_bytes());
            parser.next_event().map(|event| event.map(|data| data.len()))
        };
        let empty = |count: usize| vec!["data:".to_owned(); count];
        let halves = |second: usize| [32, second].map(|n| format!("data: {}", "x".repeat(n)));
        for limited in [SseParser::with_limit, SseParser::with_data_limit] {
            assert_eq!(taken(limited(64), &empty(65)), Ok(Some(64)));
            assert!(taken(limited(64), &empty(66)).is_err());
            assert_eq!(taken(limited(64), &halves(31)), Ok(Some(64)));
            assert!(taken(limited(64), &halves(32)).is_err());
        }
        // The field name counts for a line, not for the data.
        let line = |n: usize| [format!("data: {}", "x".repeat(n))];
        assert!(taken(SseParser::with_limit(64), &line(59)).is_err());
        assert_eq!(taken(SseParser::with_data_limit(64), &line(64)), Ok(Some(64)));
        assert!(taken(SseParser::with_data_limit(64), &line(65)).is_err());
    }

    #[test]
    fn event_data_beyond_the_limit_is_an_error() {
        let mut p = SseParser::with_limit(64);
        let mut failed = false;
        for _ in 0..20 {
            p.push(b"data: abcdefghij\n");
            if p.next_event().is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed);
    }
}
