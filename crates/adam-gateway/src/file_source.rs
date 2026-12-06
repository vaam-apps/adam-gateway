//! The `FileSource` port (ADR-AG-0009, amended by the owner's row 667): a file id in, the file's bytes and media type
//! out, for the caller's account only.
//!
//! A client uploads a file once, under the person's account, and a call then names it by `file_id`. The gateway reads
//! it through this port and inlines the bytes only toward the upstream. The port is the ownership check: an id the
//! account does not own is [`FileSourceError::NotFound`], the same answer as an id that does not exist, so a caller
//! cannot tell the two apart and no adapter ever returns another account's bytes. The S3 adapter and the wiring into
//! requests come later; here are the trait, the refusing default ([`NoFileSource`]) and the fake in the testkit
//! ([`crate::testkit::FakeFileSource`], with the `file_source_conformance!` macro every adapter runs).

use async_trait::async_trait;
use bytes::Bytes;

use crate::identity::Caller;

/// A file read from the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFile {
    /// The bytes, at most the `max_bytes` the call allowed.
    pub bytes: Bytes,
    /// The media type the upload recorded. It is only a claim: [`crate::files`] reads the type from the bytes.
    pub media_type: String,
    /// The name the upload recorded, if any.
    pub name: Option<String>,
}

/// Why an id gave no file. None carries the id, a name or bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FileSourceError {
    /// No such file for this account: absent, or owned by another account. The two are not told apart.
    #[error("no such file")]
    NotFound,
    /// The file is over `max_bytes`. An adapter refuses before it reads the object.
    #[error("the file is too large")]
    TooLarge,
    /// The object's bytes do not hash to the id: it is never returned.
    #[error("the stored file does not match its id")]
    Corrupt,
    /// The store could not be read (it did not answer, or refused the gateway's key).
    #[error("the file store is unavailable")]
    Unavailable,
    /// No store is wired ([`NoFileSource`]): this gateway reads no file by id.
    #[error("no file store is configured")]
    NotWired,
}

/// Resolves a file id to bytes, for the caller's account.
#[async_trait]
pub trait FileSource: Send + Sync + 'static {
    /// The file `file_id` of `caller`'s account. An id of another account is [`FileSourceError::NotFound`]; a file over
    /// `max_bytes` is [`FileSourceError::TooLarge`], refused before its bytes are read.
    async fn fetch(
        &self,
        caller: &Caller,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<StoredFile, FileSourceError>;
}

/// The default when no store is wired: every call is [`FileSourceError::NotWired`].
#[derive(Clone, Copy, Debug, Default)]
pub struct NoFileSource;

#[async_trait]
impl FileSource for NoFileSource {
    async fn fetch(
        &self,
        _caller: &Caller,
        _file_id: &str,
        _max_bytes: usize,
    ) -> Result<StoredFile, FileSourceError> {
        Err(FileSourceError::NotWired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_source_conformance;
    use crate::testkit::FakeFileSource;

    fn fake() -> FakeFileSource {
        let file = StoredFile {
            bytes: Bytes::from_static(b"hello"),
            media_type: "text/plain".into(),
            name: Some("a.txt".into()),
        };
        FakeFileSource::new(vec![("acct-a", "file-1", file)])
    }

    file_source_conformance!(
        fake_file_source_conforms,
        source = fake(),
        owner = "acct-a",
        id = "file-1",
        other = "acct-b",
        missing = "file-9",
        bytes = b"hello",
    );

    #[tokio::test]
    async fn the_fake_records_who_asked_for_what() {
        let source = fake();
        let _ = source
            .fetch(&crate::testkit::caller("acct-b"), "file-1", 9)
            .await;
        assert_eq!(
            source.asked().await,
            vec![("acct-b".to_owned(), "file-1".to_owned())]
        );
    }

    #[tokio::test]
    async fn no_file_source_refuses_every_call() {
        let caller = crate::testkit::caller("acct-1");
        assert_eq!(
            NoFileSource.fetch(&caller, "file-1", 10).await,
            Err(FileSourceError::NotWired)
        );
    }
}
