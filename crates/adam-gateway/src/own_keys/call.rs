//! A call on a person's own model (ADR 0137, amendment 2: "what a run sees" and "the daily cap").
//!
//! [`OwnCalls`] is what the call path asks, in this order, for a name that [`super::catalogue::OwnKeyCatalogue`] found:
//!
//! 1. the entry of the key again, by person, so a `forget` that came after the lookup wins;
//! 2. the daily cap: at or over it, the call is refused **before** the key is read and before the provider is asked. A cap or
//!    a counter that cannot be read refuses the call (`503 own_key_unavailable`); it never means "no cap";
//! 3. the key, from the cache or the vault by id and version;
//! 4. a provider adapter for that key, built for this call at the provider's fixed host.
//!
//! It never falls back: every failure is an error of the call, and none leads to a platform key or a platform model. The key is
//! only ever in the [`OwnKey`] and in the adapter of the one call; it is in no log, span, error or answer.
//!
//! What a call used is counted in [`OwnMeter`] by [`OwnCall::settle`]: the provider's reported total, else the estimate
//! ([`estimate_tokens`]). Every write of the meter is one atomic step that does nothing when the person no longer holds the key,
//! so a call that ends after a `forget` brings nothing back and never overwrites a cap.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::Value;
use tokio::sync::Mutex;

use super::directory::{KeyState, MemoryDirectory, OwnKeyDirectory, StoreError};
use super::provider::OwnProvider;
use super::secret::OwnKey;
use super::service::OwnKeys;
use crate::catalogue::ModelEntry;
use crate::error::GatewayError;
use crate::provider::{ModelProvider, OpenAiCompatible};
use crate::provider_anthropic::AnthropicMessages;
use crate::provider_chat::ChatUpstream;
use crate::provider_deepinfra::DeepInfra;
use crate::provider_fireworks::Fireworks;
use crate::provider_mistral::Mistral;
use crate::provider_openrouter::OpenRouter;
use crate::provider_together::Together;
use crate::wire::Wire;

/// How long a call waits for each piece of the provider's answer.
pub const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// The provider's name as a person reads it, for the one sentence of the cap.
#[must_use]
pub const fn display_name(provider: OwnProvider) -> &'static str {
    match provider {
        OwnProvider::Openai => "OpenAI",
        OwnProvider::Anthropic => "Anthropic",
        OwnProvider::Deepinfra => "DeepInfra",
        OwnProvider::Openrouter => "OpenRouter",
        OwnProvider::Fireworks => "Fireworks",
        OwnProvider::Together => "Together",
        OwnProvider::Mistral => "Mistral",
    }
}

/// The counters and the use of a person's keys, as the call path writes them. Each write is one atomic step.
#[async_trait]
pub trait OwnMeter: Send + Sync {
    /// The tokens counted today on one key.
    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError>;

    /// Add `tokens` to the day's counter and to the month's meter of the model `name`, and move "last used" forward to `at`
    /// (unix seconds), all or nothing, and only when the person still holds a key for the provider. `false` when not: nothing
    /// was written, so a call that ends after a `forget` brings no counter back.
    async fn record_use(
        &self,
        person: &str,
        provider: OwnProvider,
        use_of: &Use<'_>,
    ) -> Result<bool, StoreError>;

    /// Mark the key refused, only when the version that serves is still `version`: a 401 to an old version never refuses a
    /// newer one. `true` when it did.
    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<bool, StoreError>;
}

/// What one call used.
#[derive(Clone, Copy, Debug)]
pub struct Use<'a> {
    /// The chat name of the model.
    pub name: &'a str,
    /// `YYYYMMDD` of the day the call began.
    pub day: &'a str,
    /// `YYYY-MM` of that day.
    pub month: &'a str,
    /// The tokens counted.
    pub tokens: u64,
    /// When, unix seconds.
    pub at: i64,
}

/// The meter over a directory that is in memory: for the tests and for a one-replica development deployment. One lock makes
/// each write one step against the other writes of this meter.
pub struct MemoryMeter {
    dir: Arc<MemoryDirectory>,
    lock: Mutex<()>,
}

impl MemoryMeter {
    /// The meter of `dir`.
    #[must_use]
    pub fn new(dir: Arc<MemoryDirectory>) -> Self {
        Self {
            dir,
            lock: Mutex::new(()),
        }
    }
}

#[async_trait]
impl OwnMeter for MemoryMeter {
    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError> {
        self.dir.day_tokens(person, provider, day).await
    }

    async fn record_use(
        &self,
        person: &str,
        provider: OwnProvider,
        u: &Use<'_>,
    ) -> Result<bool, StoreError> {
        let _step = self.lock.lock().await;
        if self.dir.get(person, provider).await?.is_none() {
            return Ok(false);
        }
        self.dir
            .add_tokens(person, provider, u.name, u.day, u.month, u.tokens)
            .await?;
        self.dir.touch(person, provider, u.at).await?;
        Ok(true)
    }

    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<bool, StoreError> {
        let _step = self.lock.lock().await;
        match self.dir.get(person, provider).await? {
            Some(entry) if entry.version == version => {
                self.dir
                    .set_state(person, provider, KeyState::Refused)
                    .await
            }
            _ => Ok(false),
        }
    }
}

/// The meter in the gateway's Redis, over the keys of [`super::directory::RedisDirectory`] (same prefix). Each write is one
/// script, so Redis runs it whole: it cannot interleave with a `forget`, a check or a cap change.
pub struct RedisMeter {
    store: Arc<crate::redis_store::RedisStore>,
    prefix: String,
    record: redis::Script,
    refuse: redis::Script,
}

/// KEYS: the entry, the day's counter, the month's hash, the set of months. ARGV: tokens, name, month, at.
///
/// "Last used" is patched in the entry's JSON text, not decoded and encoded again: the entry's other members (the models, the cap,
/// the state) are never rewritten, so this cannot change them.
const RECORD: &str = r#"
local entry = redis.call('GET', KEYS[1])
if not entry then return 0 end
redis.call('INCRBY', KEYS[2], ARGV[1])
redis.call('EXPIRE', KEYS[2], 172800)
redis.call('HINCRBY', KEYS[3], ARGV[2], ARGV[1])
redis.call('SADD', KEYS[4], ARGV[3])
local at = tonumber(ARGV[4])
local old = string.match(entry, '"last_used_at":(%d+)')
if (not old) or tonumber(old) < at then
  local patched, n = string.gsub(entry, '"last_used_at":null', '"last_used_at":' .. ARGV[4], 1)
  if n == 0 then
    patched, n = string.gsub(entry, '"last_used_at":%d+', '"last_used_at":' .. ARGV[4], 1)
  end
  if n == 1 then redis.call('SET', KEYS[1], patched) end
end
return 1
"#;

/// KEYS: the entry. ARGV: version.
const REFUSE: &str = r#"
local entry = redis.call('GET', KEYS[1])
if not entry then return 0 end
local version = string.match(entry, '"version":(%d+)')
if version ~= ARGV[1] then return 0 end
local patched, n = string.gsub(entry, '"state":"ready"', '"state":"refused"', 1)
if n == 1 then redis.call('SET', KEYS[1], patched) end
return 1
"#;

impl RedisMeter {
    /// The meter over `store`, its keys under `prefix` (the prefix of the directory).
    #[must_use]
    pub fn new(store: Arc<crate::redis_store::RedisStore>, prefix: &str) -> Self {
        Self {
            store,
            prefix: prefix.to_owned(),
            record: redis::Script::new(RECORD),
            refuse: redis::Script::new(REFUSE),
        }
    }

    fn entry_key(&self, person: &str, provider: OwnProvider) -> String {
        format!("{}own:{{{person}}}:k:{}", self.prefix, provider.id())
    }

    fn day_key(&self, person: &str, provider: OwnProvider, day: &str) -> String {
        format!("{}own:{{{person}}}:d:{}:{day}", self.prefix, provider.id())
    }
}

#[async_trait]
impl OwnMeter for RedisMeter {
    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError> {
        let mut get = redis::cmd("GET");
        get.arg(self.day_key(person, provider, day));
        let value: Option<u64> = self.store.command(&get).await.map_err(|_| StoreError)?;
        Ok(value.unwrap_or(0))
    }

    async fn record_use(
        &self,
        person: &str,
        provider: OwnProvider,
        u: &Use<'_>,
    ) -> Result<bool, StoreError> {
        let mut call = self.record.prepare_invoke();
        call.key(self.entry_key(person, provider))
            .key(self.day_key(person, provider, u.day))
            .key(format!("{}own:{{{person}}}:m:{}", self.prefix, u.month))
            .key(format!("{}own:{{{person}}}:ms", self.prefix))
            .arg(u.tokens)
            .arg(u.name)
            .arg(u.month)
            .arg(u.at);
        let done: i64 = self.store.run_script(&call).await.map_err(|_| StoreError)?;
        Ok(done == 1)
    }

    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<bool, StoreError> {
        let mut call = self.refuse.prepare_invoke();
        call.key(self.entry_key(person, provider)).arg(version);
        let done: i64 = self.store.run_script(&call).await.map_err(|_| StoreError)?;
        Ok(done == 1)
    }
}

/// The clock of the calls: the day and the month of a cap and a meter.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The calls on a person's own models.
pub struct OwnCalls {
    keys: Arc<OwnKeys>,
    meter: Arc<dyn OwnMeter>,
    bases: HashMap<OwnProvider, String>,
    clock: Clock,
    read_timeout: Duration,
}

impl std::fmt::Debug for OwnCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnCalls")
    }
}

/// The path under a provider's host where its API lives: the list path without its `/models`.
fn api_prefix(provider: OwnProvider) -> &'static str {
    provider
        .list_path()
        .strip_suffix("/models")
        .unwrap_or_default()
}

impl OwnCalls {
    /// The calls of a deployment: each provider's fixed host ([`OwnProvider::host`]), nothing else.
    #[must_use]
    pub fn fixed(keys: Arc<OwnKeys>, meter: Arc<dyn OwnMeter>) -> Self {
        Self {
            keys,
            meter,
            bases: OwnProvider::ALL
                .into_iter()
                .map(|p| (p, p.host().to_owned()))
                .collect(),
            clock: Arc::new(Utc::now),
            read_timeout: READ_TIMEOUT,
        }
    }

    /// Calls that go to local stub servers, for tests. No configuration key and no request reaches it: a deployment builds
    /// [`Self::fixed`].
    #[must_use]
    pub fn for_stub_servers_only(
        keys: Arc<OwnKeys>,
        meter: Arc<dyn OwnMeter>,
        bases: HashMap<OwnProvider, String>,
        read_timeout: Duration,
    ) -> Self {
        Self {
            keys,
            meter,
            bases,
            clock: Arc::new(Utc::now),
            read_timeout,
        }
    }

    /// The same calls under another clock (a test moves the day).
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The keys these calls read.
    #[must_use]
    pub fn keys(&self) -> &Arc<OwnKeys> {
        &self.keys
    }

    /// The model `entry`, found by the catalogue for `person`, ready to be called: every check of a call, in order, and the
    /// adapter that carries the key to the provider's fixed host.
    ///
    /// # Errors
    /// [`GatewayError::ModelNotFound`] when the person no longer holds the model (a `forget` came after the lookup),
    /// [`GatewayError::OwnKeyCapReached`], [`GatewayError::OwnKeyUnavailable`] for a store or a vault that did not answer.
    pub async fn admit(
        &self,
        person: &str,
        entry: &ModelEntry,
        request: &Value,
    ) -> Result<Admission, GatewayError> {
        let not_found = || GatewayError::ModelNotFound(entry.id.clone());
        let unavailable = |_| GatewayError::OwnKeyUnavailable;
        let resolved = self
            .keys
            .resolve(person, &entry.id)
            .await
            .map_err(unavailable)?
            .ok_or_else(not_found)?;
        let provider = resolved.provider;
        let now = (self.clock)();
        let day = now.format("%Y%m%d").to_string();
        // The cap first: a call at or over it never reads the key and never reaches the provider.
        if let Some(cap) = resolved.entry.cap {
            let used = self
                .meter
                .day_tokens(person, provider, &day)
                .await
                .map_err(unavailable)?;
            if used >= cap {
                return Err(cap_reached(provider, now));
            }
        }
        let key = self
            .keys
            .key_for(person, provider, &resolved.entry)
            .await
            .map_err(|_| GatewayError::OwnKeyUnavailable)?;
        let adapter = self
            .adapter(provider, &key)
            .map_err(|()| GatewayError::OwnKeyUnavailable)?;
        Ok(Admission {
            provider: adapter,
            call: OwnCall {
                meter: Arc::clone(&self.meter),
                keys: Arc::clone(&self.keys),
                person: person.to_owned(),
                provider,
                version: resolved.entry.version,
                name: entry.id.clone(),
                day,
                month: now.format("%Y-%m").to_string(),
                estimate: estimate_tokens(request),
                clock: Arc::clone(&self.clock),
            },
        })
    }

    /// The adapter of one call: the provider's fixed host, this key, no redirect. The adapter is the call's alone and is
    /// dropped with it.
    fn adapter(&self, provider: OwnProvider, key: &OwnKey) -> Result<Arc<dyn ModelProvider>, ()> {
        let host = self.bases.get(&provider).ok_or(())?;
        let base = format!("{}{}", host.trim_end_matches('/'), api_prefix(provider));
        let id = format!("{}{}", super::catalogue::PROVIDER_PREFIX, provider.id());
        let wires = vec![Wire::Responses];
        let secret = Some(key.expose().to_owned());
        let name = provider.id().to_owned();
        let timeout = self.read_timeout;
        let built: Result<Arc<dyn ModelProvider>, reqwest::Error> = match provider {
            OwnProvider::Openai => OpenAiCompatible::new(id, &base, wires, secret, name, timeout)
                // The gateway keeps the conversation itself: nothing of it is asked of the provider afterwards.
                .map(|p| Arc::new(p.with_keeps_responses(false)) as Arc<dyn ModelProvider>),
            OwnProvider::Anthropic => AnthropicMessages::new(
                id,
                &base,
                wires,
                secret,
                name,
                timeout,
                crate::anthropic::AnthropicSettings {
                    version: "2023-06-01".to_owned(),
                    ..crate::anthropic::AnthropicSettings::default()
                },
            )
            .map(|p| Arc::new(p) as Arc<dyn ModelProvider>),
            OwnProvider::Deepinfra => {
                ChatUpstream::with_adapter(id, &base, wires, secret, name, timeout, DeepInfra)
                    .map(|p| Arc::new(p) as Arc<dyn ModelProvider>)
            }
            OwnProvider::Openrouter => {
                ChatUpstream::with_adapter(id, &base, wires, secret, name, timeout, OpenRouter)
                    .map(|p| Arc::new(p) as Arc<dyn ModelProvider>)
            }
            OwnProvider::Fireworks => {
                ChatUpstream::with_adapter(id, &base, wires, secret, name, timeout, Fireworks)
                    .map(|p| Arc::new(p) as Arc<dyn ModelProvider>)
            }
            OwnProvider::Together => {
                ChatUpstream::with_adapter(id, &base, wires, secret, name, timeout, Together)
                    .map(|p| Arc::new(p) as Arc<dyn ModelProvider>)
            }
            OwnProvider::Mistral => {
                ChatUpstream::with_adapter(id, &base, wires, secret, name, timeout, Mistral)
                    .map(|p| Arc::new(p) as Arc<dyn ModelProvider>)
            }
        };
        built.map_err(|_| ())
    }
}

/// The refusal of a call at or over the cap, with the next 00:00:00 UTC.
fn cap_reached(provider: OwnProvider, now: DateTime<Utc>) -> GatewayError {
    let reset = (now.date_naive() + ChronoDuration::days(1))
        .and_hms_opt(0, 0, 0)
        .map_or(now, |t| t.and_utc());
    GatewayError::OwnKeyCapReached {
        provider: provider.id(),
        name: display_name(provider),
        resets_at: reset.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        retry_after: u64::try_from((reset - now).num_seconds().max(1)).unwrap_or(1),
    }
}

/// A call that passed every check.
pub struct Admission {
    /// The adapter that carries this call's key to the provider.
    pub provider: Arc<dyn ModelProvider>,
    /// What to do when the call ends.
    pub call: OwnCall,
}

/// What a call on an own model must do when it ends: count what it used, or mark its key refused.
pub struct OwnCall {
    meter: Arc<dyn OwnMeter>,
    keys: Arc<OwnKeys>,
    person: String,
    provider: OwnProvider,
    version: u64,
    name: String,
    day: String,
    month: String,
    estimate: u64,
    clock: Clock,
}

impl std::fmt::Debug for OwnCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnCall")
    }
}

impl OwnCall {
    /// The tokens a call without a reported count is counted at: the request's input.
    #[must_use]
    pub fn estimate(&self) -> u64 {
        self.estimate
    }

    /// The tokens to count for a call that ended with `reported` (the provider's total, or the partial total it gave before the
    /// call was cut), else the estimate.
    #[must_use]
    pub fn tokens(&self, reported: Option<u64>) -> u64 {
        reported.unwrap_or(self.estimate)
    }

    /// Count the call. A store that does not answer is logged without a value and the call stays counted by nobody: the
    /// next call's cap check reads the store again and refuses when it cannot.
    pub async fn settle(self, reported: Option<u64>) {
        let tokens = self.tokens(reported);
        let at = (self.clock)().timestamp();
        let u = Use {
            name: &self.name,
            day: &self.day,
            month: &self.month,
            tokens,
            at,
        };
        if self
            .meter
            .record_use(&self.person, self.provider, &u)
            .await
            .is_err()
        {
            tracing::error!(
                provider = self.provider.id(),
                "the tokens of a call on an own key were not counted: the store did not answer"
            );
        }
    }

    /// The provider said 401: the key is refused at this version, and the cache drops it.
    pub async fn refused(&self) {
        if self
            .meter
            .refuse(&self.person, self.provider, self.version)
            .await
            .is_err()
        {
            tracing::error!(
                provider = self.provider.id(),
                "a refused own key could not be marked: the store did not answer"
            );
        }
        self.keys.cache().forget(&self.person, self.provider).await;
    }
}

/// The input of a request, counted without a tokenizer: the bytes of its text divided by 4, rounded up. The tokenizer of the
/// contract's second step does not apply: a person's own model names none. A `data:` URL (an image, a file) is not text and is
/// left out. Object keys are not counted.
#[must_use]
pub fn estimate_tokens(request: &Value) -> u64 {
    fn bytes(value: &Value) -> u64 {
        match value {
            Value::String(text) if text.starts_with("data:") => 0,
            Value::String(text) => text.len() as u64,
            Value::Array(items) => items.iter().map(bytes).sum(),
            Value::Object(map) => map.values().map(bytes).sum(),
            _ => 0,
        }
    }
    bytes(request).div_ceil(4)
}

/// The tokens served on a person's keys, for a test to read.
pub async fn served_of(
    dir: &dyn OwnKeyDirectory,
    person: &str,
    month: &str,
) -> Result<BTreeMap<String, u64>, StoreError> {
    dir.served(person, month).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_estimate_is_the_text_in_bytes_over_four_rounded_up() {
        assert_eq!(estimate_tokens(&json!({"input": "abcde"})), 2);
        assert_eq!(estimate_tokens(&json!({"input": "abcd"})), 1);
        assert_eq!(estimate_tokens(&json!({"input": ""})), 0);
        // Keys, numbers and data URLs are not text.
        assert_eq!(
            estimate_tokens(
                &json!({"input": [{"role": "user", "content": "abcdefgh"}], "n": 99999})
            ),
            // "user" (4) + "abcdefgh" (8)
            3
        );
        assert_eq!(
            estimate_tokens(&json!({"i": "data:image/png;base64,AAAAAAAAAAAAAAAA", "t": "abcd"})),
            1
        );
    }

    #[test]
    fn the_cap_resets_at_the_next_midnight_utc() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let GatewayError::OwnKeyCapReached {
            resets_at,
            retry_after,
            ..
        } = cap_reached(OwnProvider::Openai, at("2026-12-22T23:59:30Z"))
        else {
            panic!("a cap")
        };
        assert_eq!(resets_at, "2026-12-23T00:00:00Z");
        assert_eq!(retry_after, 30);
        let GatewayError::OwnKeyCapReached { resets_at, .. } =
            cap_reached(OwnProvider::Openai, at("2026-12-31T00:00:00Z"))
        else {
            panic!("a cap")
        };
        assert_eq!(resets_at, "2027-01-01T00:00:00Z");
    }

    #[test]
    fn each_provider_has_an_api_prefix_and_a_name() {
        for p in OwnProvider::ALL {
            assert!(!display_name(p).is_empty());
            assert!(api_prefix(p).starts_with('/'), "{}", p.id());
        }
    }
}
