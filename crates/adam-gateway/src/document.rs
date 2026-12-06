//! The `DocumentText` port (ADR-AG-0009): a file's bytes in, its text out, within limits of size and time.
//!
//! The gateway reads a person's `input_file` in two steps. [`crate::files`] checks it (a pure module); this port turns
//! the checked bytes into text. [`DocumentKind`] is a closed enum, the allow-list, so a new kind fails to compile
//! wherever a kind is matched. The adapters here are [`PlainText`] (a UTF-8 check) and [`NoDocumentText`] (refuses
//! every call). The PDF adapter lives in `document_pdf`. [`crate::testkit::FakeDocumentText`] and the
//! `document_text_conformance!` macro are the testkit: every adapter runs the macro.
//!
//! Text over [`DocumentLimits::max_text_bytes`] is refused with [`DocumentError::TooLarge`], never cut (ADR-AG-0009,
//! decision 7). The first plan of this port had a `cut` flag on the answer; the owner's decision replaced it.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

/// The kinds of file the gateway reads: the allow-list of ADR-AG-0009. Closed on purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DocumentKind {
    /// `application/pdf`.
    Pdf,
    /// `text/plain`.
    PlainText,
    /// `text/markdown`.
    Markdown,
    /// `text/csv`.
    Csv,
    /// `application/json`.
    Json,
}

impl DocumentKind {
    /// Every kind, in the order of the allow-list.
    pub const ALL: [DocumentKind; 5] = [
        DocumentKind::Pdf,
        DocumentKind::PlainText,
        DocumentKind::Markdown,
        DocumentKind::Csv,
        DocumentKind::Json,
    ];

    /// The media type of this kind, as the gateway accepts and names it.
    pub const fn media_type(self) -> &'static str {
        match self {
            DocumentKind::Pdf => "application/pdf",
            DocumentKind::PlainText => "text/plain",
            DocumentKind::Markdown => "text/markdown",
            DocumentKind::Csv => "text/csv",
            DocumentKind::Json => "application/json",
        }
    }

    /// The kind of an allow-listed media type (no parameters, lower case), or `None`.
    pub fn from_media_type(media_type: &str) -> Option<DocumentKind> {
        DocumentKind::ALL
            .into_iter()
            .find(|kind| kind.media_type() == media_type)
    }

    /// A short label for logs and spans: the kind, never the name or the content.
    pub const fn label(self) -> &'static str {
        match self {
            DocumentKind::Pdf => "pdf",
            DocumentKind::PlainText => "plain_text",
            DocumentKind::Markdown => "markdown",
            DocumentKind::Csv => "csv",
            DocumentKind::Json => "json",
        }
    }
}

/// The text limit ADR-AG-0009 sets: a file whose text is longer is refused (256 KiB).
pub const MAX_TEXT_BYTES: usize = 256 * 1024;

/// What one call may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentLimits {
    /// The most text, in bytes, an answer may hold. More is [`DocumentError::TooLarge`].
    pub max_text_bytes: usize,
    /// The wall-clock time the call may take. More is [`DocumentError::TimedOut`].
    pub timeout: Duration,
}

impl Default for DocumentLimits {
    fn default() -> Self {
        DocumentLimits {
            max_text_bytes: MAX_TEXT_BYTES,
            timeout: Duration::from_secs(15),
        }
    }
}

/// A file's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentTextOut {
    /// The text, at most [`DocumentLimits::max_text_bytes`] bytes.
    pub text: String,
    /// The file has no text to read (a scanned PDF, an empty file). The text holds only whitespace.
    pub empty: bool,
}

impl DocumentTextOut {
    /// An answer for this text; `empty` is set when it holds nothing but whitespace.
    pub fn new(text: String) -> Self {
        let empty = text.trim().is_empty();
        DocumentTextOut { text, empty }
    }
}

/// Why a file gave no text. The callers decide from the variant; none carries a name, bytes or text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DocumentError {
    /// The bytes are not a readable file of the kind: bad encoding, a malformed or hostile file, a crashed parser.
    #[error("the file could not be read")]
    Unreadable,
    /// The call passed [`DocumentLimits::timeout`].
    #[error("reading the file took too long")]
    TimedOut,
    /// The text passed [`DocumentLimits::max_text_bytes`].
    #[error("the file's text is too long")]
    TooLarge,
    /// Too many reads are running; try again soon (retryable).
    #[error("too many files are being read")]
    Busy,
    /// No adapter reads this kind here.
    #[error("no reader for this kind of file")]
    Unavailable,
}

/// Turns a file's bytes into text. An adapter never panics out of `text`, never writes a file and keeps to its limits.
#[async_trait]
pub trait DocumentText: Send + Sync + 'static {
    /// The text of `bytes`, which are of `kind` (the caller checked that, see [`crate::files`]).
    async fn text(
        &self,
        kind: DocumentKind,
        bytes: Bytes,
        limits: &DocumentLimits,
    ) -> Result<DocumentTextOut, DocumentError>;
}

/// Reads the text kinds: a UTF-8 check, the cap. A PDF is [`DocumentError::Unavailable`] here.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlainText;

#[async_trait]
impl DocumentText for PlainText {
    async fn text(
        &self,
        kind: DocumentKind,
        bytes: Bytes,
        limits: &DocumentLimits,
    ) -> Result<DocumentTextOut, DocumentError> {
        match kind {
            DocumentKind::Pdf => Err(DocumentError::Unavailable),
            DocumentKind::PlainText
            | DocumentKind::Markdown
            | DocumentKind::Csv
            | DocumentKind::Json => {
                let text = std::str::from_utf8(&bytes).map_err(|_| DocumentError::Unreadable)?;
                // A byte order mark is not text.
                let text = text.strip_prefix('\u{feff}').unwrap_or(text);
                if text.len() > limits.max_text_bytes {
                    return Err(DocumentError::TooLarge);
                }
                Ok(DocumentTextOut::new(text.to_owned()))
            }
        }
    }
}

/// The default when no adapter is wired: every call is [`DocumentError::Unavailable`].
#[derive(Clone, Copy, Debug, Default)]
pub struct NoDocumentText;

#[async_trait]
impl DocumentText for NoDocumentText {
    async fn text(
        &self,
        _kind: DocumentKind,
        _bytes: Bytes,
        _limits: &DocumentLimits,
    ) -> Result<DocumentTextOut, DocumentError> {
        Err(DocumentError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_text_conformance;

    document_text_conformance!(
        plain_text_conforms,
        adapter = PlainText,
        kind = DocumentKind::PlainText,
        sample = Bytes::from_static("a line\nand é another".as_bytes()),
        expect = "a line\nand é another",
        blank = Bytes::from_static(b" \n\t"),
        hostile = Bytes::from_static(&[0xff, 0xfe, 0x00, 0xc3, 0x28]),
        timeout_probe = None,
    );

    #[tokio::test]
    async fn every_text_kind_reads_and_a_pdf_does_not() {
        let limits = DocumentLimits::default();
        for kind in DocumentKind::ALL {
            let got = PlainText
                .text(kind, Bytes::from_static(b"hello"), &limits)
                .await;
            match kind {
                DocumentKind::Pdf => assert_eq!(got, Err(DocumentError::Unavailable)),
                _ => assert_eq!(got.unwrap().text, "hello"),
            }
        }
    }

    #[tokio::test]
    async fn a_byte_order_mark_is_dropped() {
        let out = PlainText
            .text(
                DocumentKind::PlainText,
                Bytes::from_static("\u{feff}hi".as_bytes()),
                &DocumentLimits::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.text, "hi");
    }

    #[tokio::test]
    async fn the_cap_is_inclusive() {
        let limits = DocumentLimits {
            max_text_bytes: 4,
            ..DocumentLimits::default()
        };
        let at = PlainText
            .text(DocumentKind::Csv, Bytes::from_static(b"abcd"), &limits)
            .await;
        assert_eq!(at.unwrap().text, "abcd");
        let over = PlainText
            .text(DocumentKind::Csv, Bytes::from_static(b"abcde"), &limits)
            .await;
        assert_eq!(over, Err(DocumentError::TooLarge));
    }

    #[tokio::test]
    async fn the_default_text_cap_is_256_kib() {
        assert_eq!(DocumentLimits::default().max_text_bytes, 262_144);
        let big = Bytes::from(vec![b'a'; MAX_TEXT_BYTES + 1]);
        let got = PlainText
            .text(DocumentKind::PlainText, big, &DocumentLimits::default())
            .await;
        assert_eq!(got, Err(DocumentError::TooLarge));
    }

    #[tokio::test]
    async fn no_document_text_refuses_every_kind() {
        for kind in DocumentKind::ALL {
            let got = NoDocumentText
                .text(kind, Bytes::from_static(b"x"), &DocumentLimits::default())
                .await;
            assert_eq!(got, Err(DocumentError::Unavailable));
        }
    }

    #[test]
    fn media_types_round_trip() {
        for kind in DocumentKind::ALL {
            assert_eq!(DocumentKind::from_media_type(kind.media_type()), Some(kind));
        }
        assert_eq!(DocumentKind::from_media_type("image/png"), None);
    }
}
