//! The model catalogue: what `GET /v1/models` lists and what routing reads (ADR-0058). The port is
//! [`Catalogue`]; the first adapter, and today the only one, reads the configuration file ([`ConfigCatalogue`]).
//! A database adapter is planned (ADR-AG-0010, proposed): it would replace the file once enough customer companies
//! need models of their own. Nothing in the gateway reads a model except through this port.
//!
//! **The shape of the port.** It is async, because a database adapter is. Every method that answers a caller takes
//! the caller (`Option<&Caller>`), which the file adapter ignores, so a per-caller view can be added in an adapter
//! without a change at any call site. `None` means no identity: the public model list (`/models`, ADR-0070) has none.
//! Two paths are different on purpose. [`Catalogue::all_models`] has no caller: it is the unfiltered set that
//! `/readyz` checks against the wired providers, and it never answers a caller. Startup validation does not use the port at
//! all: it checks the file's models against its providers and wires on the loaded `Config`, before any adapter exists.
//! The reconciler reads no model.
//!
//! **The gateway does not price calls.** A catalogue entry carries a *display* price so the model list
//! is OpenRouter-level (a request of the maintainers), and nothing computes with it: cost is the OpenTelemetry Collector's,
//! in integer nano-USD. The display price is the *charged* price,
//! in integer **nano-USD per million tokens** (USD 1 per million tokens is `1000000000`), which
//! a deployment writes from the same price file as the collector's table, so the two cannot differ.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use xxhash_rust::xxh3::xxh3_64_with_seed;

use crate::identity::Caller;
use crate::routing::{PickReason, RouteKey, Routing};

/// The price a model is listed at, in nano-USD per million tokens. Display only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayPrice {
    /// Input tokens that were not served from the provider's cache.
    pub input: u64,
    /// Input tokens served from the provider's cache. Equal to `input` when the file names none.
    pub cached_input: u64,
    /// Output tokens, reasoning tokens included (providers bill them as output).
    pub output: u64,
    /// OpenRouter's `pricing.request`: a fixed charge per request, in nano-USD per request. Listed only when set.
    pub request: Option<u64>,
    /// OpenRouter's `pricing.image`: per input image, in nano-USD per image. Listed only when set.
    pub image: Option<u64>,
    /// OpenRouter's `pricing.web_search`: per web search, in nano-USD per search. Listed only when set.
    pub web_search: Option<u64>,
    /// OpenRouter's `pricing.internal_reasoning`: reasoning tokens, in nano-USD per million tokens.
    pub internal_reasoning: Option<u64>,
    /// OpenRouter's `pricing.input_cache_write`: cache-write tokens, in nano-USD per million tokens.
    pub input_cache_write: Option<u64>,
}

/// The reasoning efforts the Responses API accepts in `reasoning.effort`
/// (OpenAI's reasoning guide, verified 2026-11-30: "none, minimal, low, medium, high, xhigh, and max";
/// which of them a model takes is model-dependent). A model's list may only hold these.
pub const REASONING_EFFORTS: [&str; 7] =
    ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The tokenizer the gateway counts a model's input with when the upstream cannot count it
/// (`models[].countTokenizer`, `POST {openai}/responses/input_tokens`). Both tables ship inside the `tiktoken-rs` crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CountTokenizer {
    /// `o200k_base`, the table of OpenAI's current models.
    O200kBase,
    /// `cl100k_base`, the table of the GPT-4 and GPT-3.5 generation.
    Cl100kBase,
}

/// What a model does (`models[].kind`). A catalogue entry is one of these; a front door serves only the kind it is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    /// A text model: the Responses, Messages and Chat Completions doors. The default.
    #[default]
    Text,
    /// A speech-to-text model: `POST {openai}/audio/transcriptions`, served by a `Transcriber`, never by a `ModelProvider`.
    Transcription,
    /// A text-to-speech model: `POST {openai}/audio/speech`, served by a `Synthesizer`, never by a `ModelProvider`.
    Speech,
}

/// What a model's reasoning looks like to a caller: OpenRouter's `reasoning` object, field for field
/// (`mandatory`, `default_enabled`, `supported_efforts`, `default_effort`). Each effort is a value of the
/// Responses API's `reasoning.effort`, so a caller passes one through unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reasoning {
    /// The model always reasons: `none` is not a choice.
    pub mandatory: bool,
    /// Whether it reasons when the caller says nothing. Listed only when set.
    pub default_enabled: Option<bool>,
    /// The `reasoning.effort` values it takes. Empty: the model reasons but names no levels.
    pub supported_efforts: Vec<String>,
    /// The effort used when the caller names none: one of `supported_efforts`.
    pub default_effort: Option<String>,
    /// The token budget the gateway sends upstream for each effort (`thinking_budget_tokens`), lowest effort first; `None`
    /// is a level that is listed but has no limit (thinking on, no budget sent)
    /// (draft ADR in `docs/adr/proposed-effort-budgets.md`). Empty: the model has no table and nothing is added to
    /// a call. When set, `supported_efforts` is derived from it at load (`none` when reasoning is optional, then these keys).
    /// Not listed in the model list: the numbers are tuning, the levels are the contract.
    pub budgets: Vec<(String, Option<u64>)>,
}

/// OpenRouter's `per_request_limits`, when a model has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestLimits {
    /// Most prompt tokens in one request.
    pub prompt_tokens: u64,
    /// Most completion tokens in one request.
    pub completion_tokens: u64,
}

/// The OpenRouter fields beyond OpenAI's own. Every one is optional in the file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelExtras {
    /// What the model does. Not listed in the model list; its modalities tell a caller.
    pub kind: ModelKind,
    /// The voices a speech model offers (`models[].voices`). Empty: the gateway does not check the caller's `voice`.
    pub voices: Vec<String>,
    /// The voice a speech call without `voice` uses (`models[].defaultVoice`). Without one, no voice is sent upstream.
    pub default_voice: Option<String>,
    /// `description` (an empty string when the file names none: OpenRouter's is always a string).
    pub description: String,
    /// `canonical_slug` (the id when the file names none).
    pub canonical_slug: Option<String>,
    /// `hugging_face_id`; null when absent.
    pub hugging_face_id: Option<String>,
    /// `architecture.modality`; derived from the modality lists when absent.
    pub modality: Option<String>,
    /// `architecture.tokenizer` (`Other` when absent, as OpenRouter lists an unknown one).
    pub tokenizer: Option<String>,
    /// `architecture.instruct_type`; null when absent.
    pub instruct_type: Option<String>,
    /// `top_provider.is_moderated` (false when absent).
    pub is_moderated: bool,
    /// `per_request_limits`; null when absent.
    pub per_request_limits: Option<RequestLimits>,
    /// `default_parameters`: a parameter's default, or null (OpenRouter lists `"temperature": null`).
    pub default_parameters: BTreeMap<String, Option<f64>>,
    /// `reasoning`; null when absent.
    pub reasoning: Option<Reasoning>,
    /// The tokenizer for a local input-token count (not an OpenRouter field, never listed). None: a count that
    /// the upstream cannot answer is refused (400 `input_tokens_unsupported`).
    pub count_tokenizer: Option<CountTokenizer>,
    /// `expiration_date` (`YYYY-MM-DD`): the date after which the model may be removed; null when absent.
    pub expiration_date: Option<String>,
    /// `knowledge_cutoff` (`YYYY-MM-DD`): the date up to which the model was trained; null when absent.
    pub knowledge_cutoff: Option<String>,
    /// `is_open_weight`: the model's weights are public (false when absent).
    pub is_open_weight: bool,
}

/// Whether the platform charges for a call to a model. The type has no default: every place that builds a [`ModelEntry`]
/// says which, so a model is never free by an omission.
///
/// Only the configured catalogue (which says [`Billing::Priced`]) and the own-key catalogue (which says
/// [`Billing::NoCharge`], ADR 0137) build an entry. A caller's name, header or body never reaches this field: it is read
/// from the entry the catalogue found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Billing {
    /// The call is metered, debited and priced as every platform model is.
    Priced,
    /// The platform bills nothing for the call: a person's own model, served on the person's own key. A usage event in
    /// tokens is written, no debit is made.
    NoCharge,
}

impl Billing {
    /// The word of a usage record. [`Billing::Priced`] is written as no word at all, so a charged record reads as it
    /// always did.
    #[must_use]
    pub const fn record_word(self) -> Option<&'static str> {
        match self {
            Self::Priced => None,
            Self::NoCharge => Some("none"),
        }
    }
}

/// One model of the catalogue.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelEntry {
    /// The name callers use, and the `id` the list shows.
    pub id: String,
    /// A display name.
    pub name: String,
    /// The provider that serves it (`providers[].id`).
    pub provider: String,
    /// The name that provider knows it by.
    pub provider_model: String,
    /// Unix seconds the list shows as `created` (0 when the file names none).
    pub created: u64,
    /// The model's context window, in tokens.
    pub context_length: u64,
    /// `text`, `image`, ...
    pub input_modalities: Vec<String>,
    /// `text`, ...
    pub output_modalities: Vec<String>,
    /// The request parameters the model honours.
    pub supported_parameters: Vec<String>,
    /// The context window the serving provider offers (the model's when the file names none).
    pub top_provider_context_length: u64,
    /// The most tokens one answer may have.
    pub max_completion_tokens: u64,
    /// The listed (charged) price. Display only.
    pub price: DisplayPrice,
    /// The OpenRouter fields beyond OpenAI's own.
    pub extras: ModelExtras,
    /// Whether a call to it is charged.
    pub billing: Billing,
}

impl ModelEntry {
    /// Whether this is a person's own model (served on the person's own key).
    #[must_use]
    pub fn is_own(&self) -> bool {
        self.provider
            .starts_with(crate::own_keys::catalogue::PROVIDER_PREFIX)
    }
}

/// The catalogue port. A method that answers a caller takes the caller (`None`: no identity, the public list), so a
/// per-caller view can come without a change at a call site. The file adapter returns the same for everyone.
#[async_trait]
pub trait Catalogue: Send + Sync {
    /// The models `caller` sees, in a stable order.
    async fn models(&self, caller: Option<&Caller>) -> Vec<Arc<ModelEntry>>;
    /// One model by the name a caller used, as the model list shows it. For a model that several providers serve, this
    /// is its first upstream: what a call that has no routing key goes to (an input token count). It picks nothing.
    async fn model(&self, caller: Option<&Caller>, id: &str) -> Option<Arc<ModelEntry>>;
    /// The upstreams of a model that several providers serve, `None` for any other model (ADR-AG-0006). A call of such
    /// a model picks its upstream with [`SharedModel::pick`].
    async fn shared(&self, caller: Option<&Caller>, id: &str) -> Option<Arc<SharedModel>>;
    /// Every model, whoever may see it, in the order of [`Catalogue::models`]. For the readiness probe only: it
    /// answers no caller.
    async fn all_models(&self) -> Vec<Arc<ModelEntry>>;
}

/// One provider of a model that more than one provider serves (`models[].upstreams[]`), and the share of the
/// model's calls it serves, in percent. A model's upstreams' weights sum to 100.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    /// `providers[].id`.
    pub provider: String,
    /// The name that provider knows the model by.
    pub provider_model: String,
    /// Its share of the model's calls, in percent (1 to 100).
    pub weight: u32,
}

/// The seed of an upstream's score. It is part of the routing: a new seed moves every conversation to a new upstream once.
const SCORE_SEED: u64 = 0x6164_616d_2d75_7073;

/// 2^53: a score's 53 random bits, as a fraction of this, are a number in (0, 1) that an `f64` holds exactly.
const TWO_POW_53: f64 = 9_007_199_254_740_992.0;

/// One upstream of a shared model: its ready catalogue entry, its name as the score reads it, and its weight.
#[derive(Debug)]
struct Choice {
    entry: Arc<ModelEntry>,
    /// The provider and the provider model, each with its length, so no two pairs write the same bytes.
    name: Vec<u8>,
    weight: f64,
}

impl Choice {
    /// Weighted rendezvous hashing (ADR-AG-0006): `u` is a hash of the key and this upstream's name, in (0, 1); the score
    /// is `-ln(u) / weight`, and the lowest score wins. Over many keys each upstream wins its weight's share, and a
    /// changed weight moves only the keys whose winner it changes.
    fn score(&self, key: &RouteKey) -> f64 {
        let mut bytes = Vec::with_capacity(16 + self.name.len());
        bytes.extend_from_slice(&key.digest().to_le_bytes());
        bytes.extend_from_slice(&self.name);
        let hash = xxh3_64_with_seed(&bytes, SCORE_SEED);
        // The top 53 bits, and half a step, as a fraction: never 0, never 1.
        let unit = ((hash >> 11) as f64 + 0.5) / TWO_POW_53;
        -unit.ln() / self.weight
    }
}

/// The upstreams of a model that several providers serve, and their weights (ADR-AG-0006).
#[derive(Debug)]
pub struct SharedModel {
    choices: Vec<Choice>,
}

impl SharedModel {
    /// The upstream a call goes to, and the rule that chose it: the upstream of `routing.chain` while this model still
    /// lists it, else the upstream of `routing.key` by weighted rendezvous hashing. The same routing always picks the
    /// same upstream, on every replica. Nothing is counted or kept: the pick is a function of its arguments.
    #[must_use]
    pub fn pick(&self, routing: &Routing<'_>) -> (Arc<ModelEntry>, PickReason) {
        if let Some((provider, provider_model)) = routing.chain
            && let Some(choice) = self.choices.iter().find(|choice| {
                choice.entry.provider == provider && choice.entry.provider_model == provider_model
            })
        {
            return (Arc::clone(&choice.entry), PickReason::Chain);
        }
        (self.by_key(&routing.key), routing.key.reason())
    }

    /// The upstream with the lowest score for `key`; on a tie (a chance of about 2^-53), the first listed.
    fn by_key(&self, key: &RouteKey) -> Arc<ModelEntry> {
        let mut best: Option<(f64, &Choice)> = None;
        for choice in &self.choices {
            let score = choice.score(key);
            if best.is_none_or(|(lowest, _)| score < lowest) {
                best = Some((score, choice));
            }
        }
        // `choices` is never empty: `with_upstreams` keeps only lists whose weights sum to 100.
        best.map_or_else(
            || Arc::clone(&self.choices[0].entry),
            |(_, choice)| Arc::clone(&choice.entry),
        )
    }
}

/// The catalogue the configuration file describes.
#[derive(Debug)]
pub struct ConfigCatalogue {
    models: BTreeMap<String, Arc<ModelEntry>>,
    shared: BTreeMap<String, Arc<SharedModel>>,
}

impl ConfigCatalogue {
    /// Build from the file's models. Ids are unique (the file's rules refuse a duplicate).
    #[must_use]
    pub fn new(models: Vec<ModelEntry>) -> Self {
        Self {
            models: models
                .into_iter()
                .map(|model| (model.id.clone(), Arc::new(model)))
                .collect(),
            shared: BTreeMap::new(),
        }
    }

    /// Serve the models named in `upstreams` from several providers, each upstream its weight's share of the calls
    /// (ADR-AG-0006). The share is statistical: over many conversations each upstream serves its weight, and every call
    /// of one conversation goes to the same upstream. The file's rules make the weights of a model sum to 100; an id
    /// that names no model, or a list whose weights do not sum to 100, is ignored.
    #[must_use]
    pub fn with_upstreams(mut self, upstreams: BTreeMap<String, Vec<Upstream>>) -> Self {
        for (id, list) in upstreams {
            let Some(base) = self.models.get(&id) else {
                continue;
            };
            let total: u32 = list.iter().map(|upstream| upstream.weight).sum();
            if total != 100 {
                continue;
            }
            let choices = list
                .iter()
                .map(|upstream| {
                    let mut entry = ModelEntry::clone(base);
                    entry.provider.clone_from(&upstream.provider);
                    entry.provider_model.clone_from(&upstream.provider_model);
                    let mut name = Vec::new();
                    for part in [&upstream.provider, &upstream.provider_model] {
                        name.extend_from_slice(&(part.len() as u64).to_le_bytes());
                        name.extend_from_slice(part.as_bytes());
                    }
                    Choice {
                        entry: Arc::new(entry),
                        name,
                        weight: f64::from(upstream.weight),
                    }
                })
                .collect();
            self.shared.insert(id, Arc::new(SharedModel { choices }));
        }
        self
    }
}

impl ConfigCatalogue {
    /// Every model, by id.
    #[must_use]
    pub fn models(&self) -> Vec<Arc<ModelEntry>> {
        self.models.values().cloned().collect()
    }

    /// One model by id.
    #[must_use]
    pub fn model(&self, id: &str) -> Option<Arc<ModelEntry>> {
        self.models.get(id).cloned()
    }

    /// The upstreams of a shared model.
    #[must_use]
    pub fn shared(&self, id: &str) -> Option<&SharedModel> {
        self.shared.get(id).map(Arc::as_ref)
    }
}

/// The file describes one catalogue for everyone: the caller is not read.
#[async_trait]
impl Catalogue for ConfigCatalogue {
    async fn models(&self, _caller: Option<&Caller>) -> Vec<Arc<ModelEntry>> {
        Self::models(self)
    }

    async fn model(&self, _caller: Option<&Caller>, id: &str) -> Option<Arc<ModelEntry>> {
        Self::model(self, id)
    }

    async fn shared(&self, _caller: Option<&Caller>, id: &str) -> Option<Arc<SharedModel>> {
        self.shared.get(id).cloned()
    }

    async fn all_models(&self) -> Vec<Arc<ModelEntry>> {
        Self::models(self)
    }
}

/// An integer `value` that is `value / 10^scale_digits` USD, as an exact decimal string with at least
/// ten decimals (OpenRouter's form, `"0.0000002800"`) and more only when the value needs them.
fn exact_decimal(value: u64, scale_digits: u32) -> String {
    let scale = 10_u64.pow(scale_digits);
    let (whole, fraction) = (value / scale, value % scale);
    let width = scale_digits as usize;
    let mut digits = format!("{fraction:0width$}");
    while digits.len() > 10 && digits.ends_with('0') {
        digits.pop();
    }
    while digits.len() < 10 {
        digits.push('0');
    }
    format!("{whole}.{digits}")
}

/// USD per token as a decimal string, exactly, from a price in nano-USD per million tokens
/// (`price / 10^9 / 10^6` USD). At least ten decimals (OpenRouter's form,
/// `"0.0000002800"`), more only when the exact value needs them.
#[must_use]
pub fn usd_per_token(nano_per_million: u64) -> String {
    exact_decimal(nano_per_million, 15)
}

/// USD per request, image or search as a decimal string, exactly, from nano-USD per unit (`price / 10^9`
/// USD), in the same form as [`usd_per_token`].
#[must_use]
pub fn usd_per_unit(nano_per_unit: u64) -> String {
    exact_decimal(nano_per_unit, 9)
}

impl ModelEntry {
    /// The model as `GET /v1/models` lists it: OpenAI's `id`, `object`, `created`, `owned_by`, and
    /// every field of OpenRouter's `/api/v1/models` (checked 2026-11-30, see ADR-0058's amendment) that
    /// a gateway can state: `canonical_slug`, `hugging_face_id`, `name`, `description`, `context_length`,
    /// `architecture`, `pricing`, `top_provider`, `per_request_limits`, `supported_parameters`,
    /// `default_parameters`, `reasoning`, `expiration_date`, `knowledge_cutoff`, `is_open_weight` and `supported_voices`
    /// (always null: the gateway serves no speech model). Not listed: `endpoints` and `links`, which name OpenRouter's own API. Where OpenRouter returns null, this returns null. The
    /// pricing is the listed (charged) price; a price the file does not name is left out, as OpenRouter does.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let extras = &self.extras;
        let modality = extras.modality.clone().unwrap_or_else(|| {
            format!(
                "{}->{}",
                self.input_modalities.join("+"),
                self.output_modalities.join("+")
            )
        });
        let mut pricing = json!({
            "prompt": usd_per_token(self.price.input),
            "completion": usd_per_token(self.price.output),
            "input_cache_read": usd_per_token(self.price.cached_input),
        });
        if let Some(map) = pricing.as_object_mut() {
            let per_unit = [
                ("request", self.price.request),
                ("image", self.price.image),
                ("web_search", self.price.web_search),
            ];
            for (key, value) in per_unit {
                if let Some(value) = value {
                    map.insert(key.to_owned(), json!(usd_per_unit(value)));
                }
            }
            let per_token = [
                ("internal_reasoning", self.price.internal_reasoning),
                ("input_cache_write", self.price.input_cache_write),
            ];
            for (key, value) in per_token {
                if let Some(value) = value {
                    map.insert(key.to_owned(), json!(usd_per_token(value)));
                }
            }
        }
        let reasoning = extras.reasoning.as_ref().map_or(Value::Null, |r| {
            let mut object = serde_json::Map::new();
            object.insert("mandatory".to_owned(), json!(r.mandatory));
            if let Some(enabled) = r.default_enabled {
                object.insert("default_enabled".to_owned(), json!(enabled));
            }
            if !r.supported_efforts.is_empty() {
                object.insert("supported_efforts".to_owned(), json!(r.supported_efforts));
            }
            if let Some(effort) = &r.default_effort {
                object.insert("default_effort".to_owned(), json!(effort));
            }
            Value::Object(object)
        });
        json!({
            "id": self.id,
            "object": "model",
            "created": self.created,
            "owned_by": "Another",
            "canonical_slug": extras.canonical_slug.as_deref().unwrap_or(&self.id),
            "hugging_face_id": extras.hugging_face_id,
            "name": self.name,
            "description": extras.description,
            "context_length": self.context_length,
            "architecture": {
                "modality": modality,
                "input_modalities": self.input_modalities,
                "output_modalities": self.output_modalities,
                "tokenizer": extras.tokenizer.as_deref().unwrap_or("Other"),
                "instruct_type": extras.instruct_type,
            },
            "pricing": pricing,
            "top_provider": {
                "context_length": self.top_provider_context_length,
                "max_completion_tokens": self.max_completion_tokens,
                "is_moderated": extras.is_moderated,
            },
            "per_request_limits": extras.per_request_limits.map(|l| json!({
                "prompt_tokens": l.prompt_tokens,
                "completion_tokens": l.completion_tokens,
            })),
            "supported_parameters": self.supported_parameters,
            "default_parameters": extras.default_parameters,
            "reasoning": reasoning,
            "expiration_date": extras.expiration_date,
            "knowledge_cutoff": extras.knowledge_cutoff,
            "is_open_weight": extras.is_open_weight,
            "supported_voices": Value::Null,
        })
    }

    /// What this model's table says about `effort`: `None` when the table does not name it (or the model has no table),
    /// `Some(None)` for a level with no limit, `Some(Some(tokens))` for a budget. `none` is never in a table (it turns
    /// thinking off), so it answers `None`.
    #[must_use]
    pub fn reasoning_budget(&self, effort: &str) -> Option<Option<u64>> {
        self.extras
            .reasoning
            .as_ref()?
            .budgets
            .iter()
            .find(|(name, _)| name == effort)
            .map(|(_, tokens)| *tokens)
    }

    /// Whether this model's catalogue entry carries an effort-to-budget table.
    #[must_use]
    pub fn has_budgets(&self) -> bool {
        self.extras
            .reasoning
            .as_ref()
            .is_some_and(|r| !r.budgets.is_empty())
    }

    /// Whether a caller's `reasoning.effort` is one this model lists. A model that names no efforts
    /// (or no `reasoning` at all) refuses nothing: the gateway only rejects what it was told is unsupported.
    #[must_use]
    pub fn accepts_effort(&self, effort: &str) -> bool {
        match &self.extras.reasoning {
            Some(r) if !r.supported_efforts.is_empty() => {
                r.supported_efforts.iter().any(|e| e == effort)
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Catalogue, ConfigCatalogue, ModelEntry, Upstream, usd_per_token, usd_per_unit};
    use crate::routing::{PickReason, RouteKey, Routing};

    fn entry(id: &str) -> ModelEntry {
        ModelEntry {
            id: id.to_owned(),
            name: id.to_owned(),
            provider: "first".to_owned(),
            provider_model: "first-model".to_owned(),
            created: 0,
            context_length: 1,
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["text".to_owned()],
            supported_parameters: Vec::new(),
            top_provider_context_length: 1,
            max_completion_tokens: 1,
            price: super::DisplayPrice::default(),
            extras: super::ModelExtras::default(),
            billing: super::Billing::Priced,
        }
    }

    fn upstream(provider: &str, weight: u32) -> Upstream {
        Upstream {
            provider: provider.to_owned(),
            provider_model: format!("{provider}-model"),
            weight,
        }
    }

    fn shared(weights: &[(&str, u32)]) -> ConfigCatalogue {
        ConfigCatalogue::new(vec![entry("sonnet"), entry("plain")]).with_upstreams(BTreeMap::from(
            [(
                "sonnet".to_owned(),
                weights.iter().map(|(p, w)| upstream(p, *w)).collect(),
            )],
        ))
    }

    /// The provider `key` lands on.
    fn landing(catalogue: &ConfigCatalogue, key: RouteKey) -> String {
        let shared = catalogue.shared("sonnet").expect("shared");
        let (entry, reason) = shared.pick(&Routing { chain: None, key });
        assert_eq!(reason, key.reason());
        assert_eq!(entry.id, "sonnet");
        assert_eq!(entry.provider_model, format!("{}-model", entry.provider));
        entry.provider.clone()
    }

    /// `n` keys no test chose: a random conversation id each, within a few accounts.
    fn random_keys(n: usize) -> Vec<RouteKey> {
        (0..n)
            .map(|i| {
                RouteKey::cache_key(
                    &format!("acct-{}", i % 7),
                    &uuid::Uuid::new_v4().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn over_many_keys_each_upstream_serves_its_weight() {
        const KEYS: usize = 100_000;
        let weights = [("a", 50), ("b", 30), ("c", 20)];
        let catalogue = shared(&weights);
        let mut served = BTreeMap::<String, usize>::new();
        for key in random_keys(KEYS) {
            *served.entry(landing(&catalogue, key)).or_default() += 1;
        }
        let mut worst = 0.0_f64;
        for (provider, weight) in weights {
            let share = served.get(provider).copied().unwrap_or(0) as f64 * 100.0 / KEYS as f64;
            let off = (share - f64::from(weight)).abs();
            worst = worst.max(off);
            assert!(
                off <= 1.0,
                "{provider}: {share:.2} % of the calls for a weight of {weight} %"
            );
        }
        eprintln!("largest deviation from a weight over {KEYS} keys: {worst:.3} percentage points");
        // The account fallback spreads the same way.
        let mut by_account = BTreeMap::<String, usize>::new();
        for i in 0..KEYS {
            let key = RouteKey::account(&format!("acct-{i}"));
            *by_account.entry(landing(&catalogue, key)).or_default() += 1;
        }
        for (provider, weight) in weights {
            let share = by_account.get(provider).copied().unwrap_or(0) as f64 * 100.0 / KEYS as f64;
            assert!(
                (share - f64::from(weight)).abs() <= 1.0,
                "{provider}: {share:.2} %"
            );
        }
        // A model with one provider is untouched, and the list names each model once.
        assert!(catalogue.shared("plain").is_none());
        assert_eq!(catalogue.model("plain").expect("listed").provider, "first");
        assert_eq!(catalogue.models().len(), 2);
    }

    #[test]
    fn the_same_key_always_lands_on_the_same_upstream() {
        let catalogue = shared(&[("a", 50), ("b", 30), ("c", 20)]);
        // A second catalogue from the same file (another replica, or after a restart) agrees.
        let replica = shared(&[("a", 50), ("b", 30), ("c", 20)]);
        for key in random_keys(1_000) {
            let first = landing(&catalogue, key);
            for _ in 0..5 {
                assert_eq!(landing(&catalogue, key), first);
            }
            assert_eq!(landing(&replica, key), first);
        }
        // The pick is a function of the key and the names: it does not depend on the process. These keys and names land
        // where they did when this test was written; a change here moves every conversation once.
        let fixed: Vec<String> = ["one", "two", "three", "four", "five", "six"]
            .iter()
            .map(|id| landing(&catalogue, RouteKey::cache_key("acct", id)))
            .collect();
        assert_eq!(fixed, PINNED);
    }

    /// Where the keys `one` to `six` of account `acct` land on a, b and c at 50, 30 and 20.
    const PINNED: [&str; 6] = ["a", "a", "c", "c", "c", "c"];

    #[test]
    fn a_changed_weight_moves_only_a_minority_of_keys() {
        const KEYS: usize = 100_000;
        let before = shared(&[("a", 50), ("b", 30), ("c", 20)]);
        let after = shared(&[("a", 40), ("b", 40), ("c", 20)]);
        let keys = random_keys(KEYS);
        let moved = keys
            .iter()
            .filter(|key| landing(&before, **key) != landing(&after, **key))
            .count();
        let moved = moved as f64 / KEYS as f64;
        eprintln!(
            "moving 10 points of weight from a to b moved {:.2} % of the keys",
            moved * 100.0
        );
        // At least the 10 % that must move, and far from all of them.
        assert!((0.09..0.25).contains(&moved), "{moved}");
    }

    #[test]
    fn a_chain_stays_on_its_upstream_while_the_model_lists_it() {
        let catalogue = ConfigCatalogue::new(vec![entry("m")]).with_upstreams(BTreeMap::from([(
            "m".to_owned(),
            vec![
                upstream("a", 50),
                // One provider with two of its models.
                Upstream {
                    provider: "a".to_owned(),
                    provider_model: "a-other".to_owned(),
                    weight: 30,
                },
                upstream("b", 20),
            ],
        )]));
        let shared = catalogue.shared("m").expect("shared");
        for key in random_keys(200) {
            let (by_key, _) = shared.pick(&Routing { chain: None, key });
            for (provider, provider_model) in [("a", "a-model"), ("a", "a-other"), ("b", "b-model")]
            {
                let (entry, reason) = shared.pick(&Routing {
                    chain: Some((provider, provider_model)),
                    key,
                });
                assert_eq!(reason, PickReason::Chain);
                assert_eq!(
                    (entry.provider.as_str(), entry.provider_model.as_str()),
                    (provider, provider_model)
                );
            }
            // An upstream the model no longer lists (or another provider's model of the same name): the key decides.
            for gone in [("c", "c-model"), ("b", "a-other")] {
                let (entry, reason) = shared.pick(&Routing {
                    chain: Some(gone),
                    key,
                });
                assert_eq!(reason, PickReason::CacheKey);
                assert_eq!(entry, by_key);
            }
        }
    }

    #[test]
    fn weights_that_do_not_sum_to_100_are_ignored() {
        let catalogue = ConfigCatalogue::new(vec![entry("m")]).with_upstreams(BTreeMap::from([(
            "m".to_owned(),
            vec![upstream("a", 60), upstream("b", 30)],
        )]));
        assert!(catalogue.shared("m").is_none());
        assert_eq!(catalogue.model("m").expect("listed").provider, "first");
    }

    #[test]
    fn looking_a_model_up_picks_nothing() {
        // The list, a model's page and an input token count read the first upstream, whatever was asked before.
        let catalogue = shared(&[("a", 50), ("b", 50)]);
        let base = catalogue.model("sonnet").expect("listed");
        for key in random_keys(100) {
            let _ = landing(&catalogue, key);
            assert_eq!(catalogue.model("sonnet").expect("listed"), base);
        }
    }

    #[test]
    fn a_price_prints_exactly_with_ten_decimals() {
        // USD 0.28 per million tokens is "0.0000002800" per token.
        assert_eq!(usd_per_token(280_000_000), "0.0000002800");
        assert_eq!(usd_per_token(0), "0.0000000000");
        assert_eq!(usd_per_token(390_000_000), "0.0000003900");
    }

    #[test]
    fn a_price_that_needs_more_decimals_keeps_them() {
        // USD 0.0117 per million tokens: 1.17e-8 per token.
        assert_eq!(usd_per_token(11_700_000), "0.0000000117");
        assert_eq!(usd_per_token(1), "0.000000000000001");
        // Whole dollars per token stay exact too.
        assert_eq!(usd_per_token(2_000_000_000_000_000), "2.0000000000");
    }

    #[test]
    fn a_per_unit_price_prints_exactly() {
        // USD 0.014 per web search, as OpenRouter lists it, with ten decimals.
        assert_eq!(usd_per_unit(14_000_000), "0.0140000000");
        assert_eq!(usd_per_unit(0), "0.0000000000");
        assert_eq!(usd_per_unit(1), "0.0000000010");
        assert_eq!(usd_per_unit(3_000_000_000), "3.0000000000");
    }

    fn caller(account: &str) -> crate::identity::Caller {
        crate::identity::Caller {
            account_id: account.to_owned(),
            person_id: None,
            azp: None,
            thread_id: None,
            message_id: None,
            project: None,
        }
    }

    #[tokio::test]
    async fn the_port_lists_every_model_in_id_order_for_any_caller() {
        let catalogue: Box<dyn Catalogue> = Box::new(ConfigCatalogue::new(vec![
            entry("sonnet"),
            entry("alpha"),
            entry("plain"),
        ]));
        let ids = |models: Vec<std::sync::Arc<ModelEntry>>| {
            models.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
        };
        let expected = vec!["alpha", "plain", "sonnet"];
        assert_eq!(ids(catalogue.models(None).await), expected);
        assert_eq!(
            ids(catalogue.models(Some(&caller("account-a"))).await),
            expected
        );
        assert_eq!(
            ids(catalogue.models(Some(&caller("account-b"))).await),
            expected
        );
        assert_eq!(ids(catalogue.all_models().await), expected);
    }

    #[tokio::test]
    async fn the_port_finds_a_model_by_id_and_answers_none_for_an_unknown_one() {
        let catalogue: Box<dyn Catalogue> = Box::new(ConfigCatalogue::new(vec![entry("plain")]));
        let who = caller("account-a");
        assert_eq!(
            catalogue.model(Some(&who), "plain").await,
            Some(std::sync::Arc::new(entry("plain")))
        );
        assert_eq!(
            catalogue.model(None, "plain").await,
            catalogue.model(Some(&who), "plain").await
        );
        assert!(catalogue.model(Some(&who), "nope").await.is_none());
        assert!(catalogue.model(None, "").await.is_none());
    }

    #[tokio::test]
    async fn the_port_hands_out_the_upstreams_of_a_shared_model_only() {
        let catalogue: Box<dyn Catalogue> = Box::new(shared(&[("first", 50), ("second", 50)]));
        let who = caller("account-a");
        let upstreams = catalogue
            .shared(Some(&who), "sonnet")
            .await
            .expect("shared");
        let key = RouteKey::of("account-a", "sonnet", &serde_json::json!({}), Some("k"));
        let (picked, _) = upstreams.pick(&Routing { chain: None, key });
        assert!(["first", "second"].contains(&picked.provider.as_str()));
        assert!(catalogue.shared(Some(&who), "plain").await.is_none());
        assert!(catalogue.shared(None, "sonnet").await.is_some());
    }

    #[tokio::test]
    async fn an_empty_catalogue_lists_nothing() {
        let catalogue = ConfigCatalogue::new(Vec::new());
        assert!(Catalogue::models(&catalogue, None).await.is_empty());
        assert!(catalogue.all_models().await.is_empty());
    }
}
