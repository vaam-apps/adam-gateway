//! A call on a person's own model (ADR 0137, amendment 2: "what a run sees" and "the daily cap").
//!
//! [`OwnCalls`] is what the call path asks, in this order, for a name that the directory holds for the caller:
//!
//! 1. the daily cap: at or over it, the call is refused **before** the key is read and before the provider is asked. A cap or a
//!    counter that cannot be read refuses the call (`503 own_key_unavailable`); it never means "no cap";
//! 2. the key, from the cache or the vault by id and version;
//! 3. an adapter for that key, built for this call at the provider's fixed host.
//!
//! The call then books its estimated input on the day's counter in one atomic step with the cap ([`OwnCall::book`]), before the
//! provider is asked. A call that ends in any way keeps at least that booking; [`OwnCall::settle`] corrects it to the real count
//! (never below 0) and adds what the provider counted to the month's meter. Only a call the provider refused or never took
//! ([`OwnCall::give_back`]) gets its booking back.
//!
//! It never falls back: every failure is an error of the call, and none leads to a platform key or a platform model. The key is
//! only ever in the [`OwnKey`] and in the adapter of the one call; it is in no log, span, error or answer.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::Value;

use super::directory::{KeyState, OwnKeyDirectory, Reserve, StoreError};
use super::provider::OwnProvider;
use super::secret::OwnKey;
use super::service::{OwnKeys, Resolved};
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

/// The counters and the use of a person's keys, as the call path writes them. Each write is one atomic step that does nothing when
/// the person no longer holds the key, so a call that ends after a `forget` brings nothing back.
#[async_trait]
pub trait OwnMeter: Send + Sync {
    /// The tokens counted today on one key.
    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError>;

    /// Book `tokens` on the day's counter, in one step with the cap.
    async fn reserve(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        tokens: u64,
        cap: Option<u64>,
    ) -> Result<Reserve, StoreError>;

    /// Move the day's counter by `delta`, never below 0.
    async fn adjust(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
    ) -> Result<(), StoreError>;

    /// Add what the provider counted to the month's meter of the model `name`.
    async fn served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
    ) -> Result<(), StoreError>;

    /// Move "last used" forward to `at` (unix seconds).
    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError>;

    /// Mark the key refused, for the vault version the call used: a late refusal of an old version never touches a newer one.
    /// `true` when it did.
    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<bool, StoreError>;
}

/// The meter over the directory's own atomic writes.
pub struct DirectoryMeter {
    dir: Arc<dyn OwnKeyDirectory>,
}

impl DirectoryMeter {
    /// The meter of `dir`.
    #[must_use]
    pub fn new(dir: Arc<dyn OwnKeyDirectory>) -> Self {
        Self { dir }
    }
}

#[async_trait]
impl OwnMeter for DirectoryMeter {
    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError> {
        self.dir.day_tokens(person, provider, day).await
    }

    async fn reserve(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        tokens: u64,
        cap: Option<u64>,
    ) -> Result<Reserve, StoreError> {
        self.dir
            .reserve_day(person, provider, day, tokens, cap)
            .await
    }

    async fn adjust(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
    ) -> Result<(), StoreError> {
        self.dir.adjust_day(person, provider, day, delta).await
    }

    async fn served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
    ) -> Result<(), StoreError> {
        self.dir
            .add_served(person, provider, name, month, tokens)
            .await
    }

    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError> {
        self.dir.touch(person, provider, at).await
    }

    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Result<bool, StoreError> {
        // Until the directory's `set_state` names the version, the version is read first.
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

/// The path under a provider's host where its API lives, for the calls (the model list has its own path).
const fn api_prefix(provider: OwnProvider) -> &'static str {
    match provider {
        OwnProvider::Openai
        | OwnProvider::Anthropic
        | OwnProvider::Together
        | OwnProvider::Mistral => "/v1",
        OwnProvider::Deepinfra => "/v1/openai",
        OwnProvider::Openrouter => "/api/v1",
        OwnProvider::Fireworks => "/inference/v1",
    }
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

    /// The model of `resolved`, which the directory holds for `person`, ready to be called: the cap, then the key and an adapter
    /// that carries it to the provider's fixed host.
    ///
    /// # Errors
    /// [`GatewayError::OwnKeyCapReached`], [`GatewayError::OwnKeyUnavailable`] for a store or a vault that did not answer.
    pub async fn admit(
        &self,
        person: &str,
        resolved: &Resolved,
    ) -> Result<Admission, GatewayError> {
        let unavailable = |_| GatewayError::OwnKeyUnavailable;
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
                name: resolved.model.name.clone(),
                day,
                month: now.format("%Y-%m").to_string(),
                cap: resolved.entry.cap,
                booked: 0,
                now,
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
    cap: Option<u64>,
    booked: u64,
    now: DateTime<Utc>,
}

impl std::fmt::Debug for OwnCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnCall")
    }
}

/// How a call ended, as far as the gateway could see.
#[derive(Clone, Copy, Debug, Default)]
pub struct Outcome {
    /// What the provider counted, when it gave a count that can be read: the larger of its total and its input plus its output.
    pub reported: Option<u64>,
    /// The bytes of text that were streamed before the call ended.
    pub text_bytes: u64,
    /// Whether the answer came to its end. A call that did not is counted by its input and the text it streamed.
    pub ended: bool,
}

impl OwnCall {
    /// Book the estimated input on the day's counter, in one step with the cap, before the provider is asked. The store that
    /// cannot be written is a store that does not answer.
    ///
    /// # Errors
    /// [`GatewayError::OwnKeyCapReached`], [`GatewayError::ModelNotFound`] (a `forget` came first),
    /// [`GatewayError::OwnKeyUnavailable`].
    pub async fn book(&mut self, estimate: u64) -> Result<(), GatewayError> {
        match self
            .meter
            .reserve(&self.person, self.provider, &self.day, estimate, self.cap)
            .await
        {
            Ok(Reserve::Booked) => {
                self.booked = estimate;
                Ok(())
            }
            Ok(Reserve::CapReached) => Err(cap_reached(self.provider, self.now)),
            Ok(Reserve::NoKey) => Err(GatewayError::ModelNotFound(self.name.clone())),
            Err(_) => Err(GatewayError::OwnKeyUnavailable),
        }
    }

    /// The call is over. The day's counter goes from the booking to what the call used (the provider's count, else the booking,
    /// plus the text streamed when the answer did not come to its end), never below 0; the month's meter takes what the provider
    /// counted and nothing else. A store that does not answer is logged without a value and leaves the booking, which is at least
    /// the estimate.
    pub async fn settle(self, outcome: Outcome) {
        let used = match outcome.reported {
            Some(counted) => counted,
            None if outcome.ended => self.booked,
            None => self.booked.saturating_add(outcome.text_bytes.div_ceil(4)),
        };
        let delta = i64::try_from(used).unwrap_or(i64::MAX)
            - i64::try_from(self.booked).unwrap_or(i64::MAX);
        let mut failed = false;
        if delta != 0 {
            failed |= self
                .meter
                .adjust(&self.person, self.provider, &self.day, delta)
                .await
                .is_err();
        }
        if let Some(counted) = outcome.reported {
            failed |= self
                .meter
                .served(
                    &self.person,
                    self.provider,
                    &self.name,
                    &self.month,
                    counted,
                )
                .await
                .is_err();
        }
        failed |= self
            .meter
            .touch(&self.person, self.provider, Utc::now().timestamp())
            .await
            .is_err();
        if failed {
            tracing::error!(
                provider = self.provider.id(),
                "a call on an own key was not fully counted: the store did not answer"
            );
        }
    }

    /// The provider refused the call or never took it (a 401, a 429, no connection): the booking goes back.
    pub async fn give_back(&self) {
        if self.booked > 0
            && self
                .meter
                .adjust(
                    &self.person,
                    self.provider,
                    &self.day,
                    -i64::try_from(self.booked).unwrap_or(i64::MAX),
                )
                .await
                .is_err()
        {
            tracing::error!(
                provider = self.provider.id(),
                "a booking on an own key could not be given back: the store did not answer"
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
/// contract's second step does not apply: a person's own model names none. An image or a file given as a `data:` URL is not text and
/// is left out; a text that happens to start with `data:` is counted. Object keys are not counted.
#[must_use]
pub fn estimate_tokens(request: &Value) -> u64 {
    /// The members that hold an image or a file, whose `data:` URL is bytes and not words.
    const MEDIA: [&str; 4] = ["image_url", "file_data", "file_url", "url"];
    fn bytes(value: &Value) -> u64 {
        match value {
            Value::String(text) => text.len() as u64,
            Value::Array(items) => items.iter().map(bytes).sum(),
            Value::Object(map) => map
                .iter()
                .map(|(key, value)| match value {
                    Value::String(text)
                        if MEDIA.contains(&key.as_str()) && text.starts_with("data:") =>
                    {
                        0
                    }
                    other => bytes(other),
                })
                .sum(),
            _ => 0,
        }
    }
    // The model's name is not text sent to it.
    let total = match request {
        Value::Object(map) => map
            .iter()
            .filter(|(key, _)| key.as_str() != "model")
            .map(|(_, value)| bytes(value))
            .sum(),
        other => bytes(other),
    };
    total.div_ceil(4)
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
            estimate_tokens(
                &json!({"i": {"image_url": "data:image/png;base64,AAAAAAAAAAAAAAAA"}, "t": "abcd"})
            ),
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
