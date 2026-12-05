//! The model catalogue: what `GET /v1/models` lists and what routing reads (ADR-0058). The port is
//! [`Catalogue`]; the first adapter reads the configuration file.
//!
//! **The gateway does not price calls.** A catalogue entry carries a *display* price so the model list
//! is OpenRouter-level (a request of the maintainers), and nothing computes with it: cost is the OpenTelemetry Collector's,
//! in integer nano-USD. The display price is the *charged* price,
//! in integer **nano-USD per million tokens** (USD 1 per million tokens is `1000000000`), which
//! a deployment writes from the same price file as the collector's table, so the two cannot differ.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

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
}

/// The catalogue port.
pub trait Catalogue: Send + Sync {
    /// Every model, in a stable order.
    fn models(&self) -> Vec<Arc<ModelEntry>>;
    /// One model by the name a caller used.
    fn model(&self, id: &str) -> Option<Arc<ModelEntry>>;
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

/// A stride coprime with 100: slot `n * STRIDE % 100` visits every slot from 0 to 99 once in any 100 calls, so the
/// upstreams of a model take turns instead of serving their shares in blocks.
const STRIDE: u64 = 37;

/// The upstreams of one model, each as a ready catalogue entry, and where each one's slots end.
#[derive(Debug)]
struct Weighted {
    entries: Vec<Arc<ModelEntry>>,
    /// `ends[i]` is the sum of the weights up to and including upstream `i`; the last is 100.
    ends: Vec<u32>,
    calls: AtomicU64,
}

impl Weighted {
    fn pick(&self) -> Arc<ModelEntry> {
        let n = self.calls.fetch_add(1, Ordering::Relaxed);
        // `% 100` keeps the slot below 100, so it fits in a u32.
        let slot = u32::try_from(n.wrapping_mul(STRIDE) % 100).unwrap_or(0);
        let index = self.ends.iter().position(|end| slot < *end).unwrap_or(0);
        Arc::clone(&self.entries[index])
    }
}

/// The catalogue the configuration file describes.
#[derive(Debug)]
pub struct ConfigCatalogue {
    models: BTreeMap<String, Arc<ModelEntry>>,
    weighted: BTreeMap<String, Weighted>,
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
            weighted: BTreeMap::new(),
        }
    }

    /// Serve the models named in `upstreams` from several providers, each upstream its weight's share of the calls.
    /// Over any 100 calls on one replica, each upstream serves exactly its weight. The file's rules make the weights
    /// of a model sum to 100; an id that names no model, or a list whose weights do not sum to 100, is ignored.
    #[must_use]
    pub fn with_upstreams(mut self, upstreams: BTreeMap<String, Vec<Upstream>>) -> Self {
        for (id, list) in upstreams {
            let Some(base) = self.models.get(&id) else {
                continue;
            };
            let mut end = 0;
            let mut ends = Vec::with_capacity(list.len());
            let mut entries = Vec::with_capacity(list.len());
            for upstream in &list {
                end += upstream.weight;
                ends.push(end);
                let mut entry = ModelEntry::clone(base);
                entry.provider.clone_from(&upstream.provider);
                entry.provider_model.clone_from(&upstream.provider_model);
                entries.push(Arc::new(entry));
            }
            if end == 100 {
                self.weighted.insert(
                    id,
                    Weighted {
                        entries,
                        ends,
                        calls: AtomicU64::new(0),
                    },
                );
            }
        }
        self
    }
}

impl Catalogue for ConfigCatalogue {
    fn models(&self) -> Vec<Arc<ModelEntry>> {
        self.models.values().cloned().collect()
    }

    fn model(&self, id: &str) -> Option<Arc<ModelEntry>> {
        match self.weighted.get(id) {
            Some(weighted) => Some(weighted.pick()),
            None => self.models.get(id).cloned(),
        }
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
        }
    }

    fn upstream(provider: &str, weight: u32) -> Upstream {
        Upstream {
            provider: provider.to_owned(),
            provider_model: format!("{provider}-model"),
            weight,
        }
    }

    #[test]
    fn each_upstream_serves_its_weight_of_every_hundred_calls() {
        let catalogue = ConfigCatalogue::new(vec![entry("sonnet"), entry("plain")]).with_upstreams(
            BTreeMap::from([(
                "sonnet".to_owned(),
                vec![upstream("a", 50), upstream("b", 30), upstream("c", 20)],
            )]),
        );
        for _ in 0..3 {
            let mut served = BTreeMap::<String, u32>::new();
            for _ in 0..100 {
                let model = catalogue.model("sonnet").expect("listed");
                assert_eq!(model.id, "sonnet");
                assert_eq!(model.provider_model, format!("{}-model", model.provider));
                *served.entry(model.provider.clone()).or_default() += 1;
            }
            assert_eq!(
                served,
                BTreeMap::from([
                    ("a".to_owned(), 50),
                    ("b".to_owned(), 30),
                    ("c".to_owned(), 20)
                ])
            );
        }
        // A model with one provider is untouched, and the list names each model once.
        assert_eq!(catalogue.model("plain").expect("listed").provider, "first");
        assert_eq!(catalogue.models().len(), 2);
    }

    #[test]
    fn the_upstreams_take_turns() {
        let catalogue = ConfigCatalogue::new(vec![entry("m")]).with_upstreams(BTreeMap::from([(
            "m".to_owned(),
            vec![upstream("a", 50), upstream("b", 50)],
        )]));
        let first: Vec<String> = (0..10)
            .map(|_| catalogue.model("m").expect("listed").provider.clone())
            .collect();
        assert!(
            first.iter().any(|p| p == "a") && first.iter().any(|p| p == "b"),
            "{first:?}"
        );
    }

    #[test]
    fn weights_that_do_not_sum_to_100_are_ignored() {
        let catalogue = ConfigCatalogue::new(vec![entry("m")]).with_upstreams(BTreeMap::from([(
            "m".to_owned(),
            vec![upstream("a", 60), upstream("b", 30)],
        )]));
        for _ in 0..20 {
            assert_eq!(catalogue.model("m").expect("listed").provider, "first");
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
}
