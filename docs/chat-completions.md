# The legacy Chat Completions API on the model gateway

**This API is legacy.** adam-gateway serves OpenAI's Chat Completions wire at `POST /openai/v1/chat/completions` for clients that
still speak it. The owner's decision of 2026-12-04 is to serve it as soon as possible for legacy clients, and to mark it legacy
everywhere. New clients use the Responses API, `POST /openai/v1/responses`, which is its successor.

This page is reference. The code is `crates/adam-gateway/src/completions.rs`. The gateway's design is ADR-0058 (see
[AGENTS.md](../AGENTS.md) for where the decisions are kept).

## How the route says it is legacy

Every answer of the route has these two headers: a success, a stream, a refusal, a body that is too large, a call the signed-agent
path refused.

| Header | Value | Meaning |
|---|---|---|
| `Deprecation` | `@1796342400` | RFC 9745's form: `@` and Unix seconds. The date is 2026-12-04T00:00:00Z, the owner's decision |
| `Link` | `</openai/v1/responses>; rel="successor-version"` | The Responses route. The path follows `listen.basePath` and `surfaces.openai.basePath` as configured |

The usage event's `operation` is `chat_completions_legacy`, not `responses`, so a dashboard shows who still uses the route. The token
counts, the model, the provider and the debit are the same as for a Responses call.

## How a call goes

The route adds a translation at the edge of the gateway, not a second path:

1. The edge's stamp names the caller. A request without it is a `401`, whatever its body.
2. The Chat request becomes a Responses request, the gateway's one internal request.
3. From there the call takes the same steps as `POST /openai/v1/responses`: the catalogue, the effort check, the provider, the rate
   limits, the balance check, the provider call, the usage record, the debit and the metrics.
4. The provider's events come back as `chat.completion.chunk` SSE ending with `data: [DONE]`, or folded into one `chat.completion`
   when the caller did not stream.

The gateway always calls the provider streamed. Any provider serves the route, whatever wire it speaks (see
[the adapter matrix](adapter-matrix.md)).

The route is stateless. The gateway keeps no completion, and it sends `store: false` to the provider.

## The request

Each field is mapped, ignored for a stated reason, or refused with `400` and a stable `error.code`. The error body is OpenAI's:
`{"error": {"message", "type": "invalid_request_error", "param", "code"}}`. `param` names the field. The message never repeats a value.

### Mapped

| Chat field | What the gateway does |
|---|---|
| `model` | Looked up in the catalogue. An unknown model is `404` `model_not_found` |
| `messages` | Sent as Responses `input` items, in order (see below). Required, not empty |
| `stream` | Chooses the answer's form. The provider call is always streamed |
| `stream_options.include_usage` | `true` adds the last chunk, with the usage and an empty `choices`. Only with `stream: true` |
| `max_completion_tokens`, `max_tokens` | Sent as `max_output_tokens`. A whole number above 0. If both are set they must be equal |
| `temperature`, `top_p` | Sent as they are |
| `stop` | A string or up to 4 strings, each 1 to 256 bytes. The Responses API has no `stop`, so the gateway cuts the answer's text itself. The call is still metered from the provider's own count |
| `tools` | Function tools only. `function.name`, `description` and `parameters` become a function tool. `strict` is false unless the tool sets it, as in Chat Completions |
| `tool_choice` | `none`, `auto`, `required` and `{"type": "function", "function": {"name"}}` |
| `parallel_tool_calls` | Sent as it is |
| `response_format` | `text` asks for nothing. `json_object` becomes `text.format` `json_object`. `json_schema` becomes `text.format` `json_schema` with its `name`, `schema`, `strict` and `description` |
| `reasoning_effort` | Sent as `reasoning.effort`, with `reasoning.summary: auto` so the reasoning text comes back (not for `none`). A model whose catalogue entry lists efforts refuses another, as on `/openai/v1/responses` For a model whose entry has a table of budgets, the effort also sets `thinking_budget_tokens` upstream ([the adapter matrix](adapter-matrix.md#effort-budgets)) |
| `user` | Sent as `user`. A string of at most 256 bytes |

### Messages

| Message | Becomes |
|---|---|
| `system`, `developer` | A message item of that role, in its place. Content is a string or text parts |
| `user` | A message item. Content is a string, or parts of type `text` and `image_url` (its `url` and `detail`) |
| `assistant` | A message item for its text (a `refusal` part is replayed as text), then a `function_call` item for each of its `tool_calls` |
| `tool` | A `function_call_output` item, with `tool_call_id` as its `call_id`. Content is text |

A message field the gateway does not carry is refused as `unknown_parameter`, except `name` (ignored: the Responses API has no
participant name) and, on an assistant message, `refusal` and `reasoning_content` (ignored: the model's earlier reasoning cannot be replayed).

### Ignored

| Field | Why |
|---|---|
| `seed` | The Responses API has no `seed`, and OpenAI calls it best effort, so an answer never depended on it |
| `metadata` | It labels a stored completion, and the gateway keeps none |
| `prompt_cache_key`, `prompt_cache_retention`, `safety_identifier` | Hints that change no answer |
| `n: 1`, `store: false`, `logprobs: false`, `modalities: ["text"]`, `service_tier` of `auto` or `default`, a penalty of `0`, an empty `logit_bias`, and any field set to `null` | They mean the same as leaving the field out |
| `stream_options.include_obfuscation` | The gateway's stream pads nothing |

### Refused

| Code | When |
|---|---|
| `unsupported_parameter` | A field the gateway knows and does not carry: `n` other than 1, `logprobs: true`, `top_logprobs`, `frequency_penalty` and `presence_penalty` other than 0, a non-empty `logit_bias`, `modalities` beyond text, `audio`, `prediction`, `web_search_options`, `verbosity`, `service_tier` other than `auto` or `default`, the deprecated `functions` and `function_call` and the `function` role, tools that are not functions, a `tool_choice` beyond the four forms, a content part of audio or a file |
| `server_state_unsupported` | `previous_response_id`, `conversation`, `background` and `store: true`: the route is stateless, and the caller holds the conversation |
| `unknown_parameter` | A field of no Chat Completions request the gateway knows, at the top of the body, in `stream_options` or in a message |
| `invalid_parameter` | A value of the wrong kind or out of its bounds, `stream_options` without `stream: true`, `messages` empty |

The other refusals are the ones the OpenAI surface already gives, with the same status and code: `401` `missing_identity`, `404`
`model_not_found`, `402` `budget_exhausted`, `503` `budget_unavailable`, `429` `rate_limit_exceeded` with `Retry-After`, and `400`
`invalid_request` for a body that is not JSON or has no `model`. A provider's own error keeps its status and its message. What the gateway logs of it is in [logging.md](logging.md).

## The answer

A streamed answer is SSE, `Content-Type: text/event-stream`, one `data:` line per chunk, and `data: [DONE]` at the end.

| Chunk | What it holds |
|---|---|
| First | `delta: {"role": "assistant", "content": ""}` |
| Text | `delta: {"content": piece}` |
| Reasoning | `delta: {"reasoning_content": piece}`. This is the field DeepSeek, Qwen and OpenRouter use; it is not OpenAI's. Sent whenever the provider sends reasoning text |
| Tool call | `delta: {"tool_calls": [{"index", "id", "type": "function", "function": {"name", "arguments"}}]}`. The gateway's events carry a call whole, so its arguments come in one delta. `index` counts the calls of the answer |
| Last | `delta: {}` and the `finish_reason` |
| Usage | Only with `include_usage`: `choices: []` and `usage`. Every other chunk then has `usage: null` |

A whole answer is one `chat.completion`: `choices[0].message` holds `content` (`null` when there is only a tool call),
`reasoning_content` (a string) when there was reasoning, and `tool_calls`. `usage` is always there.

`reasoning_content` is the reasoning text the provider sent, whatever its wire: a Responses upstream's `reasoning` items
(the `content` text, else the `summary`, one part per line) or its `response.reasoning_text.delta` and
`response.reasoning_summary_text.delta` events, or a Chat Completions upstream's own `reasoning_content`. An answer
without reasoning has no `reasoning_content` key, not `null`. `completion_tokens` includes the reasoning tokens;
`completion_tokens_details.reasoning_tokens` is the provider's own count and is left out when it sent none.

`finish_reason` is `stop`, `length` (the provider ran out of output tokens), `tool_calls` (the answer made a call), or
`content_filter`. A stop sequence is `stop`.

`usage` is `prompt_tokens`, `completion_tokens`, `total_tokens`, `prompt_tokens_details.cached_tokens` and, when the provider
says, `completion_tokens_details.reasoning_tokens`. A call that was metered and debited also has `billing_id`: the id its debit
goes under, so the ledger's events for the call are `<billing_id>:<meter>` ([DEBIT.md](../crates/adam-gateway/DEBIT.md)). A
standard client ignores the field. A streamed answer has it in the usage chunk, so only with `include_usage`. A call that was not
debited has no `billing_id`, not `null`.

A failure after the stream began is one last `data:` line, `{"error": {...}}`, with no `[DONE]`. A failure before any byte, or
for a whole answer, is `502` (`504` for a timeout) with OpenAI's error body.

The gateway writes an SSE comment, `: keep-alive`, after 15 seconds without a chunk. The `id` is `chatcmpl-` and a random id,
`model` is the catalogue id, and `system_fingerprint` and `service_tier` are never sent.

## What the gateway reads

The gateway reads no `Authorization` header: the edge authenticates the caller. Nothing else changes for a call through this
route: the identity, the limits, the balance and the debit are the Responses route's.

## Tests

`crates/adam-gateway/tests/chat_front_door.rs` covers the translation, both answer forms, tool calls, reasoning, the usage chunk,
the refusals, the two headers on every kind of answer, and a call through the edge's identity and the balance gate. The OpenAI
Python and JavaScript SDKs call the route in the [conformance suite](conformance.md).
