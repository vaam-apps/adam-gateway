# A person's own model keys

This page is the reference for the gateway's half of the own keys: what it knows, what it never holds, which doors it opens and
how a call on a person's key is made, counted and kept free of charge.

**Before own keys are switched on, update the reconciler.** A call on an own key writes a usage event marked `billing: none`; a
reconciler that does not read the mark would debit it. Roll the reconciler out first.

## What the gateway holds

| Where | What | Lifetime |
| --- | --- | --- |
| The directory (Redis, `ownKeys.redis`) | Per person and provider: the vault id and version, the models, the state, the daily cap and the last use | Until `forget` |
| The counters (same Redis) | Tokens of the day and of the month, per key | Two days, and until `forget all` |
| Memory | The key itself, read from the vault by id and version | At most 60 seconds, wiped, dropped by `forget` |

The key is in no log, trace, metric, error text, `Debug` output or Redis value. The vault holds it. The gateway's role in the
vault may read one path and nothing else.

## The closed list of providers

`openai`, `anthropic`, `deepinfra`, `openrouter`, `fireworks`, `together` and `mistral`. Each has one fixed `https` host in the code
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
and a key of a provider that the deployment switched off, is not listed and cannot be called. A call or a read of an `own.` name with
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
redirect is followed; no header of the caller and no trace id goes to the provider.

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
(the request's text in bytes divided by 4, rounded up, taken after the history of `previous_response_id` and the files are in; an image
or a file given as a `data:` URL is not text, a text that starts with `data:` is) is booked on the counter in one step with the cap,
before the provider is asked. A booking that cannot be written is a `503`. A call that begins under the cap finishes, so a run may pass
it by the calls in flight.

A call that ends keeps at least its booking, whatever ended it (the caller leaving, the provider's timeout, a cut answer, a restart).
It gives the booking back only when the provider refused it (401, 429) or the connection was never made. When the answer ends, the
counter goes to what the provider counted: the larger of its total and its input plus its output; a usage that is zero, negative or too
large to be a count is no count, and the booking stands. A stream that is cut counts its input and the text streamed so far (bytes
divided by 4), or the partial usage the provider gave. A stream is settled at its last event, and when the caller leaves or the stream
breaks, not when the connection is dropped.

**`served`** (the month's meter) holds only tokens the provider counted. An estimate goes to the day's counter alone. A call with no
count writes no usage event.

**The provider's words never leave.** An error the provider sends in a success (a `200` with an error body, `response.failed`, an
`error` event) is replaced, whole events at a time, by one sentence, before it reaches the caller or the response store. A provider
4xx other than 401 and 429 (a 403 included) is `400 provider_rejected_request` with the provider's status and no more; only a 401
marks the key refused. Metrics, warnings and spans name an own model `own`.

**No charge.** `ModelEntry.billing` has no default: the file's models say `Priced`, the own-key catalogue says `NoCharge`. A usage
event carries it (`"billing": "none"`, written only then); `Batch::for_call` makes no batch for such a call, for the live debit and
for the reconciler, and no balance is asked.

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
