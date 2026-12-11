//! Incremental Server-Sent Events parser. Input arrives in arbitrary byte chunks.

#[derive(Default)]
pub(crate) struct SseParser {
    buf: Vec<u8>,
    data: Vec<String>,
}

impl SseParser {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Next complete event's `data` payload (multi-line data joined with `\n`).
    /// The `event:` name is ignored: the API repeats it as `type` inside the JSON.
    pub(crate) fn next_event(&mut self) -> Option<String> {
        loop {
            let nl = self.buf.iter().position(|&b| b == b'\n')?;
            let raw: Vec<u8> = self.buf.drain(..=nl).collect();
            // Only whole lines are decoded, so a multi-byte char split across reads is safe.
            let line = String::from_utf8_lossy(&raw[..nl]);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.is_empty() {
                if !self.data.is_empty() {
                    return Some(std::mem::take(&mut self.data).join("\n"));
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                self.data.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
            }
            // `event:`, `id:`, `retry:` and `:` comments carry nothing we use.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(p: &mut SseParser) -> Vec<String> {
        std::iter::from_fn(|| p.next_event()).collect()
    }

    const STREAM: &str = "event: ping\ndata: {\"a\":\"é😀\"}\n\n: comment\r\nevent: x\r\ndata: one\r\ndata: two\r\n\r\ndata:nospace\n\n";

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
    fn split_at_every_byte_position() {
        let bytes = STREAM.as_bytes();
        for cut in 0..=bytes.len() {
            let mut p = SseParser::default();
            let mut got = Vec::new();
            p.push(&bytes[..cut]);
            got.extend(drain(&mut p));
            p.push(&bytes[cut..]);
            got.extend(drain(&mut p));
            assert_eq!(got, expected(), "cut at {cut}");
        }
    }

    #[test]
    fn one_byte_at_a_time() {
        let mut p = SseParser::default();
        let mut got = Vec::new();
        for b in STREAM.as_bytes() {
            p.push(&[*b]);
            got.extend(drain(&mut p));
        }
        assert_eq!(got, expected());
    }

    #[test]
    fn incomplete_event_is_not_emitted() {
        let mut p = SseParser::default();
        p.push(b"data: partial\n");
        assert_eq!(drain(&mut p), Vec::<String>::new());
    }
}
