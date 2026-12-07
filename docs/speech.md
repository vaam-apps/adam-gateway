# Speech

Reference for `POST /openai/v1/audio/transcriptions`, `POST /openai/v1/audio/speech` and the configuration behind them. The
gateway proxies speech to whatever upstream its configuration names. It never knows where a model runs: a hosted API and a
server on the operator's own machines are each one `baseUrl` and one adapter.

Three doors serve it: transcription of an uploaded file, [the live session](#the-live-session), a dictation over a WebSocket, and
[text to speech](#text-to-speech). Everything up to the live session is speech to text.

## The request

`POST {openai}/audio/transcriptions` (default `/openai/v1/audio/transcriptions`) takes `multipart/form-data`. Like the other
doors it has no authentication of its own: the caller is the identity the edge stamps (`identity.mode`).

| Field | Required | Value |
|---|---|---|
| `file` | yes | The audio. WAV with PCM or IEEE float samples, in this version |
| `model` | yes | A catalogue model with `kind: transcription` |
| `language` | no | An ISO 639-1 code in lower case, such as `fr` or `en`. Leave it out to have the language detected. A code fixes the language: it is faster and avoids a wrong guess on a short clip. `language=auto` is refused with 400 `invalid_language`; leaving the field out is how you ask for detection |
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
| `whisper_cpp` | `POST {baseUrl}/inference` | `file`, `response_format`, and `language`: the caller's code, or `auto` when the caller names none |

The `whisper_cpp` adapter never sends `detect_language`: whisper.cpp documents that flag as "exit after automatically detecting language" (the `--detect-language` help in `examples/server/server.cpp`, v1.7.6), so the server would return empty text. `language=auto` detects the language and transcribes.

OpenAI, DeepInfra, Groq and whisper.cpp's OpenAI-compatible server speak the first. For DeepInfra, `baseUrl` is
`https://api.deepinfra.com/v1/openai`: its docs name `/v1/openai/audio/transcriptions` with the same `file`, `model`, `language`
and `response_format` fields, so the adapter needs no change. Not verified, for want of a key: that each of
`openai/whisper-large-v3-turbo`, `Qwen/Qwen3-ASR-1.7B` and `mistralai/Voxtral-Mini-3B-2507` is served on that path, and which of
them makes `verbose_json`. A whisper.cpp server serves the one model it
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

## Text to speech

`POST {openai}/audio/speech` (default `/openai/v1/audio/speech`) is OpenAI's speech API: JSON in, audio bytes out. Like the other
doors it has no authentication of its own: the caller is the identity the edge stamps. It is on when the catalogue has a model
of `kind: speech`.

### The request

| Field | Required | Value |
|---|---|---|
| `model` | yes | A catalogue model with `kind: speech` |
| `input` | yes | The text. At most `speech.synthesis.maxInputChars` characters |
| `voice` | no | A voice name: letters, digits, `_`, `.` and `-`, at most 64. Else the model's `defaultVoice`, else none is sent |
| `response_format` | no | `mp3` (default), `opus`, `aac`, `flac`, `wav` or `pcm` |
| `speed` | no | 0.25 to 4 |

- Any other field, such as OpenAI's `instructions` or `stream_format`, is refused with 400 `unsupported_parameter`. Other 400s:
  `invalid_json`, `missing_field`, `empty_input`, `invalid_parameter` (a field of the wrong type, or `speed` out of range),
  `unsupported_response_format`, `invalid_voice` and `input_too_long`. A body far over what the limit can need is a 413.
- The gateway asks the upstream for the format named, and does not convert. A format the upstream does not make (DeepInfra has no
  `aac`) is the upstream's 400, passed back and not billed.
- A model that lists `voices` accepts those only. A voice goes into the usage record, so it must be a name.

### The answer

The audio, with `content-type` `audio/mpeg`, `audio/opus`, `audio/aac`, `audio/flac`, `audio/wav` or `audio/pcm` by the format
asked. The type is the gateway's, not the upstream's header. The `x-billing-id` header carries `billing_id` when the gateway's
usage sink debits, and is absent otherwise.

The audio is forwarded as the upstream sends it, so playback can start before the text is finished. The gateway waits for the first
chunk before it answers: an upstream that sends nothing, or JSON where audio belongs, is 502 `provider_unavailable`. After that,
an upstream that breaks off, sends more than `maxAudioBytes` or runs past `timeoutSeconds` ends the answer with a broken
connection, so the caller never takes a cut audio for a whole one.

### The steps of a call

1. The caller, from the edge's stamp (401 `missing_identity`).
2. The body and the length of `input`. Unknown model is 404 `model_not_found`; a text or transcription model is 400
   `endpoint_not_supported_for_model`, as the text doors and the transcription door answer for a speech model.
3. The voice, against the model's list.
4. The model's rate limit and the cap on calls in flight, when configured.
5. The balance, as for transcription: refused is 402 `budget_exhausted`, no answer is 503 `budget_unavailable`.
6. The upstream call, and the audio.
7. The usage event, once the audio is sent.

A refusal at steps 1 to 5 never reaches the upstream and is not billed. An upstream's 4xx or 5xx is passed back with its status and
an OpenAI error object, and is not billed. One that does not answer is 502 `provider_unavailable`, or 504 `provider_timeout`.

### Billing

| Meter | Quantity | Dimension | Event id |
|---|---|---|---|
| `tts.characters` | The Unicode scalar values of `input` | `model`, the catalogue id | `<billing_id>:characters` |

- **What is counted.** `input.chars().count()` in Rust: scalar values. Not bytes (`é` is 2 in UTF-8, 1 here), not UTF-16 units
  (an emoji is 2 there, 1 here), not grapheme clusters (`e` and a combining accent are 2 here). It is the same count that
  `maxInputChars` limits.
- **The usage record** has `operation: speech`, `input_chars`, `audio_bytes` and `voice` when there is one, and the usual
  `account_id`, `model`, `provider` and `event_id`. Its token counts are zero. It holds no text and no audio. The reconciler reads
  `input_chars` and builds the same debit. The price is the price book's.
- **When it is billed.** When the audio has been sent to its end, or when the caller leaves early (the provider did the work). Not
  when the upstream refuses, breaks off, or is cut at a limit.

### Configuration

```yaml
speech:
  synthesis: { maxInputChars: 4096, maxAudioBytes: 33554432, timeoutSeconds: 120 }
providers:
  - id: tts-hosted
    baseUrl: https://tts.example.invalid/v1
    wires: [speech]
    upstreamWire: openai_speech
    apiKey: { file: /secrets/provider-tts/apiKey }
models:
  - id: example-speech-model
    kind: speech
    provider: tts-hosted
    providerModel: example-tts
    voices: [example-voice-a, example-voice-b]
    defaultVoice: example-voice-a
```

| `speech.synthesis` key | Default | Effect |
|---|---|---|
| `maxInputChars` | 4096 (1 to 100000) | The longest `input`. OpenAI's own limit is 4096. Over it, 400 `input_too_long` |
| `maxAudioBytes` | 33554432, 32 MiB (1 to 268435456) | The most audio one answer may carry |
| `timeoutSeconds` | 120 (1 to 900) | The longest a call may take, request to last byte |

- `wires: [speech]` goes with `upstreamWire: openai_speech` and with nothing else, as `transcriptions` does. A `kind: speech`
  model names one `provider` and `providerModel`, never `upstreams`. Its modalities default to `[text]` in and `[audio]` out.
- `voices` and `defaultVoice` go with `kind: speech` only. The default is one of `voices` when those are listed.

### The adapter

| `upstreamWire` | Call | The gateway sends |
|---|---|---|
| `openai_speech` | `POST {baseUrl}/audio/speech` | `model`, `input`, `voice` when there is one, `response_format` always, `speed` when given |

OpenAI, DeepInfra and several self-hosted servers speak it. For DeepInfra, `baseUrl` is `https://api.deepinfra.com/v1/openai`,
and no second adapter is needed: DeepInfra's reference documents the same JSON at `/v1/audio/speech`, and the `/v1/openai/` path
answers like it. DeepInfra's native `POST /v1/inference/<model>` is not called. What the adapter relies on is in the module
documentation (`provider_openai_speech.rs`), as *verified* or *unverified*, with the date and the source.

*Verified 2026-12-07*, a live call through the gateway (6.8.0): the `openai_speech` adapter, model `hexgrad/Kokoro-82M`,
`response_format` `mp3` and no voice. DeepInfra's `/v1/openai/audio/speech` answered 200 with raw MP3 bytes (`audio/mpeg`, about
9 KB for 18 characters). The adapter needs no DeepInfra-specific code.

Not verified: which `response_format` each of `ResembleAI/chatterbox-multilingual` and `Qwen/Qwen3-TTS` makes (and the other
formats of `hexgrad/Kokoro-82M`), and the voices of the first two models.

The port is `Synthesizer` (`synthesize.rs`). It returns the audio as chunks, so no adapter buffers an answer.

### Privacy

Nothing is kept. The text and the audio are in memory for the call, and are written to no disk and no log. Logs carry the model,
the provider, the status and counts only.
