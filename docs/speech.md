# Speech to text

Reference for `POST /openai/v1/audio/transcriptions` and the configuration behind it. The gateway proxies speech to whatever
upstream its configuration names. It never knows where a model runs: a hosted API and a whisper.cpp server on the operator's own
machines are each one `baseUrl` and one adapter.

This slice serves transcription of an uploaded file. The live WebSocket session and text to speech come later, on the same port.

## The request

`POST {openai}/audio/transcriptions` (default `/openai/v1/audio/transcriptions`) takes `multipart/form-data`. Like the other
doors it has no authentication of its own: the caller is the identity the edge stamps (`identity.mode`).

| Field | Required | Value |
|---|---|---|
| `file` | yes | The audio. WAV with PCM or IEEE float samples, in this version |
| `model` | yes | A catalogue model with `kind: transcription` |
| `language` | no | An ISO 639-1 code in lower case, such as `fr`. Without it the upstream detects the language |
| `response_format` | no | `json` (default), `text` or `verbose_json` |

Any other field is refused with 400 `unsupported_parameter`. The gateway does not ignore a `prompt` or a `temperature`, because
that would answer a different question. `srt` and `vtt` are refused with 400 `unsupported_response_format`.

## The answer

| `response_format` | Body | Where `billing_id` is |
|---|---|---|
| `json` | `{"text", "usage"}` | `usage.billing_id` |
| `verbose_json` | `{"task", "language", "duration", "text", "segments", "usage"}` | `usage.billing_id` |
| `text` | The transcript, `text/plain` | The `x-billing-id` header |

- `usage` is `{"type": "duration", "seconds": N}`, where `N` is the billed seconds.
- `duration` is the length the gateway measured, never the upstream's claim.
- `language` is the upstream's, else the caller's hint, else an empty string.
- `segments` are `{id, start, end, text}`, empty when the upstream gives none. `verbose_json` needs an upstream model that
  returns segments.
- `billing_id` is left out when the gateway's usage sink does not debit, and never `null`.

## The audio and its length

The gateway reads the WAV header and counts the bytes of the `data` chunk. It trusts no length the caller wrote: a `data` size past
the end of the file counts only the bytes there, and the frame size must agree with the channels and the sample size. A file it
cannot measure is refused with 400 `unsupported_audio_format`, and the message lists the accepted formats. Opus and OGG are not
read yet.

| Setting | Default | Refusal |
|---|---|---|
| `speech.transcription.maxSeconds` | 120 (1 to 7200) | 413 `audio_too_long` |
| `speech.transcription.maxBodyBytes` | 26214400, which is 25 MiB (1 to 268435456) | 413 `request_too_large` |

## The steps of a call

1. The caller, from the edge's stamp (401 `missing_identity`).
2. The form, the audio and its length (the 400s and 413s above).
3. The model: unknown is 404 `model_not_found`. A text model is 400 `endpoint_not_supported_for_model`.
4. The model's rate limit and the cap on calls in flight, when configured.
5. The balance, `getAllowed` as the text doors ask it: refused is 402 `budget_exhausted`, and no answer is 503
   `budget_unavailable`. A call is never let through unmetered.
6. The upstream call.
7. The usage event, after the answer, from a task of its own.

A refusal at steps 1 to 5 never reaches the upstream and is not billed.

## Billing

One debit event on the usage sink, and so on the debit queue and its outbox:

| Meter | Quantity | Dimension | Event id |
|---|---|---|---|
| `audio.seconds` | The audio's seconds, rounded up, at least 1 | `model`, the catalogue id | `<billing_id>:seconds` |

The usage record has `operation: transcription`, `audio_ms` (the measured length) and `billed_seconds`, and the usual `account_id`,
`model`, `provider` and `event_id`. Its token counts are zero. It holds no audio and no text. The reconciler reads
`billed_seconds` and builds the same batch. The price is the price book's, as for tokens: the gateway prices nothing.

An upstream's refusal (4xx or 5xx) is passed back with its status and an OpenAI error object, and is not billed. An upstream that
does not answer is 502 `provider_unavailable`, or 504 `provider_timeout`.

## Privacy

Nothing is kept. The audio and the text are in memory for the call. Neither is written to disk or to a log, and the file's name
is never sent upstream: the adapters send `audio.wav`. Logs carry the model, the provider, the status and counts only. A refusal
from the upstream is logged as the text doors log theirs (`docs/logging.md`).

## Configuration

A provider declares the wire, and a model its kind. `config.example.yaml` has both.

```yaml
speech:
  transcription: { maxSeconds: 120, maxBodyBytes: 26214400 }
providers:
  - id: speech-hosted
    baseUrl: https://speech.example.invalid/v1
    wires: [transcriptions]
    upstreamWire: openai_transcriptions   # or whisper_cpp
    apiKey: { file: /secrets/provider-speech/apiKey }
models:
  - id: example-transcription-model
    kind: transcription
    provider: speech-hosted
    providerModel: example-transcribe
```

- `wires: [transcriptions]` goes with `upstreamWire: openai_transcriptions` or `whisper_cpp`, and with nothing else. A speech
  provider speaks no text wire and reads no person's file.
- A `kind: transcription` model names one `provider` and `providerModel`, never `upstreams`. Its `contextLength`,
  `maxCompletionTokens` and `displayPricing` may be left out, and its modalities default to `[audio]` in and `[text]` out.
- A text model may not name a speech provider, and a speech model is refused by the text doors.
- The door is mounted under the OpenAI surface prefix only, as the other OpenAI routes are.

## The adapters

| `upstreamWire` | Call | The gateway sends |
|---|---|---|
| `openai_transcriptions` | `POST {baseUrl}/audio/transcriptions` | `file`, `model`, `language` when given, `response_format` (`verbose_json` only when the caller asked for it, else `json`) |
| `whisper_cpp` | `POST {baseUrl}/inference` | `file`, `response_format`, and `language`, or `detect_language=true` without a hint |

OpenAI, DeepInfra, Groq and whisper.cpp's OpenAI-compatible server speak the first. A whisper.cpp server serves the one model it
was started with, so its `providerModel` only names it in the gateway's records. Each adapter's module documentation says what it
relies on, and marks what is *verified* (with the date and the source) and what is *unverified*.

## The port

`Transcriber` (`transcribe.rs`) takes audio, a model, an optional language and whether segments are wanted, and returns the text
with optional segments. The audio is a whole file, or raw PCM (16 kHz, mono, signed 16-bit little endian), which the adapters
wrap as a WAV file for their upstream. A later live session reuses the same port.
