//! The response store (ADR-AG-0001, "The store"): where the gateway keeps the `Response` objects it answered, so a later
//! call can retrieve, delete or list the input items of one, and continue from one with `previous_response_id`.
//!
//! **Ownership.** Every key carries the account: `{prefix}{account_id}:{response_id}`, with the input items in a sibling key
//! `{prefix}{account_id}:{response_id}#input`. A response id is never trusted to select an account, so another account's id
//! finds nothing (the caller answers `404`, never `403`). A response id that holds a character a key could misread
//! ([`valid_response_id`]) is never looked up and never written.
//!
//! **Retention.** Every key lives `responses.retention` (default 30 days), the Redis TTL. The memory adapter keeps the same
//! rule, so a test sees the same behaviour.
//!
//! **What is stored.** The final `Response` object as the caller received it, the input items with their ids, the create's
//! `instructions`, the catalogue's model id, the provider's id and the provider's name for the model. Never a provider key, never a request header: nothing of
//! the request but those fields reaches the store, by construction ([`StoredResponse`] has no other field).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::redis_store::RedisStore;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// The default `responses.store.redis.keyPrefix`.
pub const DEFAULT_PREFIX: &str = "gw:responses:";

/// The default `responses.retention`: what OpenAI keeps a stored response for.
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The part of a key that tells the input items from the response.
const INPUT_SUFFIX: &str = "#input";

/// The sibling keys of a background response (ADR-AG-0001, decisions 7 and 8): its event log, its heartbeat and its
/// cancel flag. Every key of a response ends with one of [`ALL_SUFFIXES`] or with nothing.
const EVENTS_SUFFIX: &str = "#events";
const BEAT_SUFFIX: &str = "#beat";
const CANCEL_SUFFIX: &str = "#cancel";
const ALL_SUFFIXES: [&str; 4] = [INPUT_SUFFIX, EVENTS_SUFFIX, BEAT_SUFFIX, CANCEL_SUFFIX];

/// A number a background response keeps beside its object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    /// The last time the task running the response said it was alive, Unix milliseconds.
    Heartbeat,
    /// A cancel was asked for: any value.
    Cancel,
}

impl Marker {
    fn suffix(self) -> &'static str {
        match self {
            Self::Heartbeat => BEAT_SUFFIX,
            Self::Cancel => CANCEL_SUFFIX,
        }
    }
}

/// The store could not answer. Names no key and no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the response store did not answer")]
pub struct StoreError;

/// One stored response, without its input items (those have a key of their own).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredResponse {
    /// The `Response` object as the caller received it (output, usage, status, error).
    pub response: Value,
    /// The create's `instructions`. They are not carried over by `previous_response_id` (OpenAI's rule).
    pub instructions: Option<String>,
    /// The catalogue's model id.
    pub model: String,
    /// The provider's id.
    pub provider: String,
    /// The provider's name for the model: with `provider`, the upstream that served the response, which a call that
    /// continues it goes back to (ADR-AG-0006). Absent in a record written before the gateway kept it: such a call is routed as one
    /// that continues nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_model: Option<String>,
    /// The response was a `background: true` create, run by the gateway (ADR-AG-0001, decision 7). Its id is the
    /// gateway's own, so a later `previous_response_id` never passes it to the upstream as it is.
    #[serde(default)]
    pub background: bool,
    /// The create's `previous_response_id`: the response this one continues. An emulated continuation walks the chain
    /// through it, since each response keeps only its own input items. Absent for a response that continues none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
}

impl StoredResponse {
    /// The response's id, when the object has one.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.response.get("id").and_then(Value::as_str)
    }
}

/// The response store port.
#[async_trait]
pub trait ResponseStore: Send + Sync {
    /// Keep a response and its input items for `account`, for the retention. A response with the same id is replaced.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn put(
        &self,
        account: &str,
        id: &str,
        record: &StoredResponse,
        input_items: &[Value],
    ) -> Result<(), StoreError>;

    /// The response `id` of `account`. `None` for an unknown id and for another account's.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn get(&self, account: &str, id: &str) -> Result<Option<StoredResponse>, StoreError>;

    /// The input items of the response `id` of `account`. `None` when there is no such response.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn input_items(&self, account: &str, id: &str) -> Result<Option<Vec<Value>>, StoreError>;

    /// Delete the response `id` of `account` and its input items. Whether there was one.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn delete(&self, account: &str, id: &str) -> Result<bool, StoreError>;

    /// Add one event (the JSON of a Responses stream event) to the end of the event log of a background response.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn append_event(&self, account: &str, id: &str, data: &str) -> Result<(), StoreError>;

    /// Up to `limit` events of the log, from position `from` (0 is the first event written).
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn events(
        &self,
        account: &str,
        id: &str,
        from: usize,
        limit: usize,
    ) -> Result<Vec<String>, StoreError>;

    /// Set a [`Marker`] of the response.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn set_marker(
        &self,
        account: &str,
        id: &str,
        marker: Marker,
        value: u64,
    ) -> Result<(), StoreError>;

    /// A [`Marker`] of the response, `None` when it was never set.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn marker(
        &self,
        account: &str,
        id: &str,
        marker: Marker,
    ) -> Result<Option<u64>, StoreError>;

    /// Delete every key of `account`. How many keys went.
    ///
    /// # Errors
    /// [`StoreError`] when the store did not answer.
    async fn purge_account(&self, account: &str) -> Result<u64, StoreError>;
}

/// Whether `id` can be a response id: 1 to 128 of `A-Z a-z 0-9 _ -`. OpenAI's are `resp_` and hex, the gateway's own
/// `resp_` and a simple UUID. Anything else is never a key, so an id from a URL cannot reach another key.
#[must_use]
pub fn valid_response_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// An id for a response the gateway makes itself (a background one): `resp_` and a simple UUID.
#[must_use]
pub fn new_response_id() -> String {
    format!("resp_{}", uuid::Uuid::new_v4().simple())
}

/// An id for an input item that has none: `msg_` and a simple UUID.
#[must_use]
pub fn new_item_id() -> String {
    format!("msg_{}", uuid::Uuid::new_v4().simple())
}

/// The create's `input` as items: a string is one user message, an array is its items, and each item that is an object
/// without an `id` gets one.
#[must_use]
pub fn normalise_input(input: Option<&Value>) -> Vec<Value> {
    let mut items = match input {
        Some(Value::String(text)) => vec![json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
        })],
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    for item in &mut items {
        if let Value::Object(object) = item
            && object.get("id").is_none_or(Value::is_null)
        {
            object.insert("id".to_owned(), Value::String(new_item_id()));
        }
    }
    items
}

/// A key of a response: `{prefix}{account}:{id}`.
fn key(prefix: &str, account: &str, id: &str) -> String {
    format!("{prefix}{account}:{id}")
}

/// A key of a response's input items.
fn input_key(prefix: &str, account: &str, id: &str) -> String {
    format!("{}{INPUT_SUFFIX}", key(prefix, account, id))
}

/// Whether `rest` (a key without `{prefix}{account}:`) is one of this account's own keys: a response of theirs, or one of theirs
/// in a shared project (`project:{uuid}:{id}`, [`crate::identity::Caller::scope`]). Another account whose id
/// starts with this one and a colon (`a` and `a:b`) leaves a `:` in the rest, so it is not matched.
fn is_own(rest: &str) -> bool {
    let id = ALL_SUFFIXES
        .iter()
        .find_map(|suffix| rest.strip_suffix(suffix))
        .unwrap_or(rest);
    let in_project = id
        .strip_prefix(crate::identity::PROJECT_SCOPE)
        .and_then(|rest| rest.split_once(':'))
        .filter(|(project, _)| crate::project::pledge::is_uuid(project));
    valid_response_id(in_project.map_or(id, |(_, id)| id))
}

/// A key of one of a response's sibling values (`suffix` is one of [`ALL_SUFFIXES`]).
fn sibling_key(prefix: &str, account: &str, id: &str, suffix: &str) -> String {
    format!("{}{suffix}", key(prefix, account, id))
}

fn encode_marker(value: u64) -> Vec<u8> {
    value.to_string().into_bytes()
}

fn decode_marker(bytes: &[u8]) -> Option<u64> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

// ---- memory ----

/// What the memory adapter holds for one key.
struct Held {
    until: Instant,
    bytes: Vec<u8>,
}

/// The memory adapter: tests and a single local process. A restart loses everything, and the replicas of a deployment do not
/// share it (`responses.store.memory`). It keeps the keys and the retention of the Redis adapter.
pub struct MemoryResponseStore {
    prefix: String,
    retention: Duration,
    held: Mutex<HashMap<String, Held>>,
    /// The event logs, by key.
    logs: Mutex<HashMap<String, (Instant, Vec<String>)>>,
}

impl MemoryResponseStore {
    /// An empty store whose entries live `retention`.
    #[must_use]
    pub fn new(retention: Duration) -> Self {
        Self {
            prefix: DEFAULT_PREFIX.to_owned(),
            retention,
            held: Mutex::new(HashMap::new()),
            logs: Mutex::new(HashMap::new()),
        }
    }

    /// The keys held now, sorted (a test's view of what was written).
    pub async fn keys(&self) -> Vec<String> {
        let now = Instant::now();
        let mut keys: Vec<String> = self
            .held
            .lock()
            .await
            .iter()
            .filter(|(_, held)| held.until > now)
            .map(|(key, _)| key.clone())
            .collect();
        keys.extend(
            self.logs
                .lock()
                .await
                .iter()
                .filter(|(_, (until, _))| *until > now)
                .map(|(key, _)| key.clone()),
        );
        keys.sort_unstable();
        keys
    }

    async fn set(&self, key: String, bytes: Vec<u8>) {
        self.held.lock().await.insert(
            key,
            Held {
                until: Instant::now() + self.retention,
                bytes,
            },
        );
    }

    async fn read(&self, key: &str) -> Option<Vec<u8>> {
        let mut held = self.held.lock().await;
        match held.get(key) {
            Some(entry) if entry.until > Instant::now() => Some(entry.bytes.clone()),
            Some(_) => {
                held.remove(key);
                None
            }
            None => None,
        }
    }
}

#[async_trait]
impl ResponseStore for MemoryResponseStore {
    async fn put(
        &self,
        account: &str,
        id: &str,
        record: &StoredResponse,
        input_items: &[Value],
    ) -> Result<(), StoreError> {
        let main = serde_json::to_vec(record).map_err(|_| StoreError)?;
        let items = serde_json::to_vec(input_items).map_err(|_| StoreError)?;
        self.set(input_key(&self.prefix, account, id), items).await;
        self.set(key(&self.prefix, account, id), main).await;
        Ok(())
    }

    async fn get(&self, account: &str, id: &str) -> Result<Option<StoredResponse>, StoreError> {
        match self.read(&key(&self.prefix, account, id)).await {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| StoreError),
            None => Ok(None),
        }
    }

    async fn input_items(&self, account: &str, id: &str) -> Result<Option<Vec<Value>>, StoreError> {
        if self.read(&key(&self.prefix, account, id)).await.is_none() {
            return Ok(None);
        }
        match self.read(&input_key(&self.prefix, account, id)).await {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| StoreError),
            None => Ok(Some(Vec::new())),
        }
    }

    async fn delete(&self, account: &str, id: &str) -> Result<bool, StoreError> {
        let mut held = self.held.lock().await;
        let now = Instant::now();
        let existed = held
            .remove(&key(&self.prefix, account, id))
            .is_some_and(|entry| entry.until > now);
        for suffix in ALL_SUFFIXES {
            held.remove(&sibling_key(&self.prefix, account, id, suffix));
        }
        drop(held);
        self.logs
            .lock()
            .await
            .remove(&sibling_key(&self.prefix, account, id, EVENTS_SUFFIX));
        Ok(existed)
    }

    async fn append_event(&self, account: &str, id: &str, data: &str) -> Result<(), StoreError> {
        let log_key = sibling_key(&self.prefix, account, id, EVENTS_SUFFIX);
        let mut logs = self.logs.lock().await;
        let entry = logs
            .entry(log_key)
            .or_insert_with(|| (Instant::now(), Vec::new()));
        entry.0 = Instant::now() + self.retention;
        entry.1.push(data.to_owned());
        Ok(())
    }

    async fn events(
        &self,
        account: &str,
        id: &str,
        from: usize,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let log_key = sibling_key(&self.prefix, account, id, EVENTS_SUFFIX);
        let logs = self.logs.lock().await;
        Ok(match logs.get(&log_key) {
            Some((until, events)) if *until > Instant::now() => {
                events.iter().skip(from).take(limit).cloned().collect()
            }
            _ => Vec::new(),
        })
    }

    async fn set_marker(
        &self,
        account: &str,
        id: &str,
        marker: Marker,
        value: u64,
    ) -> Result<(), StoreError> {
        self.set(
            sibling_key(&self.prefix, account, id, marker.suffix()),
            encode_marker(value),
        )
        .await;
        Ok(())
    }

    async fn marker(
        &self,
        account: &str,
        id: &str,
        marker: Marker,
    ) -> Result<Option<u64>, StoreError> {
        Ok(self
            .read(&sibling_key(&self.prefix, account, id, marker.suffix()))
            .await
            .and_then(|bytes| decode_marker(&bytes)))
    }

    async fn purge_account(&self, account: &str) -> Result<u64, StoreError> {
        let own = format!("{}{account}:", self.prefix);
        let mut held = self.held.lock().await;
        let before = held.len();
        held.retain(|k, _| !k.strip_prefix(&own).is_some_and(is_own));
        let mut removed = before - held.len();
        drop(held);
        let mut logs = self.logs.lock().await;
        let before = logs.len();
        logs.retain(|k, _| !k.strip_prefix(&own).is_some_and(is_own));
        removed += before - logs.len();
        Ok(u64::try_from(removed).unwrap_or(u64::MAX))
    }
}

// ---- Redis ----

/// The Redis adapter: one `SET … EX` per key, so every key of a response ends with the retention. It uses the client the
/// limits and the signed-agent path use (`adam-request-verify`), for one node or a cluster.
pub struct RedisResponseStore {
    redis: RedisStore,
    prefix: String,
    ttl_secs: u64,
}

impl RedisResponseStore {
    /// A store over `redis`, keys under `prefix`, each living `retention`.
    #[must_use]
    pub fn new(redis: RedisStore, prefix: String, retention: Duration) -> Self {
        Self {
            redis,
            prefix,
            ttl_secs: retention.as_secs().max(1),
        }
    }

    /// The key of a response.
    #[must_use]
    pub fn key(&self, account: &str, id: &str) -> String {
        key(&self.prefix, account, id)
    }

    /// The key of a response's input items.
    #[must_use]
    pub fn input_key(&self, account: &str, id: &str) -> String {
        input_key(&self.prefix, account, id)
    }

    /// Seconds left on a key (a test reads the retention back with it).
    ///
    /// # Errors
    /// [`StoreError`] when Redis did not answer.
    pub async fn ttl(&self, key: &str) -> Result<i64, StoreError> {
        self.redis.ttl(key).await.map_err(|_| StoreError)
    }
}

#[async_trait]
impl ResponseStore for RedisResponseStore {
    async fn put(
        &self,
        account: &str,
        id: &str,
        record: &StoredResponse,
        input_items: &[Value],
    ) -> Result<(), StoreError> {
        let main = serde_json::to_vec(record).map_err(|_| StoreError)?;
        let items = serde_json::to_vec(input_items).map_err(|_| StoreError)?;
        // The items first: a response that can be read has its items.
        self.redis
            .set_ex(&self.input_key(account, id), &items, self.ttl_secs)
            .await
            .map_err(|_| StoreError)?;
        self.redis
            .set_ex(&self.key(account, id), &main, self.ttl_secs)
            .await
            .map_err(|_| StoreError)
    }

    async fn get(&self, account: &str, id: &str) -> Result<Option<StoredResponse>, StoreError> {
        match self
            .redis
            .get_bytes(&self.key(account, id))
            .await
            .map_err(|_| StoreError)?
        {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| StoreError),
            None => Ok(None),
        }
    }

    async fn input_items(&self, account: &str, id: &str) -> Result<Option<Vec<Value>>, StoreError> {
        let exists = self
            .redis
            .get_bytes(&self.key(account, id))
            .await
            .map_err(|_| StoreError)?
            .is_some();
        if !exists {
            return Ok(None);
        }
        match self
            .redis
            .get_bytes(&self.input_key(account, id))
            .await
            .map_err(|_| StoreError)?
        {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| StoreError),
            None => Ok(Some(Vec::new())),
        }
    }

    async fn delete(&self, account: &str, id: &str) -> Result<bool, StoreError> {
        let existed = self
            .redis
            .delete(&self.key(account, id))
            .await
            .map_err(|_| StoreError)?;
        for suffix in ALL_SUFFIXES {
            self.redis
                .delete(&sibling_key(&self.prefix, account, id, suffix))
                .await
                .map_err(|_| StoreError)?;
        }
        Ok(existed)
    }

    async fn append_event(&self, account: &str, id: &str, data: &str) -> Result<(), StoreError> {
        self.redis
            .push_ex(
                &sibling_key(&self.prefix, account, id, EVENTS_SUFFIX),
                data.as_bytes(),
                self.ttl_secs,
            )
            .await
            .map_err(|_| StoreError)
    }

    async fn events(
        &self,
        account: &str,
        id: &str,
        from: usize,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let found = self
            .redis
            .range(
                &sibling_key(&self.prefix, account, id, EVENTS_SUFFIX),
                from,
                limit,
            )
            .await
            .map_err(|_| StoreError)?;
        Ok(found
            .into_iter()
            .filter_map(|bytes| String::from_utf8(bytes).ok())
            .collect())
    }

    async fn set_marker(
        &self,
        account: &str,
        id: &str,
        marker: Marker,
        value: u64,
    ) -> Result<(), StoreError> {
        self.redis
            .set_ex(
                &sibling_key(&self.prefix, account, id, marker.suffix()),
                &encode_marker(value),
                self.ttl_secs,
            )
            .await
            .map_err(|_| StoreError)
    }

    async fn marker(
        &self,
        account: &str,
        id: &str,
        marker: Marker,
    ) -> Result<Option<u64>, StoreError> {
        Ok(self
            .redis
            .get_bytes(&sibling_key(&self.prefix, account, id, marker.suffix()))
            .await
            .map_err(|_| StoreError)?
            .and_then(|bytes| decode_marker(&bytes)))
    }

    async fn purge_account(&self, account: &str) -> Result<u64, StoreError> {
        // Account ids hold no glob character (`identity.rs`), and neither does a prefix (`valid_key_prefix`).
        let own = format!("{}{account}:", self.prefix);
        let found = self
            .redis
            .scan_keys(&format!("{own}*"))
            .await
            .map_err(|_| StoreError)?;
        let mut removed = 0_u64;
        for found_key in found {
            if found_key.strip_prefix(&own).is_some_and(is_own)
                && self
                    .redis
                    .delete(&found_key)
                    .await
                    .map_err(|_| StoreError)?
            {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_a_word_and_never_a_key_part() {
        assert!(valid_response_id("resp_0a1B-2"));
        for bad in ["", "a:b", "a#input", "a*", "../x", "a b", &"x".repeat(129)] {
            assert!(!valid_response_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_string_input_is_one_user_message_and_every_item_has_an_id() {
        let items = normalise_input(Some(&json!("hi")));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["content"][0]["text"], "hi");
        assert!(items[0]["id"].as_str().unwrap_or("").starts_with("msg_"));
        let items = normalise_input(Some(&json!([
            {"role": "user", "content": "a"},
            {"id": "keep", "type": "message", "role": "user", "content": "b"},
        ])));
        assert!(items[0]["id"].as_str().unwrap_or("").starts_with("msg_"));
        assert_eq!(items[1]["id"], "keep");
        assert!(normalise_input(None).is_empty());
    }

    #[test]
    fn a_record_keeps_its_upstream_and_an_older_one_still_reads() {
        // An older record names the provider only: it reads, without a provider model (ADR-AG-0006).
        let old = json!({"response": {"id": "resp_1"}, "instructions": null, "model": "m", "provider": "p"});
        let record: StoredResponse = serde_json::from_value(old).expect("an older record reads");
        assert_eq!(record.provider, "p");
        assert_eq!(record.provider_model, None);
        // A new record keeps both, and an older reader that does not know the field ignores it (no unknown-field refusal).
        let new = StoredResponse {
            provider_model: Some("p-model".to_owned()),
            ..record
        };
        let written = serde_json::to_value(&new).expect("a record writes");
        assert_eq!(written["provider_model"], "p-model");
        assert_eq!(
            serde_json::from_value::<StoredResponse>(written).expect("reads back"),
            new
        );
    }

    #[test]
    fn a_key_of_another_account_that_starts_the_same_is_not_ours() {
        assert!(is_own("resp_1"));
        assert!(is_own("resp_1#input"));
        assert!(!is_own("b:resp_1"));
        assert!(!is_own("b:resp_1#input"));
    }
}
