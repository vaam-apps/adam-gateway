# adam-gateway

The model gateway (ADR-0058). This is the **first version, for
tests**: one wire, one kind of provider, no token check of its own (it checks a cloud agent's signature, [below](#signed-agents)).

It serves `POST /openai/v1/responses` (OpenAI's Responses API, streaming or not) and `GET /openai/v1/models`. It also serves Anthropic's
Messages API at `POST /anthropic/v1/messages` and `GET /anthropic/v1/models`, in front of the same providers
(the Anthropic Messages API). A **legacy** `POST /openai/v1/chat/completions` serves old clients ([docs](../../docs/chat-completions.md)). A streamed answer is SSE
by default. With `Accept: application/cbor-seq` it is the compact stream of `adam-llm-stream`
(`Another-Stream: llm/1`). That stream sends the header item at once, the first token at once, then a flush at least every 50 ms. `Accept: application/cbor-seq` wins over the body: a call with no `stream`, or with `stream: false`, gets the compact
stream too, and goes upstream streamed. The gateway emits one usage record of facts per metered call. It prices nothing itself: the OpenTelemetry Collector prices the record for the usage pages, and adam-treasury prices the debit ([the debit](DEBIT.md)).

## Where the surfaces are

Each provider-compatible surface has its own prefix, and no surface sits at the bare root. A prefix sits under the service's base path, `listen.basePath`.

| Surface | Key | Default | Routes |
|---|---|---|---|
| OpenAI-compatible | `surfaces.openai.basePath` | `/openai/v1` | `{prefix}/responses`, `{prefix}/responses/{response_id}`, `{prefix}/responses/{response_id}/input_items`, `{prefix}/responses/{response_id}/context`, `{prefix}/chat/completions` (legacy), `{prefix}/audio/transcriptions` ([speech to text](../../docs/speech.md)), `{prefix}/audio/speech` ([text to speech](../../docs/speech.md#text-to-speech)), `{prefix}/models`, `{prefix}/models/{id}` |
| Anthropic Messages | `surfaces.anthropic.basePath` | `/anthropic/v1` | `{prefix}/messages`, `{prefix}/models`, `{prefix}/models/{id}` |
| Speech | `surfaces.speech.basePath` | `/speech/v1` | `{prefix}/stream`, a WebSocket upgrade: the live dictation session ([speech to text](../../docs/speech.md#the-live-session)) |

The gateway serves no Gemini-compatible surface. It speaks that wire only to providers, and a `surfaces.gemini` key is refused. A prefix of `/` is refused, and so is the same prefix for two surfaces. The old `/v1/...` paths answer 404, with no alias.

## What works and what does not

| Works now | Not in this version |
|---|---|
| `POST /openai/v1/responses`, JSON and SSE, passed through to an OpenAI-compatible provider; the compact stream on request | Completions as a front door; a public files API and batches (a person's file is read by id, [below](#a-persons-files)) |
| `POST /openai/v1/audio/transcriptions`: speech to text from WAV, in front of any provider with `wires: [transcriptions]`, billed in audio seconds; usage `operation` `transcription` ([docs](../../docs/speech.md)) | Opus and OGG in a file, other file formats (they are refused, naming the accepted ones) |
| `GET /speech/v1/stream`: a live dictation session over a WebSocket, one CBOR map with integer keys for each frame; Opus (decoded here) or PCM in, `partial` and `final` text out, billed in audio seconds, a debit for each minute ([docs](../../docs/speech.md#the-live-session)) | Cancel other than by closing the socket; a limit shared by all replicas on a person's sessions |
| `POST /openai/v1/audio/speech`: text to speech, in front of any provider with `wires: [speech]`, the audio streamed back, billed per input character; usage `operation` `speech` ([docs](../../docs/speech.md#text-to-speech)) | The app's signed WebSocket `synthesize` message, partial audio from the app's side |
| `POST /openai/v1/responses/compact`, passed through to a provider that declares `compact`, else emulated ([compact](#compact)) | |
| `POST /openai/v1/chat/completions`, **legacy**: Chat Completions, JSON and SSE, stateless, translated to the Responses request at the edge; every answer has `Deprecation` and a link to `/responses`; reasoning text as `reasoning_content` and the provider's count as `completion_tokens_details.reasoning_tokens` when it reports one; usage `operation` `chat_completions_legacy` ([docs](../../docs/chat-completions.md)) | Chat's `n` above 1, logprobs, audio, `store`, server-held state |
| `POST /anthropic/v1/messages`, JSON and SSE, translated to the Responses request at the edge; Anthropic's error shape | Prompt caching, server tools, structured output and signed thinking on that front door |
| `POST /openai/v1/responses/input_tokens`: the input tokens of a request, without running the model ([input token counts](#input-token-counts)) | |
| `GET /openai/v1/responses` with a WebSocket upgrade: OpenAI's WebSocket mode ([below](#the-websocket-mode)) | The edge route and the proxy's WebSocket setting for it (deployment changes) |
| `/openai/v1/models`, `/openai/v1/models/{id}`, `/anthropic/v1/models`, `/anthropic/v1/models/{id}` | |
| Identity from the edge's headers: the verified mark and the account header; a request without them is a 401 | The verifier's realtime |
| A cloud agent's signed call, checked here and billed to its run's account ([signed agents](#signed-agents), off by default) | |
| A call in a shared project, billed to the project's owner by the owner's signed statement, up to the limits it names ([projects](../../docs/projects.md), off by default) | WebSockets in a project |
| Usage facts (tokens, model, provider, account, timings) as an OpenTelemetry log record, from a JSON body and from the final stream event | The collector's price table, so a record has no cost yet |
| `llm_streams_active`, `llm_flush_delay_seconds`, `llm_flush_late_total`, the GenAI metrics and spans; `/healthz`, `/readyz` | The load test of the study; key reload |
| Stored responses ([stored responses](#stored-responses), off when `responses.store` is absent): retrieve, delete, input items, the context breakdown and `previous_response_id` on any upstream | Conversations (`conversation`) |
| Per-model rate limits, per account and in total ([rate limits](#rate-limits), off when `limits` is absent) | |
| The budget gate: `enforce` asks adam-treasury's `getAllowed` before every metered call: 402 when refused, 503 `budget_unavailable` when it cannot be read ([the balance check](#the-balance-check)) | mTLS to adam-treasury |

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

Before every metered call the gateway asks adam-treasury's `getAllowed` whether the caller may spend (ADR-0058 slice 3, amended 2026-12-02).
It asks through the repository's adam-treasury port, [`adam-billing`](../adam-billing).
adam-treasury runs in its headers mode (`auth.mode: headers`, adam-treasury ADR 0016): the gateway holds no token, key or identity-provider client for it.

| adam-treasury answers | The call |
|---|---|
| `allowed: true` | Goes on to the provider |
| `allowed: false`, refused by `balance`, `debt_limit` or `member_cap`; or `unknown_account` (the owner has no account) | `402`, `error.code` `budget_exhausted` |
| A 5xx, no connection, no answer within the timeout, or an answer that is not a verdict | `503`, `error.code` `budget_unavailable` (fail closed, ADR-0004) |
| Another 4xx, such as 401 or 403 (adam-treasury is not in its headers mode, or the headers and the arguments differ) | `503` `budget_unavailable`, and an error log line: a deployment fault |

- **Who.** The owner and the member are the caller's account id (`x-account-id`), the id the usage record names. The gateway sends it as two headers, `x-account-id` (the owner) and `x-edge-sub` (the person acting), and as the `owner` and `member` arguments. The edge stamps `x-account-id` with the value of `x-edge-sub`, so both carry the same id. adam-treasury refuses a call whose arguments differ from its headers.
- **Which currency.** None is sent. adam-treasury chooses it from the owner's accounts, by the order of its own `currencies` list (adam-treasury ADR 0017).
- **How long.** One timeout bounds the check: `budget.treasury.timeoutMs`, default 2000, from 100 to 10000. Nothing is retried.
- **No cache.** Every call asks again, so a refusal holds from the next call.

**Calls in flight.** The check answers before the call's cost is known, and the debit lands after the call, so every call a person starts before their first debit lands sees the same balance. `budget.maxInFlight` (default 4, from 1 to 1000; ADR-AG-0004) caps how many metered calls one person has open at once. It is checked after the rate limit and before `getAllowed`:

| The person's calls in flight | The call |
|---|---|
| Fewer than `maxInFlight` | Takes a slot and goes on to the balance check |
| `maxInFlight` | `429`, `error.code` `too_many_in_flight`, `Retry-After: 1`; adam-treasury and the provider are not asked |
| The count cannot be read | `503`, `error.code` `rate_limit_unavailable` (fail closed, as the rate limits) |

- **What counts.** Every metered call: a Responses create (streamed, whole, compact, or `background: true` until its task ends), a Messages or Chat Completions call, and each `response.create` of the WebSocket mode. The model list, an input token count, and a read or cancel of a stored response take no slot.
- **When a slot is free.** When the call's usage event, and with it the debit, has gone to the debit queue. A call that ends with no debit frees its slot when it ends: a refused balance, a provider error, a cut stream, a caller that left, a cancelled or stopped background response.
- **Where it is counted.** In the Redis of the rate limits (`limits.redis`), one sorted set per person, `<keyPrefix>inflight:{<account>}`, each call a member with a 60-second lease that the call renews while it runs. A replica that dies leaks its slots for at most one lease.
- **When it is off.** With `mode: off`, and without `limits`: then there is no Redis to count in, and the process warns at start. A file that sets `maxInFlight` without `limits` does not load. To cap calls in flight with no rate limit, give `limits` its `redis` alone.
- **What it does not bound.** One long call can still cost more than the balance. The cap bounds the overdraft to the cost of `maxInFlight` calls.

The section was called `budget.openbilling` before the service was renamed adam-treasury. The gateway still reads that key when `budget.treasury` is absent, and refuses a file that sets both. Without `budget.treasury`, `enforce` has no source and every metered call is a `503`. The process warns at start. `off` loads only with `identity.mode: open`.

A deployment adds, in its own configuration repository:

1. `budget.treasury.url` in the gateway's file: adam-treasury's in-cluster URL.
2. adam-treasury running `auth.mode: headers`, with its default header names `x-account-id` and `x-edge-sub`.
3. A NetworkPolicy that admits the gateway's pods to adam-treasury (8080): the gateway's egress and adam-treasury's ingress.

## The debit

With `budget.treasury.debit` the gateway takes the balance down: after each metered answer it hands adam-treasury the call's tokens (`recordRawUsage`), once, off the answer's path, retried while adam-treasury is down. A debit dropped, refused or caught by a stop waits in an outbox in the response store's Redis and is sent again from there (ADR-AG-0003). ADR-0058, amended on 2026-12-03. What is sent, who pays, the failure policy, the outbox and the metrics: [DEBIT.md](DEBIT.md).

`adam-gateway --config FILE reconcile` (ADR-AG-0008) is a daily job, run from the gateway's own image, that finds the debits the live path lost: it reads the collector's S3 archive of usage records (read-only), resends each call's debit for the window `reconcile.lookbackDays` (default 3) back to `reconcile.settleMinutes` (default 120) ago, and logs the `event_id` of each event adam-treasury had not recorded. `reconcile.intakeWindowDays` (default 7) is adam-treasury's own intake window: the job refuses to start when the look-back is at or above it. It counts `llm_reconcile_total{outcome}` (`replayed`, `accepted`, `refused`) and exits `0` when nothing failed, `1` when a batch was refused or not answered or a read of S3 failed, `78` when its settings are refused. It touches no Redis and needs no provider key. A usage record carries the debit's `occurred_at`, so the job sends the same instant again; a record from before that attribute falls back to the log record's time (see [DEBIT.md](DEBIT.md#the-reconciler) for that limit, the settings, the archive's layout and a CronJob).

A metered and debited call tells its caller the id it was debited under: `billing_id` in the final `usage` of the Responses answer (in the last event when streamed, also in a stored or background response), of Chat Completions and of Messages. The ledger's events for the call are `<billing_id>:<meter>`. A call that is not metered or not debited has no `billing_id` (the field is left out, not `null`).

## One model, several providers

A model can name `upstreams` instead of `provider` and `providerModel`: a list of a provider, its name for a model and a `weight` in percent, summing to 100. One provider can serve several of its models, for example two models on Bedrock and one on Vertex AI. A second account or region is another provider. The model list, the display price, the limits and the debit are the model's. The usage record and the spans name the provider that served the call.

**A conversation stays on one upstream** (ADR-AG-0006), so the provider's prompt cache serves each turn. Each call has a routing key, the first of these that applies:

1. A create with `previous_response_id`: the upstream that served that stored response, while the model still lists it.
2. A call that sends `prompt_cache_key` (Responses and Chat Completions): that key, within the caller's account.
3. The conversation: the account, the model, the instructions or system prompt, and the first user message. A caller that resends its history sends the same first items on every turn, on every front door.
4. Otherwise, the account.

Weighted rendezvous hashing turns the key into an upstream. The same key always lands on the same upstream, on every replica. Each upstream serves its weight over many conversations, not over each 100 calls, and one long conversation stays on one upstream. A changed weight moves only the conversations it must. The key is never logged, stored or sent. `llm_upstream_pick_total` counts the picks by `model`, `provider` and `reason` (`chain`, `cache_key`, `conversation` or `account`).

Listing the models and counting input tokens pick nothing: a count goes to the model's first upstream. The example file has one shared model, `example-shared-model`.

## The WebSocket mode

`GET /openai/v1/responses` with an upgrade is OpenAI's WebSocket mode (ADR-AG-0002). It runs the same steps as a `POST` create, and continues from the response store when one is configured. Details: [the WebSocket mode](../../docs/websocket-mode.md).

## Rate limits

`limits` caps each model's calls per window, per person and in total, counted in Redis. **Absent, the gateway limits nothing.** Over a limit: `429` with `Retry-After`; counters unreadable: `503`. The same Redis counts each person's calls in flight (`budget.maxInFlight`, in "The balance check"), so without `limits` that cap is off too. A section with only `redis` limits no model and counts the caps alone. The same Redis counts each provider's calls in flight (`providers[].maxConcurrent`, below). Details: rate limits.

## A provider's slots

A self-hosted server runs only so many requests at once, and a request past that waits in its queue for a long time. `providers[].maxConcurrent` (1 to 10000; ADR-AG-NNNN, proposed) caps the calls the gateway has open on one provider, so a caller is told the model is busy instead of waiting in the server's queue. **Absent, the provider has no cap** and nothing changes.

| Setting | What it does |
|---|---|
| `providers[].maxConcurrent` | The most calls the provider runs at once, over all replicas and all callers. For a llama.cpp server that runs 3 requests at once, `3`. A text provider only; it needs `limits` (a file that sets it without `limits` does not load) |
| `providers[].busyRetryAfterSecs` | The `Retry-After` of the refusal, seconds, at least 1 (default 5). Only with `maxConcurrent` |

A call to a model of the provider that finds every slot taken is refused at once, before adam-treasury and the provider are asked, and takes no slot:

| | Provider's slots full | A person's own cap (`budget.maxInFlight`) | A rate limit (`limits`) |
|---|---|---|---|
| Status | `429` | `429` | `429` |
| `error.type` | `rate_limit_error` | `rate_limit_error` | `rate_limit_error` |
| `error.code` | `model_busy` | `too_many_in_flight` | `rate_limit_exceeded` |
| `Retry-After` | `busyRetryAfterSecs` | `1` | seconds until the window ends |

```http
HTTP/1.1 429 Too Many Requests
Retry-After: 5
Content-Type: application/json

{"error":{"message":"The model `example-local-model` is busy: all its slots are in use. Retry in 5 seconds.","type":"rate_limit_error","param":null,"code":"model_busy"}}
```

On Anthropic's Messages surface the body is Anthropic's, with `error.details.error_code` `model_busy`. The gateway sets no `RateLimit` header on any refusal today, so this one sets none. A caller tells the three apart by `error.code`: wait the `Retry-After` and retry on `model_busy` (the model is busy, not the caller); `too_many_in_flight` is the caller's own calls.

- **What counts.** The calls that take a slot of a person: a Responses create (streamed, whole, compact, or `background: true` until its task ends), a Messages or Chat Completions call, and each `response.create` of the WebSocket mode. The speech doors take no slot of a provider.
- **When a slot is free.** With the person's slot: when the call's usage event has gone to the debit queue, or when the call ends without one (a provider error, a cut stream, a caller that left, a stopped background response).
- **Where it is counted.** In the Redis of the rate limits, as the person's cap is, one sorted set per provider, `<limits.redis.keyPrefix>provider-inflight:{<provider id>}`, each call a member with a 60-second lease the call renews while it runs. Replicas that share the Redis share the count. A replica that dies leaks its slots for at most one lease.
- **Fail closed.** A Redis that does not answer refuses the call `503` `rate_limit_unavailable`, as for the person's cap.
- **Order.** After the rate limit and the person's cap, before the balance check. A refused call gives back the slot of the person it took.

## Input token counts

`POST /openai/v1/responses/input_tokens` counts the input of a create without running the model, passed through to the provider or counted here. Not metered. Details: [input token counts](../../docs/input-tokens.md).

## Stored responses

`responses.store` (off when absent) keeps each response the gateway answered, per account, so a caller can retrieve, delete and list its input items, and continue from it with `previous_response_id` on any upstream. Details: [stored responses](../../docs/response-store.md).

`GET /openai/v1/responses/{id}/context` tells how much of the model's context window a stored conversation uses, split into eight categories (ADR-AG-0007). The total is the last turn's real usage; the split is estimated with the model's tokenizer and scaled to it. Not metered, no provider call. Details: [context breakdown](../../docs/context.md).

## Background responses

`background: true` (needs `responses.store`) answers at once with a `queued` response. The gateway runs the call itself, on any upstream, and keeps its events. `GET /openai/v1/responses/{id}` returns the state. With `?stream=true&starting_after=N` it replays and follows the events as SSE. `POST /openai/v1/responses/{id}/cancel` stops the call. Settings: `responses.background` (`maxRunning` 64, `staleAfter` 30s, `maxEvents` 5000, `drainOnStop` 5s). Over `maxRunning`: `429` `background_capacity`. Details: [background responses](../../docs/background.md).

## The adapter matrix

What each upstream wire does with each endpoint and special create field (pass, emulate or refuse) is declared in `src/matrix.rs`. The table is generated into [the adapter matrix](../../docs/adapter-matrix.md), and a test fails when it differs. A provider can narrow it with `supports`, and a Responses provider that keeps no response (llama.cpp) says so with `keepsResponses: false`, so its `previous_response_id` is emulated from the store.

## Conformance

OpenAI's Python and JavaScript SDKs run against the gateway in CI: `tools/ci/conformance.sh`. Details: [the conformance suite](../../docs/conformance.md).

## Signed agents

`identity.signedAgents` (off when absent) is the path of the in-cluster cloud agent: its calls come signed with its
workload key through `another-signer`, straight to this port, and the person's device-signed prompt envelope
(`Prompt-User-Signature`, `Prompt-Binding`) says who pays. The envelope must be the calling agent's. Details: signed
agents.

A call is signed by a workload key of kind `agent` (the chat agent) or `orchestrator` (the orchestrator's 24-hour workload
leaf, named `<namespace>/<serviceaccount>`). The list is closed: a record of any other kind is `403 agent_key_required`.
`azp` is the workload record's name. `prompt.anyAgentWorkloads` names workloads by that same name, so an orchestrator leaf
that carries another agent's envelope is listed as `<namespace>/<serviceaccount>`.

The signed body is `application/vnd.another.cose+cbor-seq; v=1` and nothing else: one `COSE_Sign1` for a body of at most
4096 bytes (no `Stream-Header`), a stream for a larger one (`Stream-Header` holds the configuration item and the header
item). A call with no body keeps `Request-Signature`. The gateway hands the provider the inner body and the inner content
type, never the COSE framing. The old media type, an unknown `v` and a body that is not the form it names are refused:
415 `unsupported_media_type` for a media type, 401 `signature_refused` for the rest. Answers are not signed and a success
does not change: the model's answer stream is `adam-llm-stream`.

**A refusal on this path is never JSON**, whoever refuses it (the path itself, the budget, a rate limit, the request, the
router, or the provider before any answer began). A caller that asks for the model's stream (`Accept: application/cbor-seq`)
gets that stream's own error item, `[5, {class, retryable, message}]`, alone: class 3 for the gateway's refusals, 0, 1 or 2
for the provider's, `retryable` for 429, 502, 503 and 504. The item has no code, so the gateway's code is the response
header `Error-Code`. Any other caller (JSON, SSE or no `Accept`) gets the signed wire's answer form: item 0 of
`adam-cose-stream` (`AnswerConfig::named(Kind::Bytes)`), then CrateStack's `{code, message, details: {error_code}}` in CBOR, with
`Content-Type: application/vnd.another.cose+cbor-seq; v=1`. `code` is CrateStack's by status (`unauthenticated`,
`permission_denied`, `not_found`, `invalid_argument`, `resource_exhausted` for 402 and 429, `unavailable`); `error_code` is
the word the JSON body had as `error.code` (`prompt_expired`, `budget_exhausted`, ...), or the provider's own. Status and
`Retry-After` stay. Not covered: a path no route has (an empty 404, before the layer), and the WebSocket mode's `error`
events, which are OpenAI's protocol. The edge path keeps its JSON.

## Ports

Each is a trait with a first adapter and a fake in `testkit`.

| Port | Module | First adapter |
|---|---|---|
| `ModelProvider` | `provider`, `provider_ws`, `provider_chat`, `provider_deepinfra`, `provider_openrouter`, `provider_fireworks`, `provider_together`, `provider_mistral`, `provider_anthropic`, `provider_bedrock`, `provider_vertex`, `provider_gemini` | `OpenAiCompatible`: a bearer key from a file, `/responses` passed through over SSE (and `/responses/input_tokens`, when the provider lists it). Each adapter has `count_input_tokens`, which by default says it cannot count. `OpenAiWebSocket`: the same over the Responses WebSocket mode. `ChatUpstream<A>`: a Chat Completions upstream translated at the edge, with one `ChatAdapter` per wire for what differs (the request's field names, the reasoning and usage fields, the finish reasons, the error body; ADR-AG-0005): `DeepInfra`, `OpenRouter`, `Fireworks`, `Together` and `Mistral`, each documenting what it relies on as verified or not. `ChatCompletions` is `ChatUpstream<SelfHosted>`, for a self-hosted server, with the `chat` block. `AnthropicMessages`: Anthropic's Messages API. `AnthropicBedrock`: Anthropic's models on Amazon Bedrock (`InvokeModelWithResponseStream`, an Amazon Bedrock API key as a bearer key, AWS's event-stream framing read by `eventstream`). `AnthropicVertex`: the same Messages body on Google Cloud Vertex AI (`upstreamWire: anthropic_vertex`), with the model in the path and an OAuth2 token made from a service account key (`vertex.credentials`). `GeminiGenerateContent`: Gemini's native API |
| `Transcriber` | `transcribe`, `provider_openai_audio`, `provider_whispercpp` | `OpenAiAudio`: OpenAI's file API, `POST {baseUrl}/audio/transcriptions` (`upstreamWire: openai_transcriptions`). `WhisperCpp`: whisper.cpp's native server, `POST {baseUrl}/inference` (`upstreamWire: whisper_cpp`). The door is `transcriptions`; the port takes a file or raw PCM, and the live session (`speech_stream`) calls it with PCM. Details: [speech to text](../../docs/speech.md) |
| `Synthesizer` | `synthesize`, `provider_openai_speech` | `OpenAiSpeech`: OpenAI's speech API, `POST {baseUrl}/audio/speech` (`upstreamWire: openai_speech`), which OpenAI, DeepInfra and self-hosted servers speak. The door is `synthesis`; the port returns the audio as chunks, which the door forwards as they arrive. Details: [text to speech](../../docs/speech.md#text-to-speech) |
| `Catalogue` | `catalogue` | `ConfigCatalogue`, from the configuration file: the only adapter today. The port is async and takes the caller (`None` for the public model list), which this adapter ignores, so a per-caller view can come later without a change in the doors. A database adapter is planned (ADR-AG-0010, proposed). `/readyz` reads `all_models`, which has no caller |
| `UsageSink` | `usage` | `OtelLogSink`, `JsonLinesSink` |
| `Billing` (`record_usage`) | `debit` | `DebitQueue` and `DebitingSink` over `adam-billing`; `FakeBilling` in tests |
| `BudgetSource` | `budget`, `budget_treasury` | `TreasuryBudget`: adam-treasury's `getAllowed` through `adam-billing`. `Unwired` when the file names no source |
| `ProjectAccess` | `project::access` | `HttpProjectAccess`: the orchestrator says who is of a shared project and who owns it, on every call. `FakeProjectAccess` and the `project_access_conformance!` macro in `testkit` ([projects](../../docs/projects.md)) |
| `PledgeVerifier` | `project::pledge` | `SignedAgents`: who signed a project owner's statement |
| `CallerIdentity` | `identity` | `EdgeHeaders`, `OpenForDevelopment` |
| `ResponseStore` | `store` | `RedisResponseStore` (the limits' Redis client) and `MemoryResponseStore`; `FailingResponseStore` in `testkit` |
| `DocumentText` | `document`, `document_pdf`, `files`, `input_files` | `PdfInChild`: a PDF's text through `pdf-extract` 0.12.1 in a child of this binary (see below). `PlainText` (a UTF-8 check and the 256 KiB cap) and `NoDocumentText` (refuses every call); `FakeDocumentText` and the `document_text_conformance!` macro in `testkit`. `StandardReader` sends a PDF to the PDF adapter and any other kind to `PlainText`. `files` checks an `input_file`: a `file_id` (through `FileSource`) or a base64 `data:` URL, at most 10 MiB, type read from the bytes; a `file_url` is refused and the marked text that replaces it (ADR-AG-0009). `input_files` calls them for a provider whose `files` is `extract` ([a person's files](#a-persons-files)) |
| `FileSource` | `file_source`, `file_source_s3` | `S3FileSource`: a `file_id` (`file-<thread uuid>-<sha256>`, matched whole, lower case) to the object `<prefix><hex(sha256(caller's account))>/<thread>/<sha256>` (prefix `files/` by default), read with the gateway's read-only S3 client: raw (no gzip undone), at most 10 MiB (a `Content-Length` over it is refused before the body is read), and the bytes must hash to the id (else `Corrupt`, never returned). The account is the caller's, never the request's, so another account's id is `NotFound`, the same answer as an absent object or a malformed id. Settings: `files.store.s3`. `NoFileSource` (refuses every call); `FakeFileSource` and the `file_source_conformance!` macro in `testkit`, which `S3FileSource` runs against a stub S3 (`tests/file_source_s3.rs`). `CachedFileSource` (`file_cache`) keeps the bytes per replica, by account and id: 128 MiB, 10 minutes, successes only. `files::resolve_input_file` and `input_files::Files` use the port ([a person's files](#a-persons-files); ADR-AG-0009) |

### A person's files

A client uploads each file once, under the person's account, and a call names it by id: `{"type": "input_file", "file_id": ...}` or `{"type": "input_image", "file_id": ...}` (ADR-AG-0009, amended). It is **off unless configured**: a provider with no `files` setting is not touched. Details, settings and refusal codes: [a person's files](../../docs/files.md).

| Setting | What it does |
|---|---|
| `files.store.s3` | The bucket the files are in. Absent: a file by id is refused (`input_file_unsupported`); an inline file or image still works |
| `providers[].files` | `native` (the Responses wire passes the file on with its bytes), `extract` (the gateway sends its text, marked as data) or `refuse`. Absent: the provider's calls are not touched |
| `providers[].imageFormats` | The image formats the provider takes (`png`, `jpeg`, `gif`, `webp`); any other is converted to PNG. Absent: what its upstream wire is known to take. Only with `files` |

### The PDF reader's child

`PdfInChild` runs `adam-gateway document-text <max text bytes>` (a subcommand handled before any configuration, telemetry or
runtime): the PDF on standard input, its text on standard output. A hostile file can then kill only the child. The text path of a provider's `files: extract` calls it (ADR-AG-0009).

| Limit | Value |
|---|---|
| Environment | none (`env_clear`) |
| Wall clock | the call's `timeout`, 15 s by default; past it the child is killed (`TimedOut`) |
| Memory | `RLIMIT_AS` = what the binary already maps + 256 MiB |
| CPU, files | 10 s CPU; no file written (`RLIMIT_FSIZE` 0, no core file); 16 open files; `no_new_privs` |
| Concurrency | one parse at a time per replica; a call that waits over 5 s is `Busy` |
| Text | over the cap (256 KiB) is `TooLarge`, never cut; a panic, a signal or a non-zero exit is `Unreadable` |
| Cache | extracted text by SHA-256, at most 32 MiB per replica |

The limits are Linux's; elsewhere the child refuses to parse. They are set through `rustix`'s safe calls, so `unsafe_code = "forbid"` holds.


## Compact

`POST {openai}/responses/compact` shrinks a conversation into a `compaction` item. A provider that declares `compact` is called as it is. Any other is asked for a summary. Details: [compact](../../docs/compact.md).

## Telemetry

The gateway starts `adam_service`'s telemetry as every other service (`telemetry:` in its file). The GenAI signals ride
beside the standard ones on the same exporter and resource, so a dashboard joins them by `service.name` and by trace. The
shared crate exports `http_requests_total`, `http_request_duration_seconds`, `rpc_requests_total`,
`dependency_failures_total` and the request span.

GenAI follows `open-telemetry/semantic-conventions-genai` v0.1.0 (*verified 2026-11-30*): a `CLIENT` inference span per provider
call, the metrics `gen_ai.client.inference.*` and `gen_ai.server.*`. The gateway's own are `llm_usage_missing_total`,
`llm_usage_sink_failures_total`, `llm_response_store_failures_total` (by `operation`), `llm_response_upstream_delete_failures_total`, `llm_budget_decisions_total`, `llm_reconcile_total` (by `outcome`, from the reconciler job), `llm_rate_limited_total` (by `model` and `scope`), `llm_streams_active`, `llm_flush_delay_seconds` and
`llm_flush_late_total`, `llm_upstream_fallbacks_total`, `llm_upstream_pick_total` (by `model`, `provider` and `reason`). **At its default log level the gateway exports no prompt, completion, instruction, reasoning or key**; the DEBUG and TRACE logs of a provider's refusal are off by default and can quote them ([docs/logging.md](../../docs/logging.md)). No metric label names an
account. `traceparent` goes to the provider.

The usage record's `reasoning_tokens` is absent when the provider did not report it, and then so is the trailer's key 4:
unknown is not zero. llama.cpp's `/v1/responses` sends no `output_tokens_details` and streams reasoning as text, so a
llama.cpp model's reasoning count is unknown (*verified 2026-11-30*, `tools/server/server-task.cpp` on `master`).

## Tests

`tests/compact.rs` runs the compact stream on a paused clock (first token, 50 ms flush, 16-delta early flush, keep-alive, error items) and over a socket (SSE, the compact stream, negotiation). `tests/api.rs` (a stub provider: time to first byte, usage, errors, budget, identity),
`tests/model_list.rs` (golden JSON, the load rules, price formatting, the effort refusal),
`tests/responses_compact.rs` (compact passed through and emulated on three stubs, the summary a later create carries, a malformed blob, a foreign item, identity, budget, metering),
`tests/websocket.rs` (a stub upstream over WebSocket: the same SSE answer, compact stream and usage facts as the SSE adapter, a provider error event, a refused upgrade, `websocket_then_sse`, a close in the middle; and `measure_memory_and_first_token_per_stream`, ignored, run by hand),
`tests/chat_completions.rs` (a Chat Completions stub: the same compact stream and usage facts as the Responses adapter, the Responses SSE and object, reasoning, tool calls in pieces, the request translation per flavour, refusals, cut and error streams, an OpenRouter-shaped stream),
`tests/provider_adapters.rs` (one stub per named Chat Completions provider, answering from `tests/fixtures/chat/<provider>/` in reads of 7 bytes: each provider's names for the limit, the effort and the usage option, the bearer key and no caller headers, text, reasoning, usage and tool calls read the same, each error body reshaped as OpenAI's with its status, OpenRouter's error after the `200`),
`tests/file_source_s3.rs` (a stub S3: the `FileSource` conformance suite, another account's id answers `NotFound` under its own prefix, gzip left as stored, the 10 MiB cap, a forged object), `tests/files_wiring.rs` (a person's files toward the provider: `native`, `extract`, `refuse`, an image by id and a GIF converted, the newest turn first and the rest named, the budget, the cache across a chain, each refusal code, input token counts),
`tests/anthropic.rs` (an Anthropic stub: summed input counts, thinking, tool calls in pieces, the Responses SSE and object, the headers and the required `max_tokens`, the error reshaped, cut and error streams),
`tests/messages.rs` (the Anthropic Messages front door: a whole answer, the stream's event order, a tool-use round trip through an Anthropic provider, the budget refusals, Anthropic's error shape, a failure mid-answer, stop sequences, the model list),
`tests/chat_front_door.rs` (the legacy Chat Completions front door: translation, both answer forms, tool calls, reasoning, the usage chunk, refusals, the legacy headers, identity and balance),
`tests/bedrock.rs` (a Bedrock stub that answers in event-stream frames split across reads: the path with the model id, the bearer key, `anthropic_version` and no `model` or `stream` in the body, summed input counts, AWS's error reshaped, an exception mid-stream, cut and corrupt streams, refusals),
`tests/anthropic_vertex.rs` (a Vertex AI stub with its token endpoint: the `:streamRawPredict` path, the bearer token, `anthropic_version` in the body, the token reused, a refused token replaced, the error reshaped),
`tests/gemini.rs` (a Gemini stub: cached and thinking counts, thoughts as reasoning, a signed tool call and its stateless round trip, the stream path and key header, errors, a cut stream, refusals),
`tests/signed_agents.rs` (a signed agent's call billed to the person who signed the prompt, each refusal, the headers that stay out of the upstream call),
`tests/responses_store.rs` (stored responses on the stubs: two accounts, `previous_response_id`, paging, 501, a store that is down),
`tests/responses_redis.rs` (the Redis store: TTLs, isolation, `purge-account`, the event log; needs `ANOTHER_TEST_REDIS_URL`),
`tests/background.rs` (background create, retrieve, follow, cancel, capacity, metering, ownership),
`tests/adapter_matrix.rs` (the matrix and its generated page),
`tests/reconcile.rs` (the reconciler against a fake S3 and a fake adam-treasury that answers `replayed`, `accepted` and `refused`: the window, the unmetered and duplicate records, the cache-write switch, parity with the live debit, a failed read, the subcommand's exit codes),
`tests/telemetry.rs`, `tests/collector_formula.rs`, `tests/config_file.rs`, `tests/key_in_logs.rs`. The tests named
`slice_N_*` stay ignored until their slice lands. None reaches the network.

## The CPU bench

`cargo bench -p adam-gateway --bench compact` times the stream path with no network and no model: the SSE reader, the usage tap and `compact()`, per event, on answers of 500 and 4,000 tokens. It prints p50, p99 and mean in nanoseconds.

## API catalogue

`GET` and `HEAD /.well-known/api-catalog` answer on the one listener, with no edge header needed, with no credential (ADR-0070). It lists the Responses API and the model list.
The `catalog:` block of the file is required. `baseUrl` is the public origin. Each API has an `anchor`, a `title`, a `status` link and a `serviceDoc` or `serviceDesc` link.
The chart's `config.catalog` holds structural defaults, and a deployment sets `baseUrl` and the documentation links.
The shape and the rules are RFC 9727's linkset.

A person's own model keys (off by default): [docs/own-keys.md](../../docs/own-keys.md).
