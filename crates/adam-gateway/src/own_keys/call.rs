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
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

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

    /// Book `tokens` on the day's counter, in one step with the cap the entry holds at that moment.
    async fn reserve(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        tokens: u64,
        eid: &str,
    ) -> Result<Reserve, StoreError>;

    /// Move the day's counter by `delta`, never below 0, while the counter that was booked on (`cid`) still exists: a forget of one
    /// provider keeps it, forget-all deletes it, and a counter made after that has another id and is not touched.
    async fn adjust(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
        cid: &str,
    ) -> Result<(), StoreError>;

    /// Add what the provider counted to the month's meter of the model `name`, while the counter that was booked on (`cid`) still exists.
    async fn served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
        cid: &str,
    ) -> Result<(), StoreError>;

    /// Move "last used" forward to `at` (unix seconds).
    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError>;

    /// Mark the key refused, only if the person holds this very entry: a late refusal of a forgotten key never touches a key that was
    /// stored after it, whatever its version. `true` when it did.
    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        eid: &str,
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
        eid: &str,
    ) -> Result<Reserve, StoreError> {
        self.dir
            .reserve_day(person, provider, day, tokens, eid)
            .await
    }

    async fn adjust(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
        cid: &str,
    ) -> Result<(), StoreError> {
        self.dir.adjust_day(person, provider, day, delta, cid).await
    }

    async fn served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
        cid: &str,
    ) -> Result<(), StoreError> {
        self.dir
            .add_served(person, provider, name, month, tokens, cid)
            .await
    }

    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError> {
        self.dir.touch(person, provider, at).await
    }

    async fn refuse(
        &self,
        person: &str,
        provider: OwnProvider,
        eid: &str,
        version: u64,
    ) -> Result<bool, StoreError> {
        // One step, tied to the entry itself and to the version the call used.
        self.dir
            .set_state_of(person, provider, eid, version, KeyState::Refused)
            .await
    }
}

/// The clock of the calls: the day and the month of a cap and a meter.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The default of `ownKeys.maxMemoryBytes`: what the calls on own models may hold at once on one replica.
pub const DEFAULT_MEMORY_BYTES: usize = 512 << 20;

/// What one assembled answer can hold: the last event of the stream, at most [`crate::own_keys::watch::MAX_ASSEMBLED_EVENT`].
const ASSEMBLED_ANSWER_BYTES: usize = crate::own_keys::watch::MAX_ASSEMBLED_EVENT;
/// What a call holds besides its request and an assembled answer: the buffers of its stream.
const STREAM_BYTES: usize = 1 << 20;
/// The copies of the request that live while it is sent: as it came, as it is read, and as it goes out.
const REQUEST_COPIES: usize = 3;
/// The limit is counted in KiB, so that it fits a semaphore's permits.
const MEMORY_UNIT: usize = 1 << 10;

/// The limit on the memory that calls on own models hold at once on this replica. It counts what a call can hold, by the size of its
/// request and whether it assembles the answer, not what it measured.
#[derive(Clone)]
struct MemoryGate {
    free: Arc<Semaphore>,
    units: u32,
}

impl MemoryGate {
    fn new(bytes: usize) -> Self {
        let units = u32::try_from(bytes / MEMORY_UNIT)
            .unwrap_or(u32::MAX)
            .clamp(1, u32::try_from(Semaphore::MAX_PERMITS).unwrap_or(u32::MAX));
        Self {
            free: Arc::new(Semaphore::new(units as usize)),
            units,
        }
    }

    /// A share for a call that holds `bytes`; `None` when the calls in flight leave no room. A call larger than the whole limit takes
    /// all of it, so it can still run, alone.
    fn take(&self, bytes: usize) -> Option<OwnedSemaphorePermit> {
        let units = u32::try_from(bytes.div_ceil(MEMORY_UNIT))
            .unwrap_or(u32::MAX)
            .min(self.units);
        Arc::clone(&self.free).try_acquire_many_owned(units).ok()
    }
}

/// The calls on a person's own models.
pub struct OwnCalls {
    keys: Arc<OwnKeys>,
    meter: Arc<dyn OwnMeter>,
    bases: HashMap<OwnProvider, String>,
    clock: Clock,
    read_timeout: Duration,
    memory: MemoryGate,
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
            memory: MemoryGate::new(DEFAULT_MEMORY_BYTES),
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
            memory: MemoryGate::new(DEFAULT_MEMORY_BYTES),
        }
    }

    /// The same calls under another clock (a test moves the day).
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The same calls with another limit on the memory they hold at once on this replica ([`DEFAULT_MEMORY_BYTES`] otherwise).
    #[must_use]
    pub fn with_memory_limit(mut self, bytes: usize) -> Self {
        self.memory = MemoryGate::new(bytes);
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
                name: resolved.model.name.clone(),
                day,
                month: now.format("%Y-%m").to_string(),
                eid: resolved.entry.eid.clone(),
                version: resolved.entry.version,
                cid: String::new(),
                booked: 0,
                now,
                gate: self.memory.clone(),
                memory: None,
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
            OwnProvider::Openai => {
                OpenAiCompatible::new_direct(id, &base, wires, secret, name, timeout)
                    // The gateway keeps the conversation itself: nothing of it is asked of the provider afterwards.
                    .map(|p| Arc::new(p.with_keeps_responses(false)) as Arc<dyn ModelProvider>)
            }
            OwnProvider::Anthropic => AnthropicMessages::new_direct(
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
            OwnProvider::Deepinfra => ChatUpstream::with_adapter_direct(
                id, &base, wires, secret, name, timeout, DeepInfra,
            )
            .map(|p| Arc::new(p) as Arc<dyn ModelProvider>),
            OwnProvider::Openrouter => ChatUpstream::with_adapter_direct(
                id, &base, wires, secret, name, timeout, OpenRouter,
            )
            .map(|p| Arc::new(p) as Arc<dyn ModelProvider>),
            OwnProvider::Fireworks => ChatUpstream::with_adapter_direct(
                id, &base, wires, secret, name, timeout, Fireworks,
            )
            .map(|p| Arc::new(p) as Arc<dyn ModelProvider>),
            OwnProvider::Together => {
                ChatUpstream::with_adapter_direct(id, &base, wires, secret, name, timeout, Together)
                    .map(|p| Arc::new(p) as Arc<dyn ModelProvider>)
            }
            OwnProvider::Mistral => {
                ChatUpstream::with_adapter_direct(id, &base, wires, secret, name, timeout, Mistral)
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
    name: String,
    day: String,
    month: String,
    eid: String,
    version: u64,
    /// The id of the counter that the booking is on.
    cid: String,
    booked: u64,
    /// The replica's limit on what own calls hold at once, and this call's share of it, given back when the call is dropped.
    gate: MemoryGate,
    memory: Option<OwnedSemaphorePermit>,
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
    /// What the provider counted, only when the answer came to a clean end (a `Done`, not a failure) with a count that can be read:
    /// the larger of its total and its input plus its output. Nothing else is final.
    pub reported: Option<u64>,
    /// The input the provider counted before the end (Anthropic's opening count), when it did.
    pub partial_input: Option<u64>,
    /// The bytes of text, of reasoning and of tool-call arguments that were streamed.
    pub text_bytes: u64,
}

impl OwnCall {
    /// Take this call's share of the replica's memory limit, for a request of `request` bytes as it is sent, and the assembled answer
    /// when the caller did not ask for a stream. `false` when it does not fit: the call is then refused. The share is given back when
    /// the call is settled or dropped.
    #[must_use]
    pub fn hold_memory(&mut self, request: usize, assembled: bool) -> bool {
        let answer = if assembled { ASSEMBLED_ANSWER_BYTES } else { 0 };
        let bytes = request
            .saturating_mul(REQUEST_COPIES)
            .saturating_add(answer)
            .saturating_add(STREAM_BYTES);
        self.memory = self.gate.take(bytes);
        self.memory.is_some()
    }

    /// Book the estimated input on the day's counter, in one step with the cap, before the provider is asked. The store that
    /// cannot be written is a store that does not answer.
    ///
    /// # Errors
    /// [`GatewayError::OwnKeyCapReached`], [`GatewayError::ModelNotFound`] (a `forget` came first),
    /// [`GatewayError::OwnKeyUnavailable`].
    pub async fn book(&mut self, estimate: u64) -> Result<(), GatewayError> {
        match self
            .meter
            .reserve(&self.person, self.provider, &self.day, estimate, &self.eid)
            .await
        {
            Ok(Reserve::Booked(cid)) => {
                self.booked = estimate;
                self.cid = cid;
                Ok(())
            }
            Ok(Reserve::CapReached) => Err(cap_reached(self.provider, self.now)),
            Ok(Reserve::NoKey) => Err(GatewayError::ModelNotFound(self.name.clone())),
            // The key was replaced between the lookup and the booking: nothing was booked, and the caller may ask again.
            Ok(Reserve::Replaced) => Err(GatewayError::OwnKeyUnavailable),
            Err(_) => Err(GatewayError::OwnKeyUnavailable),
        }
    }

    /// The call is over. The day's counter goes from the booking to what the call used, never below 0:
    ///
    /// * the provider's count, when the answer came to a clean end with a count that can be read;
    /// * otherwise the larger of the booking and the input the provider counted before the end, and the text, the reasoning and the
    ///   tool-call arguments that were streamed (bytes divided by 4). A cut, a failure, a caller who left and a provider that never
    ///   counts are all this: none of them makes the cap meaningless.
    ///
    /// The month's meter takes only what the provider counted. A store that does not answer is logged without a value and leaves the
    /// booking, which is at least the estimate.
    pub async fn settle(self, outcome: Outcome) {
        let used = match outcome.reported {
            Some(counted) => counted,
            None => self
                .booked
                .max(outcome.partial_input.unwrap_or(0))
                .saturating_add(outcome.text_bytes.div_ceil(4)),
        };
        let delta = i64::try_from(used).unwrap_or(i64::MAX)
            - i64::try_from(self.booked).unwrap_or(i64::MAX);
        let mut failed = false;
        if delta != 0 {
            failed |= self
                .meter
                .adjust(&self.person, self.provider, &self.day, delta, &self.cid)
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
                    &self.cid,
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
                    &self.cid,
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
            .refuse(&self.person, self.provider, &self.eid, self.version)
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

/// What one image is counted as, whatever its size: a flat amount, the order of what the providers charge for one picture.
pub const IMAGE_TOKENS: u64 = 1_000;

/// The decoded size of a base64 text, or of a `data:` URL's, in bytes.
fn decoded_len(text: &str) -> u64 {
    let data = text.split_once(',').map_or(text, |(_, rest)| rest);
    (data.len() as u64).saturating_mul(3) / 4
}

/// The input of a request, counted without a tokenizer. The tokenizer of the contract's second step does not apply: a person's own
/// model names none.
///
/// * Text counts its bytes divided by 4, rounded up, whatever it looks like (a text that starts with `data:` is text). Object keys
///   and the model's name are not text sent to it.
/// * A file (`input_file`) counts the bytes of its content divided by 4: a PDF of 1 MB is 262,144 tokens, which is the more that a
///   model may read of it, never the less. A file given by address only counts as an image.
/// * An image (`input_image`) with a reference (an address, a data URL, a file id) counts [`IMAGE_TOKENS`], and every other byte of its
///   object counts as text.
/// * Audio (`input_audio`, its `data` or its `input_audio.data`) counts the bytes of its content divided by 4.
#[must_use]
pub fn estimate_tokens(request: &Value) -> u64 {
    /// Bytes counted as text, and tokens added whole.
    #[derive(Default)]
    struct Sum {
        bytes: u64,
        tokens: u64,
    }
    fn walk(value: &Value, sum: &mut Sum) {
        match value {
            Value::String(text) => sum.bytes += text.len() as u64,
            Value::Array(items) => items.iter().for_each(|item| walk(item, sum)),
            Value::Object(map) => match map.get("type").and_then(Value::as_str) {
                // The flat amount is for a real image reference (an address, a data URL, a file id); every other byte of the object
                // is text and counts.
                Some("input_image") => {
                    if map.contains_key("image_url") || map.contains_key("file_id") {
                        sum.tokens += IMAGE_TOKENS;
                    }
                    for (key, member) in map {
                        if !["image_url", "file_id", "type"].contains(&key.as_str()) {
                            walk(member, sum);
                        }
                    }
                }
                Some("input_file") => {
                    match map.get("file_data").and_then(Value::as_str) {
                        Some(data) => sum.bytes += decoded_len(data),
                        None if map.contains_key("file_url") => sum.tokens += IMAGE_TOKENS,
                        None => {}
                    }
                    for (key, member) in map {
                        if key != "file_data" && key != "file_url" {
                            walk(member, sum);
                        }
                    }
                }
                // Audio is `data` on the object, or `input_audio: {data, format}` (Chat Completions' shape): its bytes count, and every
                // other member is text.
                Some("input_audio") => {
                    for (key, member) in map {
                        match (key.as_str(), member) {
                            ("type", _) => {}
                            ("data", Value::String(data)) => sum.bytes += decoded_len(data),
                            ("input_audio", Value::Object(inner)) => {
                                for (inner_key, inner_member) in inner {
                                    match (inner_key.as_str(), inner_member) {
                                        ("data", Value::String(data)) => {
                                            sum.bytes += decoded_len(data);
                                        }
                                        _ => walk(inner_member, sum),
                                    }
                                }
                            }
                            _ => walk(member, sum),
                        }
                    }
                }
                _ => map.values().for_each(|member| walk(member, sum)),
            },
            _ => {}
        }
    }
    let mut sum = Sum::default();
    match request {
        // The model's name is not text sent to it.
        Value::Object(map) => map
            .iter()
            .filter(|(key, _)| key.as_str() != "model")
            .for_each(|(_, member)| walk(member, &mut sum)),
        other => walk(other, &mut sum),
    }
    sum.bytes.div_ceil(4).saturating_add(sum.tokens)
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
        // Keys, numbers and the model's name are not text.
        assert_eq!(
            estimate_tokens(
                &json!({"model": "a-long-name", "input": [{"role": "user", "content": "abcdefgh"}], "n": 99999})
            ),
            // "user" (4) + "abcdefgh" (8)
            3
        );
        // A text that starts with `data:` is text.
        assert_eq!(estimate_tokens(&json!({"t": "data: abcd"})), 3);
    }

    #[test]
    fn a_file_counts_its_bytes_an_image_a_flat_amount_and_audio_its_bytes() {
        let megabyte = "A".repeat(1 << 20);
        let file = json!({"input": [{"type": "input_file", "filename": "a.pdf",
            "file_data": format!("data:application/pdf;base64,{megabyte}")}]});
        // 1 MiB of base64 is 768 KiB of bytes: 196,608 tokens.
        // The words of the member `type` and the file's name are counted as text.
        assert_eq!(estimate_tokens(&file), 196_612);
        let image =
            json!({"input": [{"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]});
        assert_eq!(estimate_tokens(&image), IMAGE_TOKENS);
        let audio = json!({"input": [{"type": "input_audio", "data": "A".repeat(400)}]});
        assert_eq!(estimate_tokens(&audio), 75);

        // Audio nested as `input_audio: {data}` counts its bytes, not 1 token.
        let nested = json!({"input": [{"type": "input_audio", "input_audio": {"data": "A".repeat(4_000_000), "format": "wav"}}]});
        assert!(estimate_tokens(&nested) >= 700_000);
        // The flat amount is for a real image reference only: any other byte of the object counts.
        let sneaky = json!({"input": [{"type": "input_image", "text": "x".repeat(40_000)}]});
        assert!(
            estimate_tokens(&sneaky) >= 10_000,
            "{}",
            estimate_tokens(&sneaky)
        );
        let image = json!({"input": [{"type": "input_image", "image_url": "https://example.invalid/a.png", "detail": "high"}]});
        assert!(estimate_tokens(&image) >= IMAGE_TOKENS);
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
