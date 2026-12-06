# adam-gateway

A model gateway. It serves OpenAI's Responses API and Anthropic's Messages API in front of the model providers you configure,
lists the models with their prices, meters every call (exact token usage as OpenTelemetry records), and checks a balance
before a call is let through. It does not price a call: the OpenTelemetry Collector does.

The repository holds the gateway and the crates it shares. The two stream codecs (`adam-llm-stream`, `adam-cose-stream`) and the request verifier (`adam-request-verify`) live in
[vaam-apps/adam-stream](https://github.com/vaam-apps/adam-stream) and are pinned by one commit in `Cargo.toml`. The Redis adapter of the verifier's ports
stays here, in `crates/adam-gateway/src/redis_store.rs`, because that repository's licence list does not cover the `redis` crate:

| Path | What it is |
|---|---|
| `crates/adam-gateway` | The service: library `adam_gateway`, binary `adam-gateway`. Its README is the reference |
| `crates/adam-context` | The rules of a conversation's context breakdown, shared with a desktop app ([its README](crates/adam-context/README.md)) |
| `crates/adam-service` | Config file loading, telemetry, the edge's identity stamp, graceful serve |
| `crates/adam-billing` | The port to the billing service and a fake for tests |
| `crates/adam-llm-load` | The load test of the compact stream |
| `charts/adam-gateway` | The Helm chart, with the Grafana dashboard in `dashboards/adam-gateway.json` |
| `docs/adr/vectors` | The test vectors the verifiers are checked against |
| `tools/postman` | A Postman collection that exercises a deployed gateway, with its sign-in |

## Endpoints

| Method and path | What it does |
|---|---|
| `POST /openai/v1/responses` | The Responses API, streamed as SSE or as the compact stream (`Accept: application/cbor-seq`) |
| `GET /openai/v1/responses/{id}/context` | How much of the context window a stored conversation uses, by category ([docs](docs/context.md)) |
| `GET /openai/v1/models`, `GET /openai/v1/models/{id}` | The model list |
| `POST /openai/v1/chat/completions` | **Legacy.** Chat Completions, for old clients. Use the Responses API ([docs](docs/chat-completions.md)) |
| `POST /openai/v1/audio/transcriptions` | Speech to text, OpenAI's file API, billed per audio second ([docs](docs/speech.md)) |
| `POST /openai/v1/audio/speech` | Text to speech, OpenAI's speech API, the audio streamed back, billed per input character ([docs](docs/speech.md#text-to-speech)) |
| `GET /speech/v1/stream` | A live dictation session over a WebSocket: Opus or PCM in, `partial` and `final` text out, billed per audio second ([docs](docs/speech.md#the-live-session)) |
| `POST /anthropic/v1/messages` | The Messages API |
| `GET /anthropic/v1/models`, `GET /anthropic/v1/models/{id}` | The model list in Anthropic's shape |
| `GET /.well-known/api-catalog` | The API catalogue (RFC 9727) |
| `GET /healthz`, `GET /readyz` | The probes |

The callers' identity comes from headers the edge in front of the gateway stamps. The gateway checks no token itself, so
only the edge's pods may reach it (the chart's network policy is required). The details are in
[the gateway's README](crates/adam-gateway/README.md).

## Run it locally

```sh
cargo run -p adam-gateway -- --config crates/adam-gateway/config.example.yaml --check   # load and validate the file
```

`config.example.yaml` is the whole configuration. Every secret is `{ file: PATH }`; the process reads no environment variable
but `HOST` and `PORT`. To run it against a provider, copy the file, set `identity.mode: open` (development only), point a
provider's `apiKey` at a file that holds your key, and start it without `--check`.

## Check a change

```sh
just check
```

`just check` runs what CI runs: `cargo fmt --check`, `cargo clippy --workspace --all-targets -D warnings`, the tests (it starts a
local Redis and a three-node Redis cluster, so `redis-server` must be installed), then `cargo deny` and `helm lint` when they
are installed. `just check-in-container` does the same inside a Rust container. CI calls the scripts in `tools/ci/`.

## Licence

No licence is granted yet. The code is public to read; all rights are reserved until the owner picks one.
