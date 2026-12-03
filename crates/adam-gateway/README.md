# adam-gateway

The model gateway (ADR-0058). This is the **first version, for
tests**: one wire, one kind of provider, no token check of its own (it checks a cloud agent's signature, [below](#signed-agents)).

It serves `POST /openai/v1/responses` (OpenAI's Responses API, streaming or not) and `GET /openai/v1/models`. It also serves Anthropic's
Messages API at `POST /anthropic/v1/messages` and `GET /anthropic/v1/models`, in front of the same providers
(the Anthropic Messages API). A streamed answer is SSE
by default. With `Accept: application/cbor-seq` it is the compact stream of `adam-llm-stream`
(`Another-Stream: llm/1`). That stream sends the header item at once, the first token at once, then a flush at least every 50 ms. `Accept: application/cbor-seq` wins over the body: a call with no `stream`, or with `stream: false`, gets the compact
stream too, and goes upstream streamed. The gateway emits one usage record of facts per metered call. It prices nothing itself: the OpenTelemetry Collector prices the record for the usage pages, and openbilling prices the debit ([the debit](DEBIT.md)).

## Where the surfaces are

Each provider-compatible surface has its own prefix, and no surface sits at the bare root. A prefix sits under the service's base path, `listen.basePath`.

| Surface | Key | Default | Routes |
|---|---|---|---|
| OpenAI-compatible | `surfaces.openai.basePath` | `/openai/v1` | `{prefix}/responses`, `{prefix}/responses/{response_id}`, `{prefix}/responses/{response_id}/input_items`, `{prefix}/models`, `{prefix}/models/{id}` |
| Anthropic Messages | `surfaces.anthropic.basePath` | `/anthropic/v1` | `{prefix}/messages`, `{prefix}/models`, `{prefix}/models/{id}` |

The gateway serves no Gemini-compatible surface. It speaks that wire only to providers, and a `surfaces.gemini` key is refused. A prefix of `/` is refused, and so is the same prefix for two surfaces. The old `/v1/...` paths answer 404, with no alias.

## What works and what does not

| Works now | Not in this version |
|---|---|
| `POST /openai/v1/responses`, JSON and SSE, passed through to an OpenAI-compatible provider; the compact stream on request | Chat Completions and Completions as front doors; files and batches |
| `POST /openai/v1/responses/compact`, passed through to a provider that declares `compact`, else emulated ([compact](#compact)) | The stored-state endpoints, and `input_tokens` |
| `POST /anthropic/v1/messages`, JSON and SSE, translated to the Responses request at the edge; Anthropic's error shape | Prompt caching, server tools, structured output and signed thinking on that front door |
| `POST /openai/v1/responses/input_tokens`: the input tokens of a request, without running the model ([input token counts](#input-token-counts)) | |
| `/openai/v1/models`, `/openai/v1/models/{id}`, `/anthropic/v1/models`, `/anthropic/v1/models/{id}` | |
| Identity from the edge's headers: the verified mark and the account header; a request without them is a 401 | The verifier's realtime |
| A cloud agent's signed call, checked here and billed to its run's account ([signed agents](#signed-agents), off by default) | |
| Usage facts (tokens, model, provider, account, timings) as an OpenTelemetry log record, from a JSON body and from the final stream event | The collector's price table, so a record has no cost yet |
| `llm_streams_active`, `llm_flush_delay_seconds`, `llm_flush_late_total`, the GenAI metrics and spans; `/healthz`, `/readyz` | The load test of the study; key reload |
| Stored responses ([stored responses](#stored-responses), off when `responses.store` is absent): retrieve, delete, input items and `previous_response_id` on any upstream | Streaming a stored response (`stream=true`), background mode and cancel |
| Per-model rate limits, per account and in total ([rate limits](#rate-limits), off when `limits` is absent) | |
| The budget gate: `enforce` asks openbilling's `getAllowed` before every metered call: 402 when refused, 503 `budget_unavailable` when it cannot be read ([the balance check](#the-balance-check)) | mTLS to openbilling |

## Run it

```sh
cargo run -p adam-gateway -- --config crates/adam-gateway/config.example.yaml --check
cargo test -p adam-gateway
```

`config.example.yaml` is the whole configuration and a test reads it. Secrets are `{ file: PATH }`. The process reads no
environment variable but the platform's `HOST` and `PORT`. The default port is 3010. The hosts in the example are
placeholders. A deployment's file names the real ones, and Git holds none.

## Identity

The gateway trusts the headers the edge (ADR-0068)
stamps on a request it verified, and no others. A request is a caller only when two things hold. `identity.verifiedHeader` (default
`x-edge-verified`) is present once with the value `identity.verifiedValue` (default `1`). `identity.accountHeader`
(default `x-account-id`) holds a usable id. The edge sets that header to the value of `x-edge-sub` and removes any a client
sent. The client kind comes from `identity.clientHeader` (default `x-edge-kind`) and rides on the usage record as `azp`.
`Authorization`, `X-Run-Id` and the prompt headers name nobody on this path. A NetworkPolicy must admit only the edge's pods
to the port (and the signer's, below): the gateway cannot tell a forged header from a stamped one.

`identity.mode: open` gives a request with no edge headers the account `local-dev`. It is for a developer's machine, and the
process warns at start.

## The balance check

Before every metered call the gateway asks openbilling's `getAllowed` whether the caller may spend (ADR-0058 slice 3, amended 2026-12-02).
It asks through the repository's openbilling port, [`adam-billing`](../adam-billing).
openbilling runs in its headers mode (`auth.mode: headers`, openbilling ADR 0016): the gateway holds no token, key or identity-provider client for it.

| openbilling answers | The call |
|---|---|
| `allowed: true` | Goes on to the provider |
| `allowed: false`, refused by `balance`, `debt_limit` or `member_cap`; or `unknown_account` (the owner has no account) | `402`, `error.code` `budget_exhausted` |
| A 5xx, no connection, no answer within the timeout, or an answer that is not a verdict | `503`, `error.code` `budget_unavailable` (fail closed, ADR-0004) |
| Another 4xx, such as 401 or 403 (openbilling is not in its headers mode, or the headers and the arguments differ) | `503` `budget_unavailable`, and an error log line: a deployment fault |

- **Who.** The owner and the member are the caller's account id (`x-account-id`), the id the usage record names. The gateway sends it as two headers, `x-account-id` (the owner) and `x-edge-sub` (the person acting), and as the `owner` and `member` arguments. The edge stamps `x-account-id` with the value of `x-edge-sub`, so both carry the same id. openbilling refuses a call whose arguments differ from its headers.
- **Which currency.** None is sent. openbilling chooses it from the owner's accounts, by the order of its own `currencies` list (openbilling ADR 0017).
- **How long.** One timeout bounds the check: `budget.openbilling.timeoutMs`, default 2000, from 100 to 10000. Nothing is retried.
- **No cache.** Every call asks again, so a refusal holds from the next call.

Without `budget.openbilling`, `enforce` has no source and every metered call is a `503`. The process warns at start.

A deployment adds, in its own configuration repository:

1. `budget.openbilling.url` in the gateway's file: openbilling's in-cluster URL.
2. openbilling running `auth.mode: headers`, with its default header names `x-account-id` and `x-edge-sub`.
3. A NetworkPolicy that admits the gateway's pods to openbilling (8080): the gateway's egress and openbilling's ingress.

## The debit

With `budget.openbilling.debit` the gateway takes the balance down: after each metered answer it hands openbilling the call's tokens (`recordRawUsage`), once, off the answer's path, retried while openbilling is down. ADR-0058, amended on 2026-12-03. What is sent, who pays, the failure policy and the metrics: [DEBIT.md](DEBIT.md).

## Rate limits

`limits` caps each model's calls per window, per person and in total, counted in Redis. **Absent, the gateway limits nothing.** Over a limit: `429` with `Retry-After`; counters unreadable: `503`. Details: rate limits.

## Input token counts

`POST /openai/v1/responses/input_tokens` takes the body of OpenAI's `responses.input_tokens.count` (`model`, `input`, `instructions`, `tools`, `text`, `reasoning`, `previous_response_id`, `conversation`, `tool_choice`, `parallel_tool_calls`, `truncation`). It answers `{"object": "response.input_tokens", "input_tokens": N}`.

The call needs an identity (401 without) and a model of the catalogue (404 otherwise). It is not metered: it writes no usage event. The per-model rate limits and the balance check do not apply, and it uses up none of the model's rate-limit window.

Who counts depends on the provider:

| Provider | How the count is made |
|---|---|
| Responses | Passed through to `POST {baseUrl}/responses/input_tokens` when the provider lists `supports: [input_tokens]`. Otherwise counted here. |
| Anthropic Messages | The request is translated as a call is and sent to `POST {baseUrl}/messages/count_tokens`. `input_tokens` is mapped back. |
| Gemini | The request is translated as a call is and sent to `POST {baseUrl}/models/{model}:countTokens` as a `generateContentRequest`. `totalTokens` is mapped back. |
| Chat Completions | Counted here. |

A provider's own error comes back in OpenAI's error shape, as it does for a model call.

**Counting here.** The gateway uses the tokenizer that the model's catalogue entry names in `countTokenizer` (`o200k_base` or `cl100k_base`), from the `tiktoken-rs` crate, which carries both tables so that nothing is fetched at run time. A model with no `countTokenizer`, whose provider does not count, is refused with 400 `input_tokens_unsupported`, and the message names the model. (`tokenizer` in the same entry is OpenRouter's display field and is unrelated.)

The rules are OpenAI's cookbook rules for chat messages. Each message costs 3 tokens, plus the tokens of its role and of each text in its content. `instructions` is one `system` message. A string `input` is one `user` message. A function call is an `assistant` message of its name and arguments. A function call's output is a `tool` message. Tools and a `json_schema` text format are counted as their compact JSON. The reply adds 3 tokens. Reasoning items count nothing.

**Tolerance.** The local count is an estimate. It is close for text. It is lower than a real call's `usage.input_tokens` by the parts it does not count: `tool_choice`, `reasoning`, `parallel_tool_calls`, `truncation`, and the framing OpenAI adds around tool definitions. Count on a difference of a few tokens for a plain conversation and of a few tens for a request with tools. It is exact only against the cookbook's own formula, which the tests check. A provider's own count (the first three rows) is the provider's figure.

A local count refuses what it cannot count to within that tolerance, with 400 `unsupported_for_model`: images, files and audio parts, `previous_response_id` and `conversation` (the stored conversation is not here), and input items that are not messages, function calls or their outputs.

`providers[].supports` lists the optional Responses endpoints a provider's upstream implements: `input_tokens` and `compact`. The default is none. Only an endpoint a provider lists is called upstream.
## Stored responses

`responses.store` (off when absent) keeps each response the gateway answered, so a caller can read it again and continue from it
(ADR-AG-0001). Without it, `GET`, `DELETE` and `GET …/input_items` of `{openai}/responses/{id}` answer `501`
`response_store_disabled`, and a create keeps nothing.

- **Where.** `redis: { url: { file }, mode, caFile, keyPrefix, timeoutMs }`, shaped like `limits.redis`, default prefix `gw:responses:`.
  Or `memory: {}` for tests and one local process: nothing survives a restart and replicas do not share it.
- **Whose.** Every key carries the account: `{prefix}{account_id}:{response_id}`, and the input items sit in `{…}#input`. The account is
  the edge's `x-account-id`, or the payer on the signed-agent path. Another account's id is `404` `response_not_found`, never `403`.
- **How long.** `responses.retention` (`30d` by default) is the TTL of every key. It is personal data: use Redis with TLS and ACLs.
- **What is kept.** On `POST /responses`, when `store` is not `false`: the final `Response` object as the caller got it (from a JSON
  answer, or the terminal event of the stream, SSE or compact), the input items (a string `input` is one user message; an item with no
  `id` gets `msg_…`), `instructions`, the model id and the provider id. The write runs after the answer ends, from its own task. A
  store that fails is a warning and a metric, never a failed call. No provider key and no request header is stored.
- **Reads.** `GET {openai}/responses/{id}` (`include[]` is accepted and ignored; `stream=true` is `400` `stream_not_supported` for now).
  `DELETE` answers `{"id", "object": "response", "deleted": true}`, then asks a provider that keeps Responses state to delete it too
  (best effort, `llm_response_upstream_delete_failures_total`). `GET …/input_items` takes `after`, `limit` (1 to 100, default 20),
  `order` (`asc` or `desc`, default `desc`) and `include[]`. A read is not metered, needs the identity a create needs (`401`), and
  the limits and the balance do not apply to it. A store that does not answer is `503` `response_store_unavailable`.
- **`previous_response_id`.** With a store, an id the account does not have is `404`. A Responses provider that answered the stored
  response gets the id as it is. Any other upstream gets the stored input items, the stored output items and the new input in
  `input`, with the id removed. The earlier `instructions` are not carried over, and reasoning items are dropped. `conversation` and
  `background` are still refused on a translated upstream. Without a store, nothing changes.
- **Purge an account.** `adam-gateway --config FILE purge-account ACCOUNT_ID` deletes every key under the account's prefix (`SCAN`,
  every primary on a cluster) and prints how many went. It needs a Redis store.

## Signed agents

`identity.signedAgents` (off when absent) is the path of the in-cluster cloud agent: its calls come signed with its
workload key through `another-signer`, straight to this port, and the person's device-signed prompt envelope
(`Prompt-User-Signature`, `Prompt-Binding`) says who pays. The envelope must be the calling agent's. Details: signed
agents.

## Ports

Each is a trait with a first adapter and a fake in `testkit`.

| Port | Module | First adapter |
|---|---|---|
| `ModelProvider` | `provider`, `provider_ws`, `provider_chat`, `provider_anthropic`, `provider_gemini` | `OpenAiCompatible`: a bearer key from a file, `/responses` passed through over SSE (and `/responses/input_tokens`, when the provider lists it). Each adapter has `count_input_tokens`, which by default says it cannot count. `OpenAiWebSocket`: the same over the Responses WebSocket mode. `ChatCompletions`: any Chat Completions provider, translated at the edge. `AnthropicMessages`: Anthropic's Messages API. `GeminiGenerateContent`: Gemini's native API |
| `Catalogue` | `catalogue` | `ConfigCatalogue` |
| `UsageSink` | `usage` | `OtelLogSink`, `JsonLinesSink` |
| `Billing` (`record_usage`) | `debit` | `DebitQueue` and `DebitingSink` over `adam-billing`; `FakeBilling` in tests |
| `BudgetSource` | `budget`, `budget_openbilling` | `OpenBillingBudget`: openbilling's `getAllowed` through `adam-billing`. `Unwired` when the file names no source |
| `CallerIdentity` | `identity` | `EdgeHeaders`, `OpenForDevelopment` |
| `ResponseStore` | `store` | `RedisResponseStore` (the limits' Redis client) and `MemoryResponseStore`; `FailingResponseStore` in `testkit` |

## Compact

`POST {openai}/responses/compact` takes the body of OpenAI's `responses.compact` (`model`, `input`, `instructions`, `previous_response_id`) and answers OpenAI's `CompactedResponse` (`id`, `object: "response.compaction"`, `created_at`, `output`, `usage`). It goes through the same steps as a create: identity (401), model, the model's rate limit, the budget. It writes one usage event, with `operation` `compact`.

Two ways to serve it:

- **Pass through.** A provider with `upstreamWire: responses` and `supports: [compact]` is called at `{baseUrl}/responses/compact`. Its answer comes back as it is, and its usage is metered.
- **Emulate.** Every other provider gets one non-streamed call to the same model. The call asks for a summary of the input, under a fixed instruction (`SUMMARY_INSTRUCTION` in `compaction.rs`). The `output` of the answer is the user messages of the input as they were, then one `compaction` item: `{"type": "compaction", "id": "cmp_…", "encrypted_content": "agc1.…"}`. The `usage` is the summarising call's.

`encrypted_content` is `agc1.` and the base64url of `{"summary": …}`. It is opaque by contract and not secret: it holds only the caller's own conversation.

On a later create (and a later compact), the gateway turns each of its own `compaction` items in `input` into a `developer` message, `Summary of the earlier conversation:` and the summary, before any provider sees the request. That includes a Responses provider, because no provider can read the gateway's blob. An `agc1.` blob that does not decode is a 400 `invalid_compaction_item`. A `compaction` item that is not the gateway's (OpenAI's own) goes only to a Responses provider. A Chat Completions, Anthropic or Gemini provider answers 400 `compaction_item_unsupported`.

## Telemetry

The gateway starts `adam_service`'s telemetry as every other service (`telemetry:` in its file). The GenAI signals ride
beside the standard ones on the same exporter and resource, so a dashboard joins them by `service.name` and by trace. The
shared crate exports `http_requests_total`, `http_request_duration_seconds`, `rpc_requests_total`,
`dependency_failures_total` and the request span.

GenAI follows `open-telemetry/semantic-conventions-genai` v0.1.0 (*verified 2026-11-30*): a `CLIENT` inference span per provider
call, the metrics `gen_ai.client.inference.*` and `gen_ai.server.*`. The gateway's own are `llm_usage_missing_total`,
`llm_usage_sink_failures_total`, `llm_response_store_failures_total` (by `operation`), `llm_response_upstream_delete_failures_total`, `llm_budget_decisions_total`, `llm_rate_limited_total` (by `model` and `scope`), `llm_streams_active`, `llm_flush_delay_seconds` and
`llm_flush_late_total`, `llm_upstream_fallbacks_total`. **The gateway exports no prompt, completion, instruction, reasoning or key.** No metric label names an
account. `traceparent` goes to the provider.

The usage record's `reasoning_tokens` is absent when the provider did not report it, and then so is the trailer's key 4:
unknown is not zero. llama.cpp's `/v1/responses` sends no `output_tokens_details` and streams reasoning as text, so a
llama.cpp model's reasoning count is unknown (*verified 2026-11-30*, `tools/server/server-task.cpp` on `master`).

## Tests

`tests/compact.rs` runs the compact stream on a paused clock and over a socket. The paused clock checks the first token at once, a flush 50 ms after a batch opened, the 16-delta early flush, keep-alive and error items. The socket checks SSE, the compact stream and negotiation. `tests/api.rs` (a local stub provider; streaming time to first byte, usage, errors, budget, identity),
`tests/model_list.rs` (golden JSON for a rich and a minimal entry, the load rules, price formatting, the effort refusal),
`tests/responses_compact.rs` (compact passed through and emulated on Responses, Chat Completions and Anthropic stubs, the summary a later create carries, a malformed blob, a foreign item, identity, budget, metering),
`tests/websocket.rs` (a stub upstream over WebSocket with the documented events: the same SSE answer, compact stream and usage facts as the SSE adapter, a whole JSON answer, a provider error event, a refused upgrade, `websocket_then_sse`, a close in the middle, the transport label; and `measure_memory_and_first_token_per_stream`, ignored, run by hand),
`tests/chat_completions.rs` (a Chat Completions stub: the same compact stream and usage facts as the Responses adapter, the Responses SSE and object, reasoning, tool calls in pieces, the request translation per flavour, refusals, cut and error streams, an OpenRouter-shaped stream),
`tests/anthropic.rs` (an Anthropic stub: summed input counts, thinking, tool calls in pieces, the Responses SSE and object, the headers and the required `max_tokens`, the error reshaped, cut and error streams),
`tests/messages.rs` (the Anthropic Messages front door: a whole answer, the stream's event order, a tool-use round trip through an Anthropic provider, the budget refusals, Anthropic's error shape, a failure mid-answer, stop sequences, the model list),
`tests/gemini.rs` (a Gemini stub: cached and thinking counts, thoughts as reasoning, a signed tool call and its stateless round trip, the stream path and key header, errors, a cut stream, refusals),
`tests/signed_agents.rs` (a signed agent's call billed to the person who signed the prompt, an envelope reused until it
expires, each refusal of the prompt steps, a key of another kind, a bad workload signature, the headers that stay out of
the upstream call, the edge path beside it),
`tests/responses_store.rs` (stored responses on the stubs: two accounts, `previous_response_id`, paging, 501, a store that is down),
`tests/responses_redis.rs` (the Redis store: TTLs, isolation, `purge-account`; needs `ANOTHER_TEST_REDIS_URL`),
`tests/telemetry.rs`, `tests/collector_formula.rs`, `tests/config_file.rs`, `tests/key_in_logs.rs`. The tests named
`slice_N_*` stay ignored until their slice lands. None reaches the network.

## The CPU bench

`cargo bench -p adam-gateway --bench compact` times the stream path with no network and no model: the SSE reader, the usage tap and `compact()`, per event, on answers of 500 and 4,000 tokens. It prints p50, p99 and mean in nanoseconds.

## API catalogue

`GET` and `HEAD /.well-known/api-catalog` answer on the one listener, with no edge header needed, with no credential (ADR-0070). It lists the Responses API and the model list.
The `catalog:` block of the file is required. `baseUrl` is the public origin. Each API has an `anchor`, a `title`, a `status` link and a `serviceDoc` or `serviceDesc` link.
The chart's `config.catalog` holds structural defaults, and a deployment sets `baseUrl` and the documentation links.
The shape and the rules are RFC 9727's linkset.
