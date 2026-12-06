# Speech to text

Reference for `POST /openai/v1/audio/transcriptions` and the configuration behind it. The gateway proxies speech to whatever
upstream its configuration names. It never knows where a model runs: a hosted API and a whisper.cpp server on the operator's own
machines are each one `baseUrl` and one adapter.

Two doors serve it: transcription of an uploaded file, and [the live session](#the-live-session), a dictation over a WebSocket. Text to speech comes later, on the same port.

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
wrap as a WAV file for their upstream. The live session calls the same port with PCM.

## The live session

`GET {speech}/stream` (default `/speech/v1/stream`) is a WebSocket upgrade on the `speech` surface (`surfaces.speech.basePath`,
default `/speech/v1`). A client sends audio as it is spoken and gets text back as segments close.

- **Who.** The caller is read from the edge's stamp before the upgrade, as the Responses WebSocket mode does. No identity is a
  plain 401 and no upgrade. An edge in front checks a signed ticket and each signed message, and forwards each payload as one
  binary frame with its stamp on the upgrade request. The gateway checks no signature: it trusts the stamp.
- **A frame is one CBOR map with integer keys.** Key `0` is the message type. A text frame, a map that is not one, a key of the
  wrong type or an unknown type is `error bad_message`. A key the table does not name is ignored.

| Direction | Message | Type (key 0) | Other keys |
|---|---|---|---|
| Up, first | `start` | 1 | `1` `codec` (`"opus"` or `"pcm16"`), `2` `rate` (16000), `3` `channels` (1), `4` `language` (text, optional), `5` `model` (text, optional) |
| Up | `audio` | 2 | `1` `seq`, `2` data: an array of Opus packets (bytes), or one byte string of PCM for `pcm16` |
| Up | `stop` | 3 | none |
| Down | `ready` | 16 | `1` `max_secs` |
| Down | `partial` | 17 | `1` `segment`, `2` `text` |
| Down | `final` | 18 | `1` `segment`, `2` `text` |
| Down | `done` | 19 | `1` `billed_secs`, `2` `billing_id` (text, present when the gateway debits) |
| Down | `error` | 20 | `1` `code` (text) |

- **Audio.** `pcm16` is signed 16-bit little-endian, 16 kHz, mono. Opus packets are 16 kHz mono, one packet for 20 ms usually; any
  packet length Opus allows decodes, and a packet over 4096 bytes is refused. `seq` must grow with each `audio` message. A client
  cancels by closing the socket.
- **`model`** is a catalogue id of `kind: transcription`; unknown, or a text model, is `bad_message`. Without it the session uses
  `speech.stream.defaultModel`, else the catalogue's only transcription model, else `error speech_unavailable`.
- **The errors** are `out_of_credit`, `speech_unavailable`, `bad_audio`, `bad_message` and `time_limit`. Before `ready`, an error
  is followed by the close. After it, the gateway sends the finals owed, then `error`, then `done`, then closes. A person with
  `maxSessionsPerPerson` sessions open gets a 429 `too_many_sessions` at the upgrade, which is not a message.

### Segments

The gateway decodes Opus to PCM itself (`opus-decoder`, pure Rust, so the static image is unchanged) and cuts the audio into
20 ms windows. It holds one open segment in memory and nothing else.

- A window whose RMS is under `silenceRms` is quiet. Quiet with no segment open is dropped.
- A segment closes after `silenceMs` of quiet (600), keeping 200 ms of it, or at `maxSegmentMs` (15 s). `stop`, a limit or an idle
  close close the open one too: its final is owed.
- About each `partialIntervalMs` (1 s) of new audio in the open segment, the segment goes upstream again for a `partial`. When
  it closes it goes once more for its `final`. `segment` counts from 0; a `partial` and the `final` of a segment share its number.
- Each call is the `Transcriber` port with the PCM as a WAV file. An empty `partial` is not sent.

### Limits

| `speech.stream` key | Default | Effect |
|---|---|---|
| `maxSessionSeconds` | 120 (1 to 3600) | Seconds of audio. Then `error time_limit`, after the finals owed. `ready` says it. The wall clock is capped at twice it |
| `idleSeconds` | 30 (1 to 600) | No audio for this long: the finals owed, `done`, close. Also the wait for `start` |
| `maxSessionsPerPerson` | 2 (1 to 100) | Open at once on a replica |
| `silenceMs` | 600 (100 to 10000) | Quiet that closes a segment |
| `maxSegmentMs` | 15000 (1000 to 30000) | The longest segment |
| `partialIntervalMs` | 1000 (200 to 10000) | New audio between partials |
| `silenceRms` | 400 (1 to 10000) | The quiet threshold, 16-bit scale |
| `maxFrameBytes` | 65536 (1024 to 1048576) | The largest frame |
| `defaultModel` | the only transcription model | The model of a `start` with none |

### Billing

- The balance is asked at `start` (as `getAllowed` is for the file door): no credit is `error out_of_credit`, and no answer is
  `error speech_unavailable`, so a session is never let through unmetered. It is asked again before each new minute of audio.
  A refusal ends the session after the finals owed.
- The seconds billed come from the decoded samples received. They are not the wall clock and not the audio sent upstream again.
- One `audio.seconds` debit for each full minute, put on the queue as the minute completes, and one for the rest at the end,
  rounded up. Quantity is the block's seconds, dimension `model`, event id `<billing_id>:seconds:<n>` with `n` from 0. The
  reconciler builds the same blocks from `billed_seconds`.
- The usage record has `operation: transcription`, `audio_ms`, `billed_seconds`, `upstream_audio_ms` (resends included),
  `segments` and `first_partial_ms`. It has no text and no audio, and it debits nothing again.
- When the upstream fails the session ends with `error speech_unavailable`. The audio of the segment it could not read is not
  billed; what came before that segment, and every minute already debited, is. A client that closes is billed for what it sent.

### Privacy

No audio or text is written to disk or to a log. The log line at the end of a session carries `segments`, `billed_seconds` and the
reason it ended.
