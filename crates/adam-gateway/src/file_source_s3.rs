//! The S3 adapter of the `FileSource` port (ADR-AG-0009, amended by the owner's row 667).
//!
//! A client uploads each file once, under the person's account, to the bucket the orchestrator writes. A model call names
//! it by `file_id`. This adapter turns the id and the **caller** into an object key and reads it:
//!
//! - **The id** is `file-<thread uuid>-<sha256>`, matched whole and in lower case ([`FileId::parse`]). It names no account.
//! - **The key** is `<prefix><hex(sha256(account id))>/<thread>/<sha256>` (the prefix is `files/` by default). The account
//!   is the caller's ([`Caller::account_id`]), never anything in the request, so a request cannot name another account's
//!   object. Hashing the account keeps `.`, `..` and `/` out of the key, and the raw id out of the store's listings. The
//!   orchestrator builds the same key with the same two steps (its `PersonFileKey`); [`account_segment`] and
//!   [`FileId::parse`] have test vectors for that.
//! - **The read** is raw ([`S3Client::get_raw`]): no gzip is undone, and no more than [`MAX_FILE_BYTES`] is held.
//! - **The check**: the bytes must hash to the id's `sha256`. An object that does not is [`FileSourceError::Corrupt`] and
//!   is never returned.
//!
//! An absent object, an id that is not an id, and an object of another account are all [`FileSourceError::NotFound`]: an
//! account cannot tell them apart, and the store is only ever asked for the caller's own prefix. Nothing here logs an id,
//! a key, a name or bytes.

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};

use crate::file_source::{FileSource, FileSourceError, StoredFile};
use crate::files::MAX_FILE_BYTES;
use crate::identity::Caller;
use crate::s3::{S3Client, S3Error};

/// The default key prefix of a person's files in the bucket.
pub const DEFAULT_PREFIX: &str = "files/";

/// A file id, parsed whole. The only way to build one is [`FileId::parse`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileId {
    thread: String,
    sha256: String,
}

impl FileId {
    /// `file-<thread uuid>-<sha256>`: the thread as a lower-case hyphenated UUID, the hash as 64 lower-case hex digits,
    /// nothing before or after. `None` for anything else, so an id that is not one never reaches a store's key.
    #[must_use]
    pub fn parse(id: &str) -> Option<FileId> {
        let rest = id.strip_prefix("file-")?;
        // 36 (the UUID) + 1 (the hyphen) + 64 (the hash).
        if rest.len() != 36 + 1 + 64 || !rest.is_ascii() {
            return None;
        }
        let (thread, rest) = rest.split_at(36);
        let sha256 = rest.strip_prefix('-')?;
        let lower_hex = |text: &str| {
            text.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let groups: Vec<&str> = thread.split('-').collect();
        let shape_ok = groups.len() == 5
            && groups
                .iter()
                .zip([8, 4, 4, 4, 12])
                .all(|(group, len)| group.len() == len && lower_hex(group));
        (shape_ok && lower_hex(sha256)).then(|| FileId {
            thread: thread.to_owned(),
            sha256: sha256.to_owned(),
        })
    }

    /// The thread's UUID, as written in the id.
    #[must_use]
    pub fn thread(&self) -> &str {
        &self.thread
    }

    /// The content's SHA-256, as 64 lower-case hex digits.
    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

/// `hex(sha256(account id))`: the account's segment of a key.
#[must_use]
pub fn account_segment(account_id: &str) -> String {
    hex::encode(Sha256::digest(account_id.as_bytes()))
}

/// The key of a file of this account: `<prefix><account segment>/<thread>/<sha256>`. `prefix` is empty or ends in `/`.
#[must_use]
pub fn object_key(prefix: &str, account_id: &str, id: &FileId) -> String {
    format!(
        "{prefix}{}/{}/{}",
        account_segment(account_id),
        id.thread,
        id.sha256
    )
}

/// Reads a person's files from an S3-compatible store, with the gateway's read-only client (ADR-AG-0008).
#[derive(Debug)]
pub struct S3FileSource {
    client: S3Client,
    prefix: String,
}

impl S3FileSource {
    /// A source over `client`, reading below `prefix` (`files/` by default). A prefix that is not empty gets its closing `/`.
    #[must_use]
    pub fn new(client: S3Client, prefix: &str) -> Self {
        let mut prefix = prefix.trim_start_matches('/').to_owned();
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        S3FileSource { client, prefix }
    }
}

#[async_trait]
impl FileSource for S3FileSource {
    async fn fetch(
        &self,
        caller: &Caller,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<StoredFile, FileSourceError> {
        let id = FileId::parse(file_id).ok_or(FileSourceError::NotFound)?;
        let key = object_key(&self.prefix, &caller.account_id, &id);
        let object = self
            .client
            .get_raw(&key, max_bytes.min(MAX_FILE_BYTES))
            .await
            .map_err(|error| match error {
                S3Error::TooLarge => FileSourceError::TooLarge,
                S3Error::Transport | S3Error::Status(_) | S3Error::Malformed(_) => {
                    FileSourceError::Unavailable
                }
            })?
            .ok_or(FileSourceError::NotFound)?;
        if hex::encode(Sha256::digest(&object.bytes)) != id.sha256 {
            return Err(FileSourceError::Corrupt);
        }
        Ok(StoredFile {
            bytes: object.bytes,
            media_type: object.content_type.unwrap_or_default(),
            name: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREAD: &str = "0b9d7c1e-4f2a-4c8e-9a53-6e1f0d2b7a44";

    fn id_of(sha: &str) -> String {
        format!("file-{THREAD}-{sha}")
    }

    // The shared vectors (the orchestrator's `AccountSegment::of` must give the same): SHA-256 of "abc" is the FIPS 180
    // example, and of the empty string the usual one.
    #[test]
    fn the_account_segment_vectors() {
        assert_eq!(
            account_segment("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            account_segment(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn the_object_key_vector() {
        let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let id = FileId::parse(&id_of(sha)).unwrap();
        assert_eq!(id.thread(), THREAD);
        assert_eq!(id.sha256(), sha);
        assert_eq!(
            object_key(DEFAULT_PREFIX, "abc", &id),
            format!("files/{sha}/{THREAD}/{sha}")
        );
        assert_eq!(object_key("", "abc", &id), format!("{sha}/{THREAD}/{sha}"));
    }

    // An account that tries to climb out of its prefix gets a segment of 64 hex digits like any other.
    #[test]
    fn an_account_with_dots_cannot_shape_the_key() {
        let sha = "a".repeat(64);
        let id = FileId::parse(&id_of(&sha)).unwrap();
        for account in ["..", ".", "a/../b", "x:y@z"] {
            let key = object_key(DEFAULT_PREFIX, account, &id);
            let parts: Vec<&str> = key.split('/').collect();
            assert_eq!(parts.len(), 4, "{key}");
            assert_eq!(parts[1].len(), 64);
            assert!(parts[1].bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn an_id_is_matched_whole_and_in_lower_case() {
        let sha = "0123456789abcdef".repeat(4);
        assert!(FileId::parse(&id_of(&sha)).is_some());
        for bad in [
            String::new(),
            "file-".to_owned(),
            id_of(&sha[..63]),
            id_of(&format!("{sha}0")),
            id_of(&sha.to_uppercase()),
            id_of(&format!("{}g", &sha[..63])),
            format!("{}\n", id_of(&sha)),
            format!(" {}", id_of(&sha)),
            format!("{}/x", id_of(&sha)),
            format!("file-{}-{sha}", THREAD.to_uppercase()),
            format!("file-{}-{sha}", THREAD.replace('-', "")),
            format!("file-../{}-{sha}", &THREAD[3..]),
            format!("File-{THREAD}-{sha}"),
            format!("file_{THREAD}-{sha}"),
            // Not ASCII: a multi-byte character must not slip past a byte count.
            format!("file-{THREAD}-{}é", &sha[..62]),
        ] {
            assert_eq!(FileId::parse(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_prefix_gets_its_closing_slash() {
        let client = || {
            S3Client::new(crate::s3::S3Settings {
                endpoint: "http://127.0.0.1:1".into(),
                region: "us-east-1".into(),
                bucket: "b".into(),
                path_style: true,
                access_key_id: adam_service::config::file::SecretString::new("a"),
                secret_access_key: adam_service::config::file::SecretString::new("s"),
                timeout: std::time::Duration::from_secs(1),
            })
            .unwrap()
        };
        assert_eq!(S3FileSource::new(client(), "files").prefix, "files/");
        assert_eq!(S3FileSource::new(client(), "/files/").prefix, "files/");
        assert_eq!(S3FileSource::new(client(), "").prefix, "");
    }
}
