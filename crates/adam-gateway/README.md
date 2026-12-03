# adam-gateway

The model gateway (ADR-0058). This is the **first version, for
tests**: one wire, one kind of provider, no token check of its own (it checks a cloud agent's signature, [below](#signed-agents)).

It serves `POST /openai/v1/responses` (OpenAI's Responses API, streaming or not) and `GET /openai/v1/models`. It also serves Anthropic's
Messages API at `POST /anthropic/v1/messages` and `GET /anthropic/v1/models`, in front of the same providers
(the Anthropic Messages API). A streamed answer is SSE
by default. With `Accept: application/cbor-seq` it is the compact stream of `adam-llm-stream`
(`Another-Stream: llm/1`). That stream sends the header item at once, the first token at once, then a flush at least every 50 ms. `Accept: application/cbor-seq` wins over the body: a call with no `stream`, or with `stream: false`, gets the compact
stream too, and goes upstream streamed. The gateway emits one usage record of facts per metered call and **prices nothing**: the OpenTelemetry Collector does.

## Where the surfaces are

Each provider-compatible surface has its own prefix, and no surface sits at the bare root. A prefix sits under the service's base path, `listen.basePath`.

| Surface | Key | Default | Routes |
|---|---|---|---|
| OpenAI-compatible | `surfaces.openai.basePath` | `/openai/v1` | `{prefix}/responses`, `{prefix}/models`, `{prefix}/models/{id}` |
| Anthropic Messages | `surfaces.anthropic.basePath` | `/anthropic/v1` | `{prefix}/messages`, `{prefix}/models`, `{prefix}/models/{id}` |

The gateway serves no Gemini-compatible surface. It speaks that wire only to providers, and a `surfaces.gemini` key is refused. A prefix of `/` is refused, and so is the same prefix for two surfaces. The old `/v1/...` paths answer 404, with no alias.

## What works and what does not

| Works now | Not in this version |
|---|---|
| `POST /openai/v1/responses`, JSON and SSE, passed through to an OpenAI-compatible provider; the compact stream on request | Chat Completions and Completions as front doors; files and batches |
| `POST /anthropic/v1/messages`, JSON and SSE, translated to the Responses request at the edge; Anthropic's error shape | Prompt caching, server tools, structured output and signed thinking on that front door |
| `GET /openai/v1/responses` with a WebSocket upgrade: OpenAI's WebSocket mode ([below](#the-websocket-mode)) | The edge route and the proxy's WebSocket setting for it (deployment changes) |
| `/openai/v1/models`, `/openai/v1/models/{id}`, `/anthropic/v1/models`, `/anthropic/v1/models/{id}` | |
| Identity from the edge's headers: the verified mark and the account header; a request without them is a 401 | The verifier's realtime |
| A cloud agent's signed call, checked here and billed to its run's account ([signed agents](#signed-agents), off by default) | |
| Usage facts (tokens, model, provider, account, timings) as an OpenTelemetry log record, from a JSON body and from the final stream event | The collector's price table, so a record has no cost yet |
| `llm_streams_active`, `llm_flush_delay_seconds`, `llm_flush_late_total`, the GenAI metrics and spans; `/healthz`, `/readyz` | The load test of the study; key reload |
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
openbilling runs in its headers mode (`auth.mode: headers`, openbilling-rs ADR 0016): the gateway holds no token, key or another-idp client for it.

| openbilling answers | The call |
|---|---|
| `allowed: true` | Goes on to the provider |
| `allowed: false`, refused by `balance`, `debt_limit` or `member_cap`; or `unknown_account` (the owner has no account) | `402`, `error.code` `budget_exhausted` |
| A 5xx, no connection, no answer within the timeout, or an answer that is not a verdict | `503`, `error.code` `budget_unavailable` (fail closed, ADR-0004) |
| Another 4xx, such as 401 or 403 (openbilling is not in its headers mode, or the headers and the arguments differ) | `503` `budget_unavailable`, and an error log line: a deployment fault |

- **Who.** The owner and the member are the caller's account id (`x-account-id`), the id the usage record names. The gateway sends it as two headers, `x-account-id` (the owner) and `x-edge-sub` (the person acting), and as the `owner` and `member` arguments. The edge stamps `x-account-id` with the value of `x-edge-sub`, so both carry the same id. openbilling refuses a call whose arguments differ from its headers.
- **Which currency.** None is sent. openbilling chooses it from the owner's accounts, by the order of its own `currencies` list (openbilling-rs ADR 0017).
- **How long.** One timeout bounds the check: `budget.openbilling.timeoutMs`, default 2000, from 100 to 10000. Nothing is retried.
- **No cache.** Every call asks again, so a refusal holds from the next call.

Without `budget.openbilling`, `enforce` has no source and every metered call is a `503`. The process warns at start.

A deployment adds, in its own configuration repository:

1. `budget.openbilling.url` in the gateway's file: openbilling's in-cluster URL.
2. openbilling running `auth.mode: headers`, with its default header names `x-account-id` and `x-edge-sub`.
3. A NetworkPolicy that admits the gateway's pods to openbilling (8080): the gateway's egress and openbilling's ingress.

## The WebSocket mode

`GET {openai}/responses` with an upgrade is OpenAI's WebSocket mode (`responses.connect` in the official SDKs). ADR-AG-0002 is the design.

- **Identity comes first.** The upgrade request carries the edge's stamp (or a signed agent's signature), checked as for `POST`. Without it the answer is a plain `401` in OpenAI's error shape, and there is no upgrade.
- **A frame is a JSON event.** `{"type": "response.create", ...}` takes the fields of a `POST` create and runs the same way: catalogue, limits, budget, provider call, and one usage event with operation `responses`. `stream` is ignored (it is implicit). `background: true` is refused with the `background_not_supported` event.
- **The answer is a stream of text frames.** Each is one Responses event as JSON, the same events the SSE answer carries.
- **One response at a time.** Creates sent while one runs wait and run in order.
- **Errors are events, and the socket stays open.** A refusal or a provider failure is `{"type": "error", "status", "error": {"type", "code", "message", "param"}}`. The codes the mode adds are `invalid_json`, `unknown_event_type`, `background_not_supported`, `message_too_large` and `websocket_connection_limit_reached`. The others are the codes of `POST` (`model_not_found`, `budget_exhausted`, `rate_limit_exceeded`, ...).
- **`previous_response_id`.** This socket remembers its last responses (up to 8) and carries the conversation for an id it holds. The memory is dropped with the socket and is never shared. An id it does not hold goes upstream as `POST` sends it.
- **Limits** (`responses.websocket`, see `config.example.yaml`). `idleTimeout` (default `5m`) closes a socket with no frame from the client and no response running. `maxMessageBytes` (default 32 MiB, the HTTP body limit) refuses a larger frame with `message_too_large` and closes with code 1009. A socket lives at most 60 minutes, then gets `websocket_connection_limit_reached` and closes.
- **Metrics.** `llm_websocket_opened_total`, `llm_websocket_closed_total` (label `reason`: `client`, `idle`, `lifetime`, `too_large`, `error`) and `llm_websocket_frames_refused_total` (label `reason`). No frame content is ever logged or labelled.

The gateway serves the mode but the edge does not route it yet. Until the deployment's edge route and the proxy's WebSocket setting are in place, the mode is reachable only inside the cluster.

## Rate limits

`limits` caps each model's calls per window, per person and in total, counted in Redis. **Absent, the gateway limits nothing.** Over a limit: `429` with `Retry-After`; counters unreadable: `503`. Details: rate limits.

## Signed agents

`identity.signedAgents` (off when absent) is the path of the in-cluster cloud agent: its calls come signed with its
workload key through `another-signer`, straight to this port, and the person's device-signed prompt envelope
(`Prompt-User-Signature`, `Prompt-Binding`) says who pays. The envelope must be the calling agent's. Details: signed
agents.

## Ports

Each is a trait with a first adapter and a fake in `testkit`.

| Port | Module | First adapter |
|---|---|---|
| `ModelProvider` | `provider`, `provider_ws`, `provider_chat`, `provider_anthropic`, `provider_gemini` | `OpenAiCompatible`: a bearer key from a file, `/responses` passed through over SSE. `OpenAiWebSocket`: the same over the Responses WebSocket mode. `ChatCompletions`: any Chat Completions provider, translated at the edge. `AnthropicMessages`: Anthropic's Messages API. `GeminiGenerateContent`: Gemini's native API |
| `Catalogue` | `catalogue` | `ConfigCatalogue` |
| `UsageSink` | `usage` | `OtelLogSink`, `JsonLinesSink` |
| `BudgetSource` | `budget`, `budget_openbilling` | `OpenBillingBudget`: openbilling's `getAllowed` through `adam-billing`. `Unwired` when the file names no source |
| `CallerIdentity` | `identity` | `EdgeHeaders`, `OpenForDevelopment` |

## Telemetry

The gateway starts `adam_service`'s telemetry as every other service (`telemetry:` in its file). The GenAI signals ride
beside the standard ones on the same exporter and resource, so a dashboard joins them by `service.name` and by trace. The
shared crate exports `http_requests_total`, `http_request_duration_seconds`, `rpc_requests_total`,
`dependency_failures_total` and the request span.

GenAI follows `open-telemetry/semantic-conventions-genai` v0.1.0 (*verified 2026-11-30*): a `CLIENT` inference span per provider
call, the metrics `gen_ai.client.inference.*` and `gen_ai.server.*`. The gateway's own are `llm_usage_missing_total`,
`llm_usage_sink_failures_total`, `llm_budget_decisions_total`, `llm_rate_limited_total` (by `model` and `scope`), `llm_streams_active`, `llm_flush_delay_seconds` and
`llm_flush_late_total`, `llm_upstream_fallbacks_total`. **The gateway exports no prompt, completion, instruction, reasoning or key.** No metric label names an
account. `traceparent` goes to the provider.

The usage record's `reasoning_tokens` is absent when the provider did not report it, and then so is the trailer's key 4:
unknown is not zero. llama.cpp's `/v1/responses` sends no `output_tokens_details` and streams reasoning as text, so a
llama.cpp model's reasoning count is unknown (*verified 2026-11-30*, `tools/server/server-task.cpp` on `master`).

## Tests

`tests/compact.rs` runs the compact stream on a paused clock and over a socket. The paused clock checks the first token at once, a flush 50 ms after a batch opened, the 16-delta early flush, keep-alive and error items. The socket checks SSE, the compact stream and negotiation. `tests/api.rs` (a local stub provider; streaming time to first byte, usage, errors, budget, identity),
`tests/model_list.rs` (golden JSON for a rich and a minimal entry, the load rules, price formatting, the effort refusal),
`tests/websocket.rs` (a stub upstream over WebSocket with the documented events: the same SSE answer, compact stream and usage facts as the SSE adapter, a whole JSON answer, a provider error event, a refused upgrade, `websocket_then_sse`, a close in the middle, the transport label; and `measure_memory_and_first_token_per_stream`, ignored, run by hand),
`tests/chat_completions.rs` (a Chat Completions stub: the same compact stream and usage facts as the Responses adapter, the Responses SSE and object, reasoning, tool calls in pieces, the request translation per flavour, refusals, cut and error streams, an OpenRouter-shaped stream),
`tests/anthropic.rs` (an Anthropic stub: summed input counts, thinking, tool calls in pieces, the Responses SSE and object, the headers and the required `max_tokens`, the error reshaped, cut and error streams),
`tests/messages.rs` (the Anthropic Messages front door: a whole answer, the stream's event order, a tool-use round trip through an Anthropic provider, the budget refusals, Anthropic's error shape, a failure mid-answer, stop sequences, the model list),
`tests/gemini.rs` (a Gemini stub: cached and thinking counts, thoughts as reasoning, a signed tool call and its stateless round trip, the stream path and key header, errors, a cut stream, refusals),
`tests/signed_agents.rs` (a signed agent's call billed to the person who signed the prompt, an envelope reused until it
expires, each refusal of the prompt steps, a key of another kind, a bad workload signature, the headers that stay out of
the upstream call, the edge path beside it),
`tests/telemetry.rs`, `tests/collector_formula.rs`, `tests/config_file.rs`, `tests/key_in_logs.rs`. The tests named
`slice_N_*` stay ignored until their slice lands. None reaches the network.

## The CPU bench

`cargo bench -p adam-gateway --bench compact` times the stream path with no network and no model: the SSE reader, the usage tap and `compact()`, per event, on answers of 500 and 4,000 tokens. It prints p50, p99 and mean in nanoseconds.

## API catalogue

`GET` and `HEAD /.well-known/api-catalog` answer on the one listener, with no edge header needed, with no credential (ADR-0070). It lists the Responses API and the model list.
The `catalog:` block of the file is required. `baseUrl` is the public origin. Each API has an `anchor`, a `title`, a `status` link and a `serviceDoc` or `serviceDesc` link.
The chart's `config.catalog` holds structural defaults, and a deployment sets `baseUrl` and the documentation links.
The shape and the rules are RFC 9727's linkset.
