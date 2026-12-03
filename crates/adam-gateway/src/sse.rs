//! A server-sent-events reader: bytes in, the `data` of each whole event out. It keeps one incomplete
//! line and one incomplete event, and refuses an event over the bound (it is skipped, never half read).

/// An event over this is dropped. A Responses event with a megabyte of text is not one the gateway reads.
const MAX_EVENT: usize = 4 << 20;

/// Reads events from chunks as they arrive.
#[derive(Debug, Default)]
pub struct SseReader {
    line: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
    overflowed: bool,
}

impl SseReader {
    /// A reader that has seen nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk; get the `data` of every event it completes (`data:` lines joined by a newline).
    ///
    /// A line that lies whole inside the chunk is read in place; only the part of a line that waits for the next chunk
    /// is copied.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut events = Vec::new();
        let mut rest = chunk;
        while !rest.is_empty() {
            let Some(end) = rest.iter().position(|&b| b == b'\n') else {
                self.keep(rest);
                break;
            };
            let (head, tail) = (&rest[..end], &rest[end + 1..]);
            if self.line.is_empty() {
                let room = MAX_EVENT.saturating_sub(self.data.len());
                if head.len() > room {
                    self.overflowed = true;
                }
                self.read_line(&head[..head.len().min(room)], &mut events);
            } else {
                self.keep(head);
                let line = std::mem::take(&mut self.line);
                self.read_line(&line, &mut events);
                self.line = line;
                self.line.clear();
            }
            rest = tail;
        }
        events
    }

    /// Keep the start of a line that is not complete, up to the event bound.
    fn keep(&mut self, bytes: &[u8]) {
        let room = MAX_EVENT.saturating_sub(self.line.len() + self.data.len());
        if bytes.len() > room {
            self.overflowed = true;
        }
        self.line.extend_from_slice(&bytes[..bytes.len().min(room)]);
    }

    /// The stream ended: an event with no blank line after it is read too.
    pub fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut events = Vec::new();
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.read_line(&line, &mut events);
        }
        self.dispatch(&mut events);
        events
    }

    fn read_line(&mut self, line: &[u8], events: &mut Vec<Vec<u8>>) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            self.dispatch(events);
        } else if let Some(rest) = line.strip_prefix(b"data:") {
            let rest = rest.strip_prefix(b" ").unwrap_or(rest);
            if self.has_data {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(rest);
            self.has_data = true;
        }
        // `event:`, `id:`, `retry:` and comments carry nothing the gateway reads: the data names its type.
    }

    fn dispatch(&mut self, events: &mut Vec<Vec<u8>>) {
        let overflowed = std::mem::take(&mut self.overflowed);
        let data = std::mem::take(&mut self.data);
        if std::mem::take(&mut self.has_data) && !overflowed {
            events.push(data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_read_across_chunk_boundaries() {
        let text = "event: a\ndata: {\"x\":1}\n\ndata: two\r\n\r\n: comment\n\ndata: [DONE]\n\n";
        let mut r = SseReader::new();
        let mut got = Vec::new();
        for piece in text.as_bytes().chunks(3) {
            got.extend(r.feed(piece));
        }
        assert_eq!(
            got,
            [b"{\"x\":1}".to_vec(), b"two".to_vec(), b"[DONE]".to_vec()]
        );
    }

    #[test]
    fn an_event_over_the_bound_is_skipped_and_the_next_is_read() {
        let mut r = SseReader::new();
        let mut got = Vec::new();
        got.extend(r.feed(b"data: "));
        for _ in 0..(MAX_EVENT / 1024 + 2) {
            got.extend(r.feed(&[b'x'; 1024]));
        }
        got.extend(r.feed(b"\n\ndata: ok\n\n"));
        assert_eq!(got, [b"ok".to_vec()]);
        // The same event, whole inside one chunk.
        let mut big = b"data: ".to_vec();
        big.resize(MAX_EVENT + 10, b'x');
        big.extend(b"\n\ndata: ok\n\n");
        assert_eq!(SseReader::new().feed(&big), [b"ok".to_vec()]);
    }

    #[test]
    fn data_lines_join_and_an_unterminated_event_is_read_at_the_end() {
        let mut r = SseReader::new();
        assert!(r.feed(b"data: a\ndata: b\n\ndata: tail").len() == 1);
        assert_eq!(r.finish(), [b"tail".to_vec()]);
    }
}
