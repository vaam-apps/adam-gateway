# The Anthropic Messages API on the model gateway

adam-gateway serves Anthropic's Messages API at `POST /anthropic/v1/messages`, and Anthropic's model list at
`GET /anthropic/v1/models`. A client built on an Anthropic SDK sets its base URL to `{gateway}/anthropic`. It can then call any model of
the gateway's catalogue, whatever wire that model's provider speaks.

One prefix per wire: the OpenAI-compatible surface is under `/openai/v1`, this one under `/anthropic/v1`, and any other
wire gets its own. The gateway's design is ADR-0058 (see [AGENTS.md](../AGENTS.md) for where the decisions are kept).

This page is reference. The code is `crates/adam-gateway/src/messages.rs`.

## How a call goes

The Messages front door adds a translation at the edge of the gateway, not a second path:

1. The edge's stamp names the caller. A request without it is a `401`, whatever its body.
2. The Messages request becomes a Responses request, the gateway's one internal request.
3. From there the call takes the same steps as `POST /openai/v1/responses`. They are the catalogue, the effort check, the
   provider, the balance check, the provider call, the usage record and the metrics.
4. The provider's events come back as Anthropic's stream events, or folded into one `Message` when the caller did not
   stream.

The gateway always calls the provider streamed, so a whole answer and a streamed one read the same events.

## Routes

| Route | Identity | Answer |
|---|---|---|
| `POST /anthropic/v1/messages` | The edge's stamp | A `Message` as JSON, or Anthropic's SSE events with `stream: true` |
| `GET /anthropic/v1/models` | None, like `/v1/models` | The catalogue as Anthropic's model list |
| `GET /anthropic/v1/models/{id}` | None | One catalogue entry as Anthropic's `ModelInfo` |

The gateway reads no `x-api-key`, `anthropic-version` or `anthropic-beta` header. The edge authenticates the caller,
and the gateway sends its own version header to an Anthropic provider.

## The request

Each Messages field maps to a Responses field, or the gateway applies it, or it is dropped, or the call is refused with
`400 invalid_request_error`.

| Messages field | What the gateway does |
|---|---|
| `model` | Looked up in the catalogue. An unknown model is `404 not_found_error` |
| `max_tokens` | Required. Sent as `max_output_tokens`. `0` is refused |
| `system`, a string or text blocks | Sent as `instructions`, the blocks joined by a blank line |
| `messages` | Sent as Responses `input` items, in order (see below) |
| `temperature`, `top_p` | Sent as they are |
| `stop_sequences` | Applied by the gateway to the answer's text (see below). At most 16, each 1 to 256 bytes |
| `stream` | Chooses the answer's form. The provider call is always streamed |
| `tools` | A custom tool (`name`, `description`, `input_schema`) becomes a function tool with `parameters`. `strict` is false unless the tool sets it |
| `tool_choice` | `auto`, `any`, `none` and `tool` become `auto`, `required`, `none` and a named function. `disable_parallel_tool_use: true` becomes `parallel_tool_calls: false` |
| `thinking` | `enabled` or `adaptive` asks the provider for its reasoning text (`reasoning.summary: auto`). `display: omitted` hides it. `disabled` and `between_tools` ask for nothing |
| `output_config.effort` | Sent as `reasoning.effort`. A model whose catalogue entry lists efforts refuses another, as on `/openai/v1/responses` |
| `metadata`, `top_k`, `service_tier`, `speed`, `cache_control`, `inference_geo`, `diagnostics` | Dropped |
| `output_config.format`, `container`, `mcp_servers`, `context_management` | Refused |

The gateway also sends `store: false`: a Messages caller holds its own conversation, so nothing is kept upstream.

### Content blocks

| Block | Role | Becomes |
|---|---|---|
| `text` | user, assistant | `input_text` or `output_text` in a message item |
| `image`, base64 or URL | user | `input_image`, a base64 image as a `data:` URL |
| `tool_use` | assistant | A `function_call` item; `input` is sent as the JSON string `arguments` |
| `tool_result` | user | A `function_call_output` item; text content is joined by newlines |
| `thinking`, `redacted_thinking` | assistant | Dropped |
| `document`, `search_result`, server tool blocks, an image inside a `tool_result` | any | Refused |

A message in `messages` with role `system` adds its text to the instructions. Blocks keep their order: text before a
`tool_use` goes in a message item before the `function_call` item.

`cache_control` on a block is ignored, so the gateway asks no provider to cache. `is_error` on a `tool_result` is not
carried: the Responses wire has no place for it, so the model sees only the text.

## The answer

A whole answer is a `Message`:

```json
{
  "id": "msg_4f0c...",
  "type": "message",
  "role": "assistant",
  "model": "the-catalogue-id",
  "content": [{"type": "text", "text": "the answer"}],
  "stop_reason": "end_turn",
  "stop_sequence": null,
  "usage": {"input_tokens": 600, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 400, "output_tokens": 500}
}
```

- `id` is the gateway's own, `msg_` and a UUID. `model` is the catalogue id the caller used.
- `content` holds `text` and `tool_use` blocks in the order the model wrote them. A `thinking` block comes first when
  the caller asked for thinking and the provider returned reasoning text. Its `signature` is empty: only Anthropic can
  sign one.
- A `tool_use` block's `input` is the model's arguments as an object. Arguments that are not a JSON object become `{}`.

`stop_reason` comes from how the answer ended:

| The answer | `stop_reason` |
|---|---|
| Finished, with a tool call | `tool_use` |
| Finished | `end_turn` |
| Out of output tokens or context | `max_tokens` |
| Stopped by a content filter | `refusal` |
| Cut by a stop sequence | `stop_sequence`, and `stop_sequence` names it |

### Usage

Anthropic's `input_tokens` leaves out the cache reads and writes. The gateway keeps one input count, so it splits it
back for the caller:

- `input_tokens` is the input minus the cached and the written tokens;
- `cache_read_input_tokens` is the cached tokens;
- `cache_creation_input_tokens` is the tokens written to the cache;
- `output_tokens` is the output, reasoning included;
- `output_tokens_details.thinking_tokens` is the reasoning count, only when the provider gave one;
- `billing_id` is the id the call is debited under, so the ledger's events for it are `<billing_id>:<meter>`
  ([DEBIT.md](../crates/adam-gateway/DEBIT.md)). A streamed answer has it in the `usage` of the last `message_delta`. A call that
  was not metered or not debited has no `billing_id` (the field is left out, not `null`).

A provider that reports no count gives zeros here. The usage record then has no row, and `llm_usage_missing_total`
counts the call, as on `/openai/v1/responses`.

## The stream

With `stream: true` the answer is `text/event-stream`, with `Cache-Control: no-cache` and `X-Accel-Buffering: no`. Each
event has an `event:` line that names its `type`, then a `data:` line with the JSON. The order is Anthropic's:

1. `message_start`, with an empty `content` and zero counts, then a `ping`.
2. Each content block: `content_block_start`, its deltas, `content_block_stop`. A block's `index` is its place in the
   final `content`.
3. One `message_delta` with `stop_reason`, `stop_sequence` and the full `usage`.
4. `message_stop`.

```text
event: message_start
data: {"type":"message_start","message":{"id":"msg_4f0c...","type":"message","role":"assistant","content":[],"model":"m","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}}

event: ping
data: {"type":"ping"}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"the answer"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":600,"cache_creation_input_tokens":0,"cache_read_input_tokens":400,"output_tokens":500}}

event: message_stop
data: {"type":"message_stop"}
```

The deltas are `text_delta`, `thinking_delta` and `input_json_delta`. The gateway's providers hand over a tool call
whole, so a `tool_use` block carries its input in one `input_json_delta`. A `ping` goes after 15 seconds of silence.

The counts come in `message_delta`, not in `message_start`, because most providers count at the end. Anthropic's
`message_delta` usage may carry the input and cache counts (the SDK's `MessageDeltaUsage` has them).

### A failure in the stream

When the provider fails after the stream began, the last event is `error`, and no `message_stop` follows:

```text
event: error
data: {"type":"error","error":{"type":"api_error","message":"The provider failed the call."}}
```

A provider that stops answering within its read timeout gives `timeout_error`. A provider that closes the stream early,
or an answer the gateway cannot read, gives `api_error`. Without `stream`, the same failure is a `502` with
`api_error`, or a `504` with `timeout_error`.

## Stop sequences

The gateway applies `stop_sequences` itself, because the Responses wire has no field for them. It holds back the end of
the text that could start a sequence, so a sequence split across two deltas is found. At the first match it sends the
text before the sequence, closes the block and drops the rest of the answer's content.

The provider does not stop: the gateway reads its stream to the end, so the usage record holds the provider's own
count. The caller waits for that end before `message_delta`, and the call bills every token the model wrote.

## Errors

Every refusal is Anthropic's error body, with the same status as on `/openai/v1/responses`. `error.type` follows Anthropic's
table. The gateway's own code is in `error.details.error_code`, where Anthropic puts a code that names one cause:

```json
{"type": "error", "error": {"type": "billing_error", "message": "The account's balance is spent. Add credit to continue.", "details": {"error_code": "budget_exhausted"}}}
```

| Case | Status | `error.type` | `error_code` |
|---|---|---|---|
| No edge identity | 401 | `authentication_error` | `missing_identity` |
| Not a Messages request, or a field the gateway refuses | 400 | `invalid_request_error` | `invalid_request` |
| A model the catalogue does not hold | 404 | `not_found_error` | `model_not_found` |
| A reasoning effort the model does not list | 400 | `invalid_request_error` | `reasoning_effort_not_supported` |
| The balance is spent | 402 | `billing_error` | `budget_exhausted` |
| The balance cannot be read, with the budget enforced | 503 | `api_error` | `budget_unavailable` |
| The provider cannot be reached | 502 | `api_error` | `provider_unavailable` |
| The provider timed out | 504 | `timeout_error` | `provider_timeout` |
| The provider's own error, such as a 429 | Its status | From the status | None; the provider's message is kept |

A status that Anthropic's table does not list is `invalid_request_error` below 500 and `api_error` from 500.

## Usage records and metrics

A call through this front door writes the same usage record as `/openai/v1/responses`. Only `operation` differs: it is
`messages`. The provider call is the same Responses call, so the GenAI span, the GenAI metrics, the budget metric and
`llm_usage_missing_total` are the same too. A caller that leaves in the middle of a stream is metered as on
`/openai/v1/responses`. A refused call is not metered.

## The model list

`GET /anthropic/v1/models` lists the catalogue in its stable order (by id), in Anthropic's list shape: `data`,
`has_more`, `first_id` and `last_id`. It takes `limit` (1 to 1000, 20 by default), `after_id` and `before_id`. An id
the catalogue does not hold is a `404`.

Each entry is a `ModelInfo`:

| Field | Value |
|---|---|
| `type` | `model` |
| `id` | The catalogue id |
| `display_name` | The catalogue's `name` |
| `created_at` | The catalogue's `created`, as RFC 3339 |
| `lifecycle` | `active` |
| `max_input_tokens` | `context_length` |
| `max_tokens` | `max_completion_tokens` |
| `capabilities`, `deprecated_at`, `retires_at`, `line` | `null`: the catalogue does not hold them |

## What is not supported

- Prompt caching: `cache_control` is dropped. A provider may still cache on its own, and its reads and writes are
  reported.
- Batches (`/v1/messages/batches`), token counting (`/v1/messages/count_tokens`) and the Files API.
- Server tools (web search, web fetch, code execution, bash, text editor, computer use), MCP servers, containers, skills
  and context management.
- Structured output (`output_config.format`).
- Extended thinking as Anthropic signs it. Reasoning text comes back as a `thinking` block with an empty signature.
  A thinking block sent back is dropped. `budget_tokens` is not carried; `output_config.effort` is.
- Citations, documents (PDF and text) and search results.
- `top_k` and `metadata.user_id`, which are dropped.
- The compact stream (`Accept: application/cbor-seq`). Callers that want it use `/openai/v1/responses`.
- `pause_turn` and `model_context_window_exceeded` as stop reasons: a context overflow is `max_tokens`.

## Sources

Anthropic's facts were read on 2026-12-03 and are *verified* unless marked:

- the request, its content blocks and its tool types: <https://platform.claude.com/docs/en/api/messages>;
- the event flow, `ping`, the `error` event and the delta types: <https://platform.claude.com/docs/en/build-with-claude/streaming>;
- the error body, the status table and `error.details.error_code`: <https://platform.claude.com/docs/en/api/errors>;
- the `Message` fields, the stop reasons and the usage fields: the Python SDK's `types/message.py`, `stop_reason.py`,
  `usage.py` and `message_delta_usage.py` at `main`, <https://github.com/anthropics/anthropic-sdk-python/tree/main/src/anthropic/types>;
- the model list: <https://platform.claude.com/docs/en/api/models/list>.

*Unverified*:

- that an SDK reads the input and cache counts from `message_delta` when `message_start` gave zeros. Its type has
  the fields; its accumulator was not read;
- that Responses' `strict` defaults to true on every provider;
- how each provider treats an assistant message that ends `messages` (Anthropic's prefill).
