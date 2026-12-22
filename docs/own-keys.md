# A person's own model keys

This page is the reference for the gateway's half of the own keys: what it knows, what it never holds and which doors it opens.
A call that spends a key on a provider is a later change; this one lists, checks and forgets.

## What the gateway holds

| Where | What | Lifetime |
| --- | --- | --- |
| The directory (Redis, `ownKeys.redis`) | Per person and provider: the vault id and version, the models, the state, the daily cap and the last use | Until `forget` |
| The counters (same Redis) | Tokens of the day and of the month, per key | Two days, and until `forget all` |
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
