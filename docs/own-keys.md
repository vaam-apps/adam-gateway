# A person's own model keys

This page is the reference for the gateway's half of the own keys: what it knows, what it never holds, which doors it opens and
how a call on a person's key is made, counted and kept free of charge.

**Before own keys are switched on, update the reconciler.** A call on an own key writes a usage event marked `billing: none`; a
reconciler that does not read the mark would debit it. Roll the reconciler out first.

## What the gateway holds

| Where | What | Lifetime |
| --- | --- | --- |
| The directory (Redis, `ownKeys.redis`) | Per person and provider: the vault id and version, the models, the state, the daily cap and the last use | Until `forget` |
| The counters (same Redis) | Tokens of the day and of the month, per key | Two days, and until `forget all`; a `forget` of one provider keeps them |
| Memory | The key itself, read from the vault by id and version | At most 60 seconds, wiped, dropped by `forget` |

The key is in no log, trace, metric, error text, `Debug` output or Redis value. The vault holds it. The gateway's role in the
vault may read one path and nothing else.

## The closed list of providers

`openai`, `anthropic`, `openrouter`, `fireworks`, `together` and `mistral` are on when the file says so. `deepinfra` is in the
closed list but **stays off**: the file may not turn it on, and a check refuses it as an unknown provider. DeepInfra's documentation
says that a model list asked with a key that lacks the right scope is served as an anonymous caller, so a check could store a key that
was never valid as `ready`; the one route it names that needs a key (`/v1/me`) needs the `account:read` scope, which a key made for
inference does not carry (*verified* 2026-12-22 against its documentation, no real key used). It can be turned on once a check that
needs only an inference key has been tried with a real key. Each provider has one fixed `https` host in the code
(`own_keys/provider.rs`). The file only says which are on. No request, header or body names a host, and a redirect is never followed.
The paths of the model lists are *unverified* (no real call was made in writing this): a wrong one shows as a failed check on the
first real key, never as a call to another host.

## Who the person is

`person_id` of the caller is the `sub` of the person's prompt record, which the gateway verifies itself on the signed path. The edge
path has none, whatever headers it carries: a public route trusts no identity header with a person's keys. A person's own models are
therefore listed and called only on the signed path, and only when the call is spent on that person's own account
(`account_id == person_id`): an organisation's account never unlocks a key.

## The model list

A caller's own models are in their `GET /models` and `GET /models/{id}` (OpenAI and Anthropic doors), and nowhere else, on the signed
path. Any other person who asks for the name gets the answer an unknown name gets (`404 model_not_found`). A key that is `refused`,
and a key of a provider that the deployment switched off, is not listed and cannot be called; the status route leaves such a provider
out ("no news"), and says `refused` only for the provider's own refusal of a key. A call or a read of an `own.` name with
the store down answers `503 own_key_unavailable` with `Retry-After: 5`; a list never fails because of it.

## The internal API

Served on its own port (`ownKeys.internal.port`, default 3011). It admits the orchestrator's workload signature, kind `orchestrator`,
and no other kind (`403 forbidden`); a bad or missing signature is `401 unauthenticated`. It reads no `x-edge-*` header. Requests and
answers are CBOR (a JSON payload is refused with `400 bad_request`); a failure is `{class, message}` with a fixed class and message.
A rate limit of the caller's key is `429 rate_limited`, an oversize body `413 too_large`, a wrong media type
`415 unsupported_media_type`.

| Route | Answers |
| --- | --- |
| `PUT /internal/own-keys/{person}/{provider}` | body `{vaultId, version, dailyTokens}`; `200 {models}`, `422 {class: auth, quota, unreachable}`, `409 stale_version`, `400 bad_cap`, `503 vault_unavailable`, `503 store_unavailable` (the entry changed while the check ran: nothing was stored, repeat it) |
| `DELETE /internal/own-keys/{person}/{provider}` | `204` |
| `DELETE /internal/own-keys/{person}` | `204` |
| `PUT /internal/own-keys/{person}/{provider}/cap` | `204`, `404 no_key`, `400 bad_cap` |
| `GET /internal/own-keys/{person}` | `200 {providers: [{provider, state, lastUsedAt}]}` |
| `GET /internal/own-keys/{person}/served?month=YYYY-MM` | `200 {models: {name: tokens}}` |

A store that does not answer is `503 store_unavailable` with `Retry-After: 5`, and an unreadable entry or cap is never read as "no
key" or "no cap". The golden file of each answer is in `crates/adam-gateway/tests/golden/own_keys/`.

## The name of a model

`own.<provider>.<slug>`, 1 to 64 bytes of `a-z`, `0-9`, `.`, `_`, `-`. The slug is the provider's model id when it already fits;
otherwise each other character becomes `-`, then `-` and the first 8 hex digits of the SHA-256 of the exact id are appended, the
readable part cut first. The gateway keeps the name and the exact id; nobody parses a name back. A platform model id that starts with
`own.`, or a provider id that starts with `own:`, refuses the start.

## A call on an own model

A run calls the public door with the chat name as the model, on the signed path (the identity headers of a public route never
unlock a key). The Responses door, the Chat Completions door, the Messages door and the compact route serve it. Background
responses, the input token count and the speech doors refuse it with `400 own_model_unsupported`.

Served only when the call's person id is the key's owner, the call is spent on that person's own account, the provider is on, the
key is `ready` and the name is in the person's list. Anything else is `404 model_not_found`, the body an unknown name gets.
The signed record names no account kind, so the gateway cannot tell an organisation's run from a person's own; the
orchestrator refuses an own model for an organisation run before it calls the gateway.

In this order: the rate limit and the calls in flight (under one word, before any directory or vault work), the person's entry,
the daily cap, the key (cache, else the vault by id and version), an adapter for this call at the provider's fixed host. No
redirect is followed, no proxy that the environment names is used, and no header of the caller and no trace id goes to the provider.

| Answer | When |
|---|---|
| `403 own_key_refused` | The provider said 401. The key is `refused` at that version only. |
| `429 provider_limited` | The provider said 429. Its `Retry-After` passes when it is a whole number of seconds. |
| `400 provider_rejected_request` | The provider answered another 4xx (a 403 included): the caller's request. Our sentence and the provider's status. |
| `502 provider_unavailable` | Any other failure of the provider, a timeout, a redirect. The provider's words never leave. |
| `429 own_key_cap_reached` | The day's tokens are at or over the cap. The provider is not asked. `provider`, `resetsAt`, `Retry-After`. |
| `503 own_key_unavailable` | The vault is down and the cache is cold, or the directory, the cap or the counters cannot be read. |

No answer leads to a platform key or a platform model. The golden files are the `call-*` files.

**The cap and the count.** The cap counts tokens per person, provider and UTC day, and resets at 00:00:00 UTC. The estimated input
is booked on the counter in one step with the cap, before the provider is asked; the cap is the one the entry holds at that moment,
read inside the booking. A booking that cannot be written is a `503`. A call that begins under the cap finishes, so a run may pass it by
the calls in flight (see below).

The estimate is what is sent, after the history of `previous_response_id` and the files are in: text counts its bytes divided by 4,
rounded up (a text that starts with `data:` is text), a file counts its bytes divided by 4, an image a flat 1,000 tokens
(`IMAGE_TOKENS`), audio its bytes divided by 4. The model's name is not counted.

A call that ends keeps at least its booking, whatever ended it (the caller leaving, the provider's timeout, a cut answer, a restart).
It gives the booking back only when the provider refused it (401, 429) or the connection was never made. The counter then goes to:

* **the provider's count**, only when the answer came to a clean end (a completed or incomplete answer, not a failure) with a count that
  can be read: the larger of its total and its input plus its output;
* **otherwise** the larger of the booking and the input the provider counted before the end (Anthropic's opening count), plus the
  content the provider produced, in bytes divided by 4. Content is every `….delta` event the caller got (text, reasoning, refusal,
  tool-call arguments, a custom tool's input, audio transcripts, and any kind not known yet: a new kind counts its bytes, not 0), the
  arguments of a tool call that the gateway holds back until the call is complete, and, if larger, what the finished events say they
  hold (the same bytes seen as deltas and as a finished item count once). A `delta` that is an object counts every string in it. A
  finished item counts every string in it but its ids, types and role words: an interpreter's code and outputs, a tool's output, a
  patch's diff, a shell's commands, encrypted reasoning, refusal parts. An image (a partial image, or an image generation call) counts
  a flat 1,000 tokens, whatever the size of its picture; so does a string that is `data:image/<type>;base64,` followed by base64 characters only (a picture given as a data URL); any other text that starts with `data:image` counts by its length. Log
  probabilities (`logprobs`) are not content and do not count. `own_keys/watch.rs` lists the kinds in one place. A cut, a failure, a caller who left and a provider that
  never counts are all this: a provider that does not count must not make the cap meaningless.

A count is read strictly: negative, too large, not a whole number, or zero is no count. The adapters say so (`Usage::unreadable`, and
`UpstreamResponse::unreadable_usage` for a whole answer); that flag never leaves the gateway, and the platform is charged the numbers it
always was. A streamed call is settled at its last event, and when the caller leaves or the stream breaks, not when the connection is
dropped.

**Calls at the same time** each book only their input. The output of calls that are running together can pass the cap, by at most
`budget.maxInFlight` calls of one person (the cap on a person's calls in flight, ADR-AG-0004). The next call after they end is counted
whole.

**Entries.** The directory writes a random id (`eid`) each time a check stores an entry. The booking, the correction, the month's meter
and a late 401 are all tied to that id, not to the version: a key that is forgotten and stored again at the same version is another
entry, and an old call's writes do not touch it.

**What a forget keeps.** A `forget` of one provider drops its entry and its key from memory, and keeps the day's counter (it expires by
itself within two days) and the month's meter. Forgetting a key and checking it again therefore does not restart the cap, which is what
the orchestrator does when it puts an old key back; a call that ends after the forget still corrects its booking and still counts as
served. Only `forget all` (the account erase) deletes the counters and the meter, and after it nothing of a running call is written back.
(Before this rule a forget deleted the day's counter with the entry.)

**The counter's id.** The day's counter has a random id, written when it is created. A booking gives it back, and the call's later
correction and its `served` name it; both scripts (Redis and the in-memory twin) do nothing when the counter has another id. A `forget` of
one provider keeps the counter and its id; `forget all` deletes both. A call that began before a `forget all` therefore never corrects
the counter that a later key started (book 5,000, forget all, add the key, book 900: the old call's -4,900 and its `served` change
nothing).

**An unstreamed call** to an own model is streamed upstream and its whole answer is assembled here from the last terminal event of the
stream (`response.completed`, `response.incomplete` or `response.failed`), as the Chat Completions and Messages doors already do for
the providers that only stream. The read stops at that event: a connection that breaks after it, or one the provider holds open, changes
nothing for the caller. The answer is counted before it is returned, so the next call of the same run sees it. The call stops with its
caller, and what had arrived is counted. A platform model is called as before.

*Limits of an assembled call.* Deltas are counted as they come and are not stored; only the last terminal event is kept, and it is
moved, not copied. One event may be up to 16 MiB (the final answer holds the whole text); above it the caller gets the same error as
for an unreachable provider and what arrived is counted. A streamed call passes events of up to 8 MiB. There is no limit on the total.
The search for an event's end resumes where the last piece stopped, so the work grows with the size of the event and not with its
square. *The memory limit of a replica* is below.

*The memory limit of a replica.* `ownKeys.maxMemoryBytes` (default 512 MiB, at least 128 MiB) bounds what the calls on own models hold
at once. Each call counts three times its request as it is sent (the body can be 32 MiB), 1 MiB, and 16 MiB more when the caller did
not ask for a stream. A call that does not fit is `429 model_busy` with `Retry-After: 5`, before the provider is asked, and its booking
is given back; a call larger than the whole limit runs alone. Platform calls are not counted. This is an account of what a call can
hold, not a measurement, and it does not cover the moment in which a request is read and parsed before the call is admitted. The share
is given back when the call is settled.

*A model that refuses streaming* cannot be used on a person's own key: the call to the provider is always streamed for an unstreamed
caller, and a `400` stays a `400` with its fixed class (`provider_rejected_request`). It is not sent again.

*What ends the read.* The `error` event, like `response.completed`, `.incomplete` and `.failed`, ends the read: a `response.failed` that
the provider sends after an `error` event is not seen.

**`served`** (the month's meter) holds only tokens the provider counted. What is estimated goes to the day's counter alone. A call with
no count that can be read writes no usage event.

**The provider's words never leave.** An error the provider sends in a success (a `200` with an error body, `response.failed`, an
`error` event) is replaced, whole events at a time, by one sentence, before it reaches the caller or the response store. A provider
4xx other than 401 and 429 (a 403 included) is `400 provider_rejected_request` with the provider's status and no more; only a 401
marks the key refused. Metrics, warnings and spans name an own model `own`.

**No charge.** `ModelEntry.billing` has no default: the file's models say `Priced`, the own-key catalogue says `NoCharge`. A usage
event carries it (`"billing": "none"`, written only then); `Batch::for_call` makes no batch for such a call, for the live debit and
for the reconciler, and no balance is asked.

## Known limits

- **Header copies in reqwest.** The adapter of a call keeps the key in a wiped buffer and drops it with the call. The request headers
  that carry it are built by the HTTP client, which keeps its own copy until the request ends; the gateway cannot wipe it.
- **No resolved-address check of the provider host.** The host is fixed in the code and a redirect is never followed, but the
  address the name resolves to is not checked (a rebinding of a provider's name is not caught here). The network policy limits what
  the pod may reach.
- **A count that is read from a translated wire** is the adapter's reading: an adapter says when a count it was given could not be
  read, and a wire whose adapter does not say so is counted by the numbers it gave.

## Settings

See `ownKeys` in `config.example.yaml`. It is off when absent.

## What a change can and cannot undo

Every change to the directory is atomic. A check stores its entry only if the person's epoch and the entry's generation are what the
check read, so a `forget`, a `forget all`, a cap, a refusal or another check that came in between wins and the check stores nothing
(`503 store_unavailable`, to be repeated). `check` carries the cap (`dailyTokens`, a whole number or `null`): the caller is the source of
truth, so a repeated check never brings a capped key back uncapped. A check is bound by 20 seconds, its vault work by 3 seconds, and a
check whose caller has gone stores nothing. A key is kept in memory only for the entry it was read for; a forget while the vault is
read leaves nothing cached, and a sweeper drops what has ended even when nobody asks for it again. A provider's 402 or 429 is `quota`
only when it carries the provider's own code; a 3xx, a 404 and any other 429 are `unreachable`.

## Organisations, Redis and the end of a write

- **An organisation account.** On the signed path the account and the person are the same `sub`, so the gateway cannot tell an
  organisation's account from a person's own. Only the orchestrator can refuse an own model for a run on an organisation account, and
  it must, before it calls the gateway. The gateway's own check (`account_id == person_id`) is a second line for the day the signed
  record tells them apart.
- **Redis.** The directory, the caps and the counters live in a Redis that must run with `maxmemory-policy noeviction`: an evicted
  entry reads as "no key", and an evicted epoch is only partly covered (a fresh random epoch is written by every forget, and a forget
  deletes before it writes it, so a full Redis still forgets). A Redis at its limit refuses writes: the caller gets `503` and repeats.
- **A write cut off by a timeout.** A check that is stopped by its 20 seconds, or by a caller that went away, is dropped where it
  stands. A write that was already on its way to Redis when that happened may still be stored; the write is one atomic step and checks
  the epoch and the generation, so it stores a complete, valid entry or nothing, never half of one.
