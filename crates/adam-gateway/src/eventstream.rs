//! A reader of AWS's event-stream framing (`application/vnd.amazon.eventstream`), the binary stream Amazon Bedrock's
//! `InvokeModelWithResponseStream` answers with. Only reading: the gateway never sends a framed stream.
//!
//! One message, as AWS describes it (Amazon Transcribe's "Event stream encoding", *verified 2026-12-05*):
//!
//! ```text
//! total length (u32 BE) | headers length (u32 BE) | prelude CRC (u32 BE) | headers | payload | message CRC (u32 BE)
//! ```
//!
//! The total length counts the whole message, both lengths and both CRCs included, so a message without headers or
//! payload is 16 bytes. The prelude CRC covers the first 8 bytes; the message CRC covers everything before it. Both are
//! CRC-32 as gzip computes it (RFC 1952). A header is a name length (u8), the name, a value type (u8) and the value;
//! the value's size per type (0 and 1 none, 2 one byte, 3 two, 4 four, 5 eight, 6 and 7 a u16 BE length then the bytes,
//! 8 eight, 9 sixteen) is the one the AWS SDKs read (smithy-rs `aws-smithy-eventstream`, *verified 2026-12-05*).
//!
//! A message longer than [`MAX_MESSAGE`] is refused before it is buffered: the AWS C runtime's own limit
//! (`AWS_EVENT_STREAM_MAX_MESSAGE_SIZE`, 24 MiB, *verified 2026-12-05*), so one bad length can never make the gateway
//! hold more than that per stream.

/// The largest message accepted, its total length included (the AWS C runtime's limit).
pub const MAX_MESSAGE: usize = 24 * 1024 * 1024;

/// The bytes before the headers: two lengths and the prelude CRC.
const PRELUDE: usize = 12;
/// The prelude and the message CRC: the size of an empty message.
const OVERHEAD: usize = PRELUDE + 4;

/// CRC-32 (IEEE 802.3, reflected, the gzip variant), one table built at compile time. Written here instead of adding a
/// crate: twelve lines, and the vectors in the tests are AWS's own.
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

/// The CRC-32 of `bytes`.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc = CRC_TABLE[((crc ^ u32::from(*byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// Why a stream could not be read. Names no value from the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// The total length is below 16 bytes, above [`MAX_MESSAGE`], or leaves no room for the headers.
    #[error("an event-stream message has an impossible length")]
    Length,
    /// The prelude's CRC does not match.
    #[error("an event-stream prelude failed its checksum")]
    PreludeChecksum,
    /// The message's CRC does not match.
    #[error("an event-stream message failed its checksum")]
    MessageChecksum,
    /// A header runs past the headers, has an unknown value type, or a string that is not UTF-8.
    #[error("an event-stream message has a malformed header")]
    Header,
}

/// One message: its string headers (the only kind the gateway reads) and its payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The headers whose value is a string (type 7), in order. Headers of other types are read and skipped.
    pub headers: Vec<(String, String)>,
    /// The payload.
    pub payload: Vec<u8>,
}

impl Message {
    /// The string value of the header `name`.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn headers(mut bytes: &[u8]) -> Result<Vec<(String, String)>, FrameError> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let name_len = usize::from(bytes[0]);
        let name = bytes.get(1..1 + name_len).ok_or(FrameError::Header)?;
        let name = std::str::from_utf8(name).map_err(|_| FrameError::Header)?;
        let kind = *bytes.get(1 + name_len).ok_or(FrameError::Header)?;
        let rest = &bytes[2 + name_len..];
        let (size, skip) = match kind {
            0 | 1 => (0, 0),
            2 => (1, 0),
            3 => (2, 0),
            4 => (4, 0),
            5 | 8 => (8, 0),
            9 => (16, 0),
            6 | 7 => {
                let len = rest.get(..2).ok_or(FrameError::Header)?;
                (usize::from(u16::from_be_bytes([len[0], len[1]])), 2)
            }
            _ => return Err(FrameError::Header),
        };
        let value = rest.get(skip..skip + size).ok_or(FrameError::Header)?;
        if kind == 7 {
            let value = std::str::from_utf8(value).map_err(|_| FrameError::Header)?;
            out.push((name.to_owned(), value.to_owned()));
        }
        bytes = &rest[skip + size..];
    }
    Ok(out)
}

/// Reads messages from a byte stream that arrives in pieces of any size: a message split across reads waits for its
/// rest, several in one read all come out.
#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
    failed: bool,
}

impl Decoder {
    /// A decoder that has seen nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add `bytes` and return the messages they complete.
    ///
    /// # Errors
    /// A [`FrameError`] at the first message that cannot be read. The decoder then refuses everything after it: a
    /// framed stream has no way to find the next message once a length is wrong.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Message>, FrameError> {
        if self.failed {
            return Err(FrameError::Length);
        }
        self.buffer.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut start = 0;
        let result = loop {
            let rest = &self.buffer[start..];
            if rest.len() < PRELUDE {
                break Ok(());
            }
            match Self::message(rest) {
                Ok(Some((message, used))) => {
                    out.push(message);
                    start += used;
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        self.buffer.drain(..start);
        match result {
            Ok(()) => Ok(out),
            Err(error) => {
                self.failed = true;
                self.buffer.clear();
                Err(error)
            }
        }
    }

    /// Whether bytes of an unfinished message are waiting. At the end of a stream, that means it was cut.
    #[must_use]
    pub fn has_partial(&self) -> bool {
        !self.buffer.is_empty()
    }

    /// The first message of `bytes` and its length; `None` when it has not all arrived. `bytes` holds a whole prelude.
    fn message(bytes: &[u8]) -> Result<Option<(Message, usize)>, FrameError> {
        let total = be32(&bytes[0..4]) as usize;
        let header_len = be32(&bytes[4..8]) as usize;
        if crc32(&bytes[0..8]) != be32(&bytes[8..12]) {
            return Err(FrameError::PreludeChecksum);
        }
        if !(OVERHEAD..=MAX_MESSAGE).contains(&total) || header_len > total - OVERHEAD {
            return Err(FrameError::Length);
        }
        if bytes.len() < total {
            return Ok(None);
        }
        let body_end = total - 4;
        if crc32(&bytes[..body_end]) != be32(&bytes[body_end..total]) {
            return Err(FrameError::MessageChecksum);
        }
        let headers = headers(&bytes[PRELUDE..PRELUDE + header_len])?;
        let payload = bytes[PRELUDE + header_len..body_end].to_vec();
        Ok(Some((Message { headers, payload }, total)))
    }
}

/// One message with these string headers and this payload, framed. For tests and stubs: the gateway only reads.
#[must_use]
pub fn encode(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut head = Vec::new();
    for (name, value) in headers {
        head.push(u8::try_from(name.len()).unwrap_or(u8::MAX));
        head.extend_from_slice(name.as_bytes());
        head.push(7);
        head.extend_from_slice(&u16::try_from(value.len()).unwrap_or(u16::MAX).to_be_bytes());
        head.extend_from_slice(value.as_bytes());
    }
    let total = OVERHEAD + head.len() + payload.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&u32::try_from(total).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(&u32::try_from(head.len()).unwrap_or(u32::MAX).to_be_bytes());
    let prelude_crc = crc32(&out);
    out.extend_from_slice(&prelude_crc.to_be_bytes());
    out.extend_from_slice(&head);
    out.extend_from_slice(payload);
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AWS's own vector, no headers and the payload `{'foo':'bar'}` (aws-c-event-stream's
    /// `tests/message_deserializer_test.c`, as smithy-rs repeats it).
    const NO_HEADERS: [u8; 29] = [
        0x00, 0x00, 0x00, 0x1D, 0x00, 0x00, 0x00, 0x00, 0xfd, 0x52, 0x8c, 0x5a, 0x7b, 0x27, 0x66,
        0x6f, 0x6f, 0x27, 0x3a, 0x27, 0x62, 0x61, 0x72, 0x27, 0x7d, 0xc3, 0x65, 0x39, 0x36,
    ];

    /// The same with one header, `content-type: application/json`.
    const ONE_HEADER: [u8; 61] = [
        0x00, 0x00, 0x00, 0x3D, 0x00, 0x00, 0x00, 0x20, 0x07, 0xFD, 0x83, 0x96, 0x0C, b'c', b'o',
        b'n', b't', b'e', b'n', b't', b'-', b't', b'y', b'p', b'e', 0x07, 0x00, 0x10, b'a', b'p',
        b'p', b'l', b'i', b'c', b'a', b't', b'i', b'o', b'n', b'/', b'j', b's', b'o', b'n', 0x7b,
        0x27, 0x66, 0x6f, 0x6f, 0x27, 0x3a, 0x27, 0x62, 0x61, 0x72, 0x27, 0x7d, 0x8D, 0x9C, 0x08,
        0xB1,
    ];

    #[test]
    fn the_crc_is_gzip_s() {
        // The check value of CRC-32/ISO-HDLC.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn aws_s_vectors_are_read() {
        let mut decoder = Decoder::new();
        let messages = decoder.feed(&NO_HEADERS).unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].headers.is_empty());
        assert_eq!(messages[0].payload, b"{'foo':'bar'}");
        let messages = decoder.feed(&ONE_HEADER).unwrap();
        assert_eq!(messages[0].header("content-type"), Some("application/json"));
        assert_eq!(messages[0].payload, b"{'foo':'bar'}");
        assert!(!decoder.has_partial());
    }

    #[test]
    fn what_encode_writes_is_aws_s_vector() {
        assert_eq!(
            encode(&[("content-type", "application/json")], b"{'foo':'bar'}"),
            ONE_HEADER
        );
        assert_eq!(encode(&[], b"{'foo':'bar'}"), NO_HEADERS);
    }

    #[test]
    fn a_message_split_across_reads_waits_for_its_rest() {
        let mut stream = encode(&[(":event-type", "chunk")], b"first");
        stream.extend(encode(&[(":event-type", "chunk")], b"second"));
        // Every split point, including inside the prelude.
        for split in 0..stream.len() {
            let mut decoder = Decoder::new();
            let mut messages = decoder.feed(&stream[..split]).unwrap();
            messages.extend(decoder.feed(&stream[split..]).unwrap());
            let payloads: Vec<_> = messages.iter().map(|m| m.payload.clone()).collect();
            assert_eq!(
                payloads,
                vec![b"first".to_vec(), b"second".to_vec()],
                "{split}"
            );
            assert!(!decoder.has_partial());
        }
        // One byte at a time.
        let mut decoder = Decoder::new();
        let count: usize = stream
            .iter()
            .map(|b| decoder.feed(std::slice::from_ref(b)).unwrap().len())
            .sum();
        assert_eq!(count, 2);
    }

    #[test]
    fn a_cut_message_is_left_partial() {
        let frame = encode(&[], b"payload");
        let mut decoder = Decoder::new();
        assert!(decoder.feed(&frame[..frame.len() - 1]).unwrap().is_empty());
        assert!(decoder.has_partial());
    }

    #[test]
    fn a_bad_message_crc_is_refused_and_so_is_everything_after() {
        let mut frame = NO_HEADERS;
        frame[28] ^= 0x01;
        let mut decoder = Decoder::new();
        assert_eq!(decoder.feed(&frame), Err(FrameError::MessageChecksum));
        assert!(decoder.feed(&NO_HEADERS).is_err());
        // A changed payload byte is caught by the same CRC.
        let mut frame = NO_HEADERS;
        frame[14] ^= 0x20;
        assert_eq!(
            Decoder::new().feed(&frame),
            Err(FrameError::MessageChecksum)
        );
    }

    #[test]
    fn a_bad_prelude_crc_is_refused_before_the_length_is_trusted() {
        let mut frame = NO_HEADERS;
        frame[8] ^= 0x01;
        assert_eq!(
            Decoder::new().feed(&frame),
            Err(FrameError::PreludeChecksum)
        );
        // A huge length with a wrong prelude CRC is refused at once, nothing is buffered for it.
        let mut huge = vec![0xFF, 0xFF, 0xFF, 0xF0, 0, 0, 0, 0, 0, 0, 0, 0];
        huge.extend([0u8; 4]);
        assert_eq!(Decoder::new().feed(&huge), Err(FrameError::PreludeChecksum));
    }

    #[test]
    fn an_impossible_length_is_refused() {
        for (total, header_len) in [(8u32, 0u32), (u32::MAX, 0), (20, 10)] {
            let mut prelude = Vec::new();
            prelude.extend(total.to_be_bytes());
            prelude.extend(header_len.to_be_bytes());
            let crc = crc32(&prelude);
            prelude.extend(crc.to_be_bytes());
            assert_eq!(
                Decoder::new().feed(&prelude),
                Err(FrameError::Length),
                "{total} {header_len}"
            );
        }
    }

    #[test]
    fn headers_of_every_type_are_read_and_only_strings_kept() {
        let mut head = Vec::new();
        let mut push = |name: &str, kind: u8, value: &[u8]| {
            head.push(u8::try_from(name.len()).unwrap());
            head.extend_from_slice(name.as_bytes());
            head.push(kind);
            head.extend_from_slice(value);
        };
        push("t", 0, &[]);
        push("f", 1, &[]);
        push("b", 2, &[1]);
        push("s", 3, &[0, 1]);
        push("i", 4, &[0, 0, 0, 1]);
        push("l", 5, &[0; 8]);
        push("a", 6, &[0, 2, 9, 9]);
        push(":event-type", 7, &[0, 5, b'c', b'h', b'u', b'n', b'k']);
        push("d", 8, &[0; 8]);
        push("u", 9, &[0; 16]);
        let total = OVERHEAD + head.len();
        let mut frame = Vec::new();
        frame.extend(u32::try_from(total).unwrap().to_be_bytes());
        frame.extend(u32::try_from(head.len()).unwrap().to_be_bytes());
        let crc = crc32(&frame);
        frame.extend(crc.to_be_bytes());
        frame.extend(&head);
        let crc = crc32(&frame);
        frame.extend(crc.to_be_bytes());
        let messages = Decoder::new().feed(&frame).unwrap();
        assert_eq!(
            messages[0].headers,
            vec![(":event-type".to_owned(), "chunk".to_owned())]
        );
        assert!(messages[0].payload.is_empty());
    }

    #[test]
    fn a_header_that_runs_past_the_headers_is_refused() {
        // A string header that claims 200 bytes in a 10-byte header block, CRCs correct.
        let head = [1u8, b'x', 7, 0, 200, b'a', b'b', b'c', b'd', b'e'];
        let total = OVERHEAD + head.len();
        let mut frame = Vec::new();
        frame.extend(u32::try_from(total).unwrap().to_be_bytes());
        frame.extend(u32::try_from(head.len()).unwrap().to_be_bytes());
        let crc = crc32(&frame);
        frame.extend(crc.to_be_bytes());
        frame.extend(head);
        let crc = crc32(&frame);
        frame.extend(crc.to_be_bytes());
        assert_eq!(Decoder::new().feed(&frame), Err(FrameError::Header));
    }
}
