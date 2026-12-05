# Input token counts

`POST /openai/v1/responses/input_tokens` takes the body of OpenAI's `responses.input_tokens.count` (`model`, `input`, `instructions`, `tools`, `text`, `reasoning`, `previous_response_id`, `conversation`, `tool_choice`, `parallel_tool_calls`, `truncation`). It answers `{"object": "response.input_tokens", "input_tokens": N}`.

The call needs an identity (401 without) and a model of the catalogue (404 otherwise). It is not metered: it writes no usage event. The per-model rate limits and the balance check do not apply, and it uses up none of the model's rate-limit window.

Who counts depends on the provider:

| Provider | How the count is made |
|---|---|
| Responses | Passed through to `POST {baseUrl}/responses/input_tokens` when the provider lists `supports: [input_tokens]`. Otherwise counted here. |
| Anthropic Messages | The request is translated as a call is and sent to `POST {baseUrl}/messages/count_tokens`. `input_tokens` is mapped back. |
| Gemini | The request is translated as a call is and sent to `POST {baseUrl}/models/{model}:countTokens` as a `generateContentRequest`. `totalTokens` is mapped back. |
| Chat Completions | Counted here. |
| Anthropic on Bedrock | Counted here. |
| Anthropic on Vertex AI | Counted here. Vertex's own count endpoint is not used. |

A provider's own error comes back in OpenAI's error shape, as it does for a model call.

**Counting here.** The gateway uses the tokenizer that the model's catalogue entry names in `countTokenizer` (`o200k_base` or `cl100k_base`), from the `tiktoken-rs` crate, which carries both tables so that nothing is fetched at run time. A model with no `countTokenizer`, whose provider does not count, is refused with 400 `input_tokens_unsupported`, and the message names the model. (`tokenizer` in the same entry is OpenRouter's display field and is unrelated.)

The rules are OpenAI's cookbook rules for chat messages. Each message costs 3 tokens, plus the tokens of its role and of each text in its content. `instructions` is one `system` message. A string `input` is one `user` message. A function call is an `assistant` message of its name and arguments. A function call's output is a `tool` message. Tools and a `json_schema` text format are counted as their compact JSON. The reply adds 3 tokens. Reasoning items count nothing.

**Tolerance.** The local count is an estimate. It is close for text. It is lower than a real call's `usage.input_tokens` by the parts it does not count: `tool_choice`, `reasoning`, `parallel_tool_calls`, `truncation`, and the framing OpenAI adds around tool definitions. Count on a difference of a few tokens for a plain conversation and of a few tens for a request with tools. It is exact only against the cookbook's own formula, which the tests check. A provider's own count (the first three rows) is the provider's figure.

A local count refuses what it cannot count to within that tolerance, with 400 `unsupported_for_model`: images, files and audio parts, `previous_response_id` and `conversation` (the stored conversation is not here), and input items that are not messages, function calls or their outputs.

`providers[].supports` lists the optional Responses endpoints a provider's upstream implements: `input_tokens` and `compact`. The default is none. Only an endpoint a provider lists is called upstream.
