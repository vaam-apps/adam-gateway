//! What a call used: token counts read from a provider's answer (ADR-0058). **The gateway does not
//! price a call.** Cost is the OpenTelemetry Collector's job, in integer nano-USD, from these counts;
//! no price or currency is in this crate's request path.

use serde_json::Value;

/// A count above this is not a token count: the provider is lying or broken, and no usage is
/// reported from it (`llm_usage_missing_total` counts it). Ten million is far above any context
/// window, and it is the bound the collector's integer arithmetic is designed for (ADR-0058,
/// "The collector prices").
const MAX_TOKENS: u64 = 10_000_000;

/// Token counts of one call, as the provider reported them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens, cached ones included.
    pub input_tokens: u64,
    /// Output tokens, reasoning tokens included.
    pub output_tokens: u64,
    /// `input + output`, or the provider's own total.
    pub total_tokens: u64,
    /// Input tokens the provider served from its cache (never above `input_tokens`).
    pub cached_tokens: u64,
    /// Input tokens the provider wrote to its cache on this call, which it prices apart from plain input
    /// (Anthropic's `cache_creation_input_tokens`, OpenAI's and OpenRouter's `cache_write_tokens`). Part of
    /// `input_tokens`, like `cached_tokens`, and never more than `input_tokens - cached_tokens`. Zero when the
    /// provider reports none.
    pub cache_write_tokens: u64,
    /// The part of `output_tokens` spent on reasoning. `None` when the provider did not say: that
    /// is not zero. llama.cpp's `/v1/responses` omits `output_tokens_details` and sends the reasoning
    /// as text (`reasoning` item, `response.reasoning_text.delta`), which carries no token count
    /// (verified 2026-11-30, `tools/server/server-task.cpp` at `master`, `to_json_oaicompat_resp*`).
    pub reasoning_tokens: Option<u64>,
    /// Whether a count the provider gave could not be read (negative, not a whole number, too large): the numbers above are then
    /// what was left, and the platform charges them as it always did. A call on a person's own key reads it as "no count" and is
    /// counted by its estimate instead, so a bad count can never lower what the cap has booked.
    pub unreadable: bool,
}

fn count(value: &Value, path: &[&str]) -> Option<u64> {
    let mut at = value;
    for key in path {
        at = at.get(*key)?;
    }
    // `as_u64` is `None` for a float or a negative: such a count is not a token count.
    at.as_u64().filter(|tokens| *tokens <= MAX_TOKENS)
}

/// Whether the named member is there and is not a count that can be read.
pub(crate) fn is_unreadable(usage: &Value, names: &[&str]) -> bool {
    names.iter().any(|name| match usage.get(*name) {
        None | Some(Value::Null) => false,
        Some(value) => value.as_u64().is_none_or(|n| n > MAX_TOKENS),
    })
}

impl Usage {
    /// Read the `usage` object of an OpenAI Responses answer (`input_tokens`, `output_tokens`,
    /// `input_tokens_details.cached_tokens`, `output_tokens_details.reasoning_tokens`). `None` when it
    /// names neither an input nor an output count: nothing can be billed from it.
    #[must_use]
    pub fn from_openai(usage: &Value) -> Option<Self> {
        let input = count(usage, &["input_tokens"]);
        let output = count(usage, &["output_tokens"]);
        if input.is_none() && output.is_none() {
            return None;
        }
        let (input, output) = (input.unwrap_or(0), output.unwrap_or(0));
        let cached = count(usage, &["input_tokens_details", "cached_tokens"])
            .unwrap_or(0)
            .min(input);
        // OpenRouter's Responses usage names `input_tokens_details.cache_write_tokens`; OpenAI's own is *unverified*.
        let written = count(usage, &["input_tokens_details", "cache_write_tokens"]).unwrap_or(0);
        let reasoning = count(usage, &["output_tokens_details", "reasoning_tokens"]);
        Some(Self {
            input_tokens: input,
            output_tokens: output,
            total_tokens: count(usage, &["total_tokens"]).unwrap_or(input + output),
            cached_tokens: cached,
            cache_write_tokens: written.min(input - cached),
            reasoning_tokens: reasoning.map(|r| r.min(output)),
            unreadable: is_unreadable(usage, &["input_tokens", "output_tokens", "total_tokens"])
                || usage.get("unreadable") == Some(&Value::Bool(true)),
        })
    }
}

impl Usage {
    /// Read the `usage` object of a Chat Completions answer or stream chunk: `prompt_tokens`,
    /// `completion_tokens`, `total_tokens`, `prompt_tokens_details.cached_tokens` (Together may put
    /// `cached_tokens` at the top of `usage` instead) and `completion_tokens_details.reasoning_tokens`
    /// (field names *verified* 2026-12-02 in each provider's docs, see ADR-0058). `None` when it names
    /// neither an input nor an output count.
    #[must_use]
    pub fn from_chat(usage: &Value) -> Option<Self> {
        let input = count(usage, &["prompt_tokens"]);
        let output = count(usage, &["completion_tokens"]);
        if input.is_none() && output.is_none() {
            return None;
        }
        let (input, output) = (input.unwrap_or(0), output.unwrap_or(0));
        let cached = count(usage, &["prompt_tokens_details", "cached_tokens"])
            .or_else(|| count(usage, &["cached_tokens"]))
            .unwrap_or(0);
        let reasoning = count(usage, &["completion_tokens_details", "reasoning_tokens"]);
        // OpenAI, OpenRouter and DeepInfra name it `prompt_tokens_details.cache_write_tokens`. That it is
        // part of `prompt_tokens` is the shape of the other `prompt_tokens_details` fields; *unverified* for each.
        let written = count(usage, &["prompt_tokens_details", "cache_write_tokens"]).unwrap_or(0);
        let cached = cached.min(input);
        Some(Self {
            input_tokens: input,
            output_tokens: output,
            total_tokens: count(usage, &["total_tokens"]).unwrap_or(input + output),
            cached_tokens: cached,
            cache_write_tokens: written.min(input - cached),
            reasoning_tokens: reasoning.map(|r| r.min(output)),
            unreadable: is_unreadable(
                usage,
                &["prompt_tokens", "completion_tokens", "total_tokens"],
            ),
        })
    }

    /// This usage as a Responses `usage` object. An unknown reasoning count is left out, not zero. A cache-write count
    /// is carried as `input_tokens_details.cache_write_tokens` (the name OpenRouter's Responses usage uses, and the one
    /// `from_openai` reads back), so the usage record of a translated call shows it. No write, no key.
    #[must_use]
    pub fn to_responses_json(&self) -> Value {
        let mut value = serde_json::json!({
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "total_tokens": self.total_tokens,
            "input_tokens_details": {"cached_tokens": self.cached_tokens},
        });
        if self.cache_write_tokens > 0 {
            value["input_tokens_details"]["cache_write_tokens"] =
                serde_json::json!(self.cache_write_tokens);
        }
        if let Some(reasoning) = self.reasoning_tokens {
            value["output_tokens_details"] = serde_json::json!({"reasoning_tokens": reasoning});
        }
        // Only a count that could not be read says so, and only so that a call on a person's own key can tell it from a small one.
        if self.unreadable {
            value["unreadable"] = serde_json::json!(true);
        }
        value
    }
}

/// What an answer says about itself, apart from its text: the usage, and the few identifying fields
/// the GenAI conventions ask for. **No content is ever read into this**: a message, a tool call or a
/// prompt has no field here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseMeta {
    /// Token counts, when the provider gave them.
    pub usage: Option<Usage>,
    /// The provider's id for the completion (`gen_ai.response.id`).
    pub id: Option<String>,
    /// The model that answered (`gen_ai.response.model`).
    pub model: Option<String>,
    /// Why generation stopped (`gen_ai.response.finish_reasons`), in the spec's words.
    pub finish_reasons: Vec<String>,
    /// The service tier that served it (`gen_ai.response.service_tier`).
    pub service_tier: Option<String>,
    /// The id the call is debited under (`billing_id`), set by the gateway on the answer's last event, never read from
    /// a provider: the front doors write it into their `usage`.
    pub billing_id: Option<String>,
}

fn short(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| v.len() <= 256)
        .map(str::to_owned)
}

impl ResponseMeta {
    /// Fold in what another event of the same answer said: its usage wins, its identifying fields
    /// replace those that were already there, its finish reasons follow.
    pub fn merge(&mut self, other: &ResponseMeta) {
        if other.usage.is_some() {
            self.usage = other.usage;
        }
        self.id = other.id.clone().or_else(|| self.id.take());
        self.model = other.model.clone().or_else(|| self.model.take());
        self.service_tier = other
            .service_tier
            .clone()
            .or_else(|| self.service_tier.take());
        self.billing_id = other.billing_id.clone().or_else(|| self.billing_id.take());
        self.finish_reasons
            .extend(other.finish_reasons.iter().cloned());
    }

    /// Read a whole answer body.
    #[must_use]
    pub fn from_body(body: &[u8]) -> Self {
        let mut meta = Self::default();
        if let Ok(value) = serde_json::from_slice::<Value>(body) {
            meta.absorb(&value);
        }
        meta
    }

    /// Fold in one JSON object of an answer: the whole body, or one
    /// Responses event (whose `response` object carries the fields).
    pub fn absorb(&mut self, value: &Value) {
        let object = value
            .get("response")
            .filter(|r| r.is_object())
            .unwrap_or(value);
        if let Some(usage) = object
            .get("usage")
            .filter(|u| u.is_object())
            .and_then(Usage::from_openai)
        {
            self.usage = Some(usage);
        }
        self.id = short(object, "id").or_else(|| self.id.take());
        self.model = short(object, "model").or_else(|| self.model.take());
        self.service_tier = short(object, "service_tier").or_else(|| self.service_tier.take());
        // The final `status`, mapped to the spec's words.
        match object.get("status").and_then(Value::as_str) {
            Some("completed") => {
                let tool_call =
                    object
                        .get("output")
                        .and_then(Value::as_array)
                        .is_some_and(|items| {
                            items.iter().any(|i| {
                                i.get("type").and_then(Value::as_str) == Some("function_call")
                            })
                        });
                self.finish_reasons
                    .push(if tool_call { "tool_calls" } else { "stop" }.to_owned());
            }
            Some("incomplete") => {
                let reason = object
                    .get("incomplete_details")
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str);
                self.finish_reasons.push(
                    match reason {
                        Some("max_output_tokens") => "length",
                        Some("content_filter") => "content_filter",
                        _ => "incomplete",
                    }
                    .to_owned(),
                );
            }
            Some("failed") => self.finish_reasons.push("error".to_owned()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_responses_usage_is_read() {
        let usage = json!({"input_tokens": 120, "output_tokens": 40, "total_tokens": 160,
            "input_tokens_details": {"cached_tokens": 100}, "output_tokens_details": {"reasoning_tokens": 25}});
        assert_eq!(
            Usage::from_openai(&usage),
            Some(Usage {
                unreadable: false,
                input_tokens: 120,
                output_tokens: 40,
                total_tokens: 160,
                cached_tokens: 100,
                cache_write_tokens: 0,
                reasoning_tokens: Some(25)
            })
        );
    }

    #[test]
    fn a_responses_cache_write_count_is_read_when_the_provider_names_it() {
        let usage = json!({"input_tokens": 100, "output_tokens": 5,
            "input_tokens_details": {"cached_tokens": 10, "cache_write_tokens": 20}});
        assert_eq!(
            Usage::from_openai(&usage)
                .expect("usage")
                .cache_write_tokens,
            20
        );
    }

    #[test]
    fn a_cache_write_count_survives_the_responses_rendering_and_none_is_invented() {
        let usage = Usage::from_chat(&json!({"prompt_tokens": 100, "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 30}}))
        .expect("usage");
        let rendered = usage.to_responses_json();
        assert_eq!(rendered["input_tokens_details"]["cache_write_tokens"], 30);
        assert_eq!(Usage::from_openai(&rendered), Some(usage));
        let none = Usage::from_chat(&json!({"prompt_tokens": 100, "completion_tokens": 5}))
            .expect("usage")
            .to_responses_json();
        assert!(
            none["input_tokens_details"]
                .get("cache_write_tokens")
                .is_none()
        );
    }

    #[test]
    fn a_chat_cache_write_count_is_read_and_bounded_by_the_uncached_input() {
        let usage = json!({"prompt_tokens": 100, "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 30}});
        let usage = Usage::from_chat(&usage).expect("usage");
        assert_eq!((usage.cached_tokens, usage.cache_write_tokens), (60, 30));
        let wild = json!({"prompt_tokens": 100, "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 90}});
        assert_eq!(
            Usage::from_chat(&wild).expect("usage").cache_write_tokens,
            40
        );
        assert_eq!(
            Usage::from_chat(&json!({"prompt_tokens": 1, "completion_tokens": 1}))
                .expect("usage")
                .cache_write_tokens,
            0
        );
    }

    #[test]
    fn a_count_that_is_not_a_whole_number_is_not_billed() {
        assert_eq!(
            Usage::from_openai(&json!({"input_tokens": 1.5, "output_tokens": -3})),
            None
        );
        assert_eq!(Usage::from_openai(&json!({"input_tokens": u64::MAX})), None);
        assert_eq!(Usage::from_openai(&json!({})), None);
    }

    #[test]
    fn cached_never_exceeds_input_nor_reasoning_output() {
        let usage = json!({"input_tokens": 10, "output_tokens": 5,
            "input_tokens_details": {"cached_tokens": 99}, "output_tokens_details": {"reasoning_tokens": 99}});
        let usage = Usage::from_openai(&usage).expect("usage");
        assert_eq!((usage.cached_tokens, usage.reasoning_tokens), (10, Some(5)));
    }

    // Shaped from llama.cpp's `to_json_oaicompat_resp` and `..._stream` (verified 2026-11-30, source
    // `tools/server/server-task.cpp` on `master`): the answers carry no `output_tokens_details`, and
    // the reasoning is text, not a count. The values are made up; the shape is the server's.
    const LLAMACPP_BODY: &str = include_str!("../tests/fixtures/llamacpp-responses.json");
    const LLAMACPP_STREAM: &str = include_str!("../tests/fixtures/llamacpp-responses-stream.sse");

    #[test]
    fn a_missing_reasoning_count_is_unknown_not_zero() {
        let meta = ResponseMeta::from_body(LLAMACPP_BODY.as_bytes());
        let usage = meta.usage.expect("usage");
        assert_eq!((usage.output_tokens, usage.reasoning_tokens), (64, None));
        // An explicit zero stays a zero.
        let zero = json!({"input_tokens": 1, "output_tokens": 2,
            "output_tokens_details": {"reasoning_tokens": 0}});
        assert_eq!(
            Usage::from_openai(&zero).expect("usage").reasoning_tokens,
            Some(0)
        );
    }

    #[test]
    fn a_llamacpp_stream_completes_with_unknown_reasoning() {
        let mut meta = ResponseMeta::default();
        for block in LLAMACPP_STREAM.split("\n\n") {
            if let Some(data) = block.lines().find_map(|l| l.strip_prefix("data: ")) {
                meta.absorb(&serde_json::from_str(data).expect("json"));
            }
        }
        let usage = meta.usage.expect("usage from response.completed");
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.reasoning_tokens
            ),
            (18, 64, None)
        );
    }
}
