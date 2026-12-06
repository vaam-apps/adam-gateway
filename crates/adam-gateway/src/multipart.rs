//! `multipart/form-data` (RFC 7578), both ways, for the speech door and its upstream adapters.
//!
//! It is written here, small and strict, and not taken from a crate: the form of the door has a few known fields and one file,
//! and a parser with that much to do is shorter than the dependency that does more (and a new crate on a trust boundary is a
//! decision of its own; `deny.toml` is not touched). What it does not do: nested `multipart/mixed`, a `Content-Transfer-Encoding`
//! other than binary, a part's header folded over lines, a file named `filename*`. Each of those is a refusal, not a guess.
//!
//! **Reading** ([`parse`]) works on a body already held in memory and already cut to the door's size limit. It keeps at most
//! [`MAX_PARTS`] parts and [`MAX_HEADER`] bytes of headers per part, reads a text field only up to [`MAX_FIELD`] bytes, and
//! never copies the file: the file is a slice of the body.

use bytes::Bytes;

/// The most parts a form may have.
pub const MAX_PARTS: usize = 16;
/// The most bytes of one part's headers.
pub const MAX_HEADER: usize = 4096;
/// The most bytes of a text field's value.
pub const MAX_FIELD: usize = 1024;

/// A form that could not be read. A fixed sentence each; the caller's bytes are never repeated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FormError {
    /// The `Content-Type` is not `multipart/form-data` with a boundary.
    #[error("the request is not multipart/form-data with a boundary")]
    NotMultipart,
    /// The body does not follow the form's framing.
    #[error("the form is malformed")]
    Malformed,
    /// More parts, longer headers or a longer text value than the door reads.
    #[error("the form is larger than the door reads")]
    TooLarge,
    /// A part with no `name`, or a header the reader does not handle.
    #[error("a part of the form has no name or an unsupported header")]
    BadPart,
}

/// One part of a form.
#[derive(Clone, Debug)]
pub struct Part {
    /// The field's name.
    pub name: String,
    /// `Content-Type`, when the part has one.
    pub content_type: Option<String>,
    /// Whether the part is a file (its `Content-Disposition` has a `filename`). The name itself is never kept.
    pub is_file: bool,
    /// The part's bytes.
    pub data: Bytes,
}

/// The boundary of a `multipart/form-data` content type.
fn boundary_of(content_type: &str) -> Option<String> {
    let mut pieces = content_type.split(';');
    if !pieces
        .next()?
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return None;
    }
    for piece in pieces {
        let (key, value) = piece.split_once('=')?;
        if key.trim().eq_ignore_ascii_case("boundary") {
            let value = value.trim().trim_matches('"');
            // RFC 2046: 1 to 70 characters of a restricted set.
            let fits = !value.is_empty()
                && value.len() <= 70
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"'()+_,-./:=? ".contains(&b));
            return fits.then(|| value.to_owned());
        }
    }
    None
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

/// The value of `key="..."` (or `key=token`) in a header's parameters.
fn parameter(header: &str, key: &str) -> Option<String> {
    for piece in header.split(';').skip(1) {
        let Some((name, value)) = piece.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(key) {
            return Some(value.trim().trim_matches('"').to_owned());
        }
    }
    None
}

/// Read a form.
///
/// # Errors
/// A [`FormError`] when the content type is not a multipart form, the framing is broken, or the form is larger than the door reads.
pub fn parse(content_type: &str, body: &Bytes) -> Result<Vec<Part>, FormError> {
    let boundary = boundary_of(content_type).ok_or(FormError::NotMultipart)?;
    let first = format!("--{boundary}").into_bytes();
    let separator = format!("\r\n--{boundary}").into_bytes();
    // The preamble before the first delimiter is ignored.
    let mut at = if body.starts_with(&first) {
        first.len()
    } else {
        find(body, &separator, 0).ok_or(FormError::Malformed)? + separator.len()
    };
    let mut parts = Vec::new();
    loop {
        // After a delimiter: `--` ends the form, CRLF starts a part. Transport padding (spaces) is allowed before the CRLF.
        let rest = body.get(at..).ok_or(FormError::Malformed)?;
        if rest.starts_with(b"--") {
            return Ok(parts);
        }
        let skip = rest
            .iter()
            .take_while(|b| **b == b' ' || **b == b'\t')
            .count();
        if !rest[skip..].starts_with(b"\r\n") {
            return Err(FormError::Malformed);
        }
        let start = at + skip + 2;
        if parts.len() >= MAX_PARTS {
            return Err(FormError::TooLarge);
        }
        // The headers end at the first blank line; a part with no header has its blank line right at `start`.
        let (headers, data_start) = if body[start..].starts_with(b"\r\n") {
            ("", start + 2)
        } else {
            let head_end = find(body, b"\r\n\r\n", start).ok_or(FormError::Malformed)?;
            let text =
                std::str::from_utf8(&body[start..head_end]).map_err(|_| FormError::BadPart)?;
            (text, head_end + 4)
        };
        if headers.len() > MAX_HEADER {
            return Err(FormError::TooLarge);
        }
        // The data ends at the next delimiter, which is preceded by a CRLF that belongs to it.
        let end = find(body, &separator, data_start).ok_or(FormError::Malformed)?;
        let data = body.slice(data_start..end);
        let mut name = None;
        let mut content_type = None;
        let mut is_file = false;
        for line in headers.split("\r\n").filter(|line| !line.is_empty()) {
            let (key, value) = line.split_once(':').ok_or(FormError::BadPart)?;
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "content-disposition" => {
                    if !value
                        .split(';')
                        .next()
                        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("form-data"))
                    {
                        return Err(FormError::BadPart);
                    }
                    name = parameter(value, "name");
                    is_file = parameter(value, "filename").is_some();
                    if parameter(value, "filename*").is_some() {
                        return Err(FormError::BadPart);
                    }
                }
                "content-type" => content_type = Some(value.to_owned()),
                "content-transfer-encoding" => {
                    if !value.eq_ignore_ascii_case("binary") && !value.eq_ignore_ascii_case("8bit")
                    {
                        return Err(FormError::BadPart);
                    }
                }
                _ => return Err(FormError::BadPart),
            }
        }
        let name = name
            .filter(|n| !n.is_empty() && n.len() <= 64)
            .ok_or(FormError::BadPart)?;
        if !is_file && data.len() > MAX_FIELD {
            return Err(FormError::TooLarge);
        }
        parts.push(Part {
            name,
            content_type,
            is_file,
            data,
        });
        at = end + separator.len();
    }
}

/// A form written for an upstream.
#[derive(Debug)]
pub struct FormWriter {
    boundary: String,
    body: Vec<u8>,
}

impl Default for FormWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl FormWriter {
    /// An empty form with a boundary of its own.
    #[must_use]
    pub fn new() -> Self {
        Self {
            boundary: format!("adam-gateway-{}", uuid::Uuid::new_v4().simple()),
            body: Vec::new(),
        }
    }

    /// A text field. `name` is one of the adapter's own constants.
    pub fn text(&mut self, name: &str, value: &str) -> &mut Self {
        self.body.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n",
                self.boundary
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// A file. `filename` is the adapter's own (`audio.wav`), never the caller's.
    pub fn file(
        &mut self,
        name: &str,
        filename: &str,
        content_type: &str,
        data: &[u8],
    ) -> &mut Self {
        self.body.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n",
                self.boundary
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(data);
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// The `Content-Type` and the body.
    #[must_use]
    pub fn finish(mut self) -> (String, Bytes) {
        self.body
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        (
            format!("multipart/form-data; boundary={}", self.boundary),
            Bytes::from(self.body),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(parts: &[(&str, Option<&str>, &[u8])]) -> (String, Bytes) {
        let mut writer = FormWriter::new();
        for (name, file, data) in parts {
            match file {
                Some(content_type) => writer.file(name, "x.wav", content_type, data),
                None => writer.text(name, std::str::from_utf8(data).unwrap()),
            };
        }
        writer.finish()
    }

    #[test]
    fn a_form_written_is_a_form_read() {
        let audio: Vec<u8> = (0..=255).collect();
        let (content_type, body) = form(&[
            ("model", None, b"whisper-1"),
            ("file", Some("audio/wav"), &audio),
            ("language", None, b"fr"),
        ]);
        let parts = parse(&content_type, &body).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].name, "model");
        assert!(!parts[0].is_file);
        assert_eq!(&parts[0].data[..], b"whisper-1");
        assert!(parts[1].is_file);
        assert_eq!(parts[1].content_type.as_deref(), Some("audio/wav"));
        assert_eq!(&parts[1].data[..], &audio[..]);
        assert_eq!(&parts[2].data[..], b"fr");
    }

    #[test]
    fn a_file_may_hold_the_boundary_text_less_its_dashes_and_crlf_and_an_empty_value_is_read() {
        let (content_type, body) =
            form(&[("a", None, b""), ("file", Some("audio/wav"), b"--x\r\n--y")]);
        let parts = parse(&content_type, &body).unwrap();
        assert_eq!(&parts[0].data[..], b"");
        assert_eq!(&parts[1].data[..], b"--x\r\n--y");
    }

    #[test]
    fn what_is_not_a_form_is_refused() {
        let body = Bytes::from_static(b"{}");
        assert_eq!(
            parse("application/json", &body).unwrap_err(),
            FormError::NotMultipart
        );
        assert_eq!(
            parse("multipart/form-data", &body).unwrap_err(),
            FormError::NotMultipart
        );
        assert_eq!(
            parse("multipart/form-data; boundary=abc", &body).unwrap_err(),
            FormError::Malformed
        );
        let cut =
            Bytes::from_static(b"--abc\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nvalue");
        assert_eq!(
            parse("multipart/form-data; boundary=abc", &cut).unwrap_err(),
            FormError::Malformed
        );
        let unnamed =
            Bytes::from_static(b"--abc\r\nContent-Type: text/plain\r\n\r\nv\r\n--abc--\r\n");
        assert_eq!(
            parse("multipart/form-data; boundary=abc", &unnamed).unwrap_err(),
            FormError::BadPart
        );
        let encoded = Bytes::from_static(
            b"--abc\r\nContent-Disposition: form-data; name=\"a\"\r\nContent-Transfer-Encoding: base64\r\n\r\nv\r\n--abc--\r\n",
        );
        assert_eq!(
            parse("multipart/form-data; boundary=abc", &encoded).unwrap_err(),
            FormError::BadPart
        );
    }

    #[test]
    fn the_form_is_bounded() {
        let many: Vec<(String, Vec<u8>)> = (0..=MAX_PARTS)
            .map(|i| (format!("f{i}"), vec![b'x']))
            .collect();
        let refs: Vec<(&str, Option<&str>, &[u8])> = many
            .iter()
            .map(|(n, d)| (n.as_str(), None, d.as_slice()))
            .collect();
        let (content_type, body) = form(&refs);
        assert_eq!(
            parse(&content_type, &body).unwrap_err(),
            FormError::TooLarge
        );
        let long = vec![b'x'; MAX_FIELD + 1];
        let (content_type, body) = form(&[("model", None, &long)]);
        assert_eq!(
            parse(&content_type, &body).unwrap_err(),
            FormError::TooLarge
        );
    }

    #[test]
    fn a_quoted_boundary_and_a_preamble_are_read() {
        let body = Bytes::from_static(
            b"preamble\r\n--b1\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n--b1--\r\nepilogue",
        );
        let parts = parse("multipart/form-data; charset=utf-8; boundary=\"b1\"", &body).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(&parts[0].data[..], b"m");
    }
}
