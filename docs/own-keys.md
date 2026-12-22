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

`openai`, `anthropic`, `deepinfra`, `openrouter`, `fireworks`, `together` and `mistral`. Each has one fixed `https` host in the code
(`own_keys/provider.rs`). The file only says which are on. No request, header or body names a host, and a redirect is never followed.
The paths of the model lists are *unverified* (no real call was made in writing this): a wrong one shows as a failed check on the
first real key, never as a call to another host.

## Who the person is

`person_id` of the caller is the `sub` of the verified token: on the signed path the `sub` of the person's prompt record, which
the gateway verifies itself; on the edge path the `x-edge-sub` the edge stamps after it verified the token. Never another header,
never a body. The own models of a person are used only when the call is spent on that person's own account
(`account_id == person_id`): an organisation's account never unlocks a key.

## The model list

A caller's own models are in their `GET /models` and `GET /models/{id}` (OpenAI and Anthropic doors), and nowhere else. Any other
person who asks for the name gets the answer an unknown name gets (`404 model_not_found`). A key that is `refused` is not listed.
A call with the store down answers `503 own_key_unavailable` with `Retry-After: 5`; a list never fails because of it.

## The internal API

Served on its own port (`ownKeys.internal.port`, default 3011). It admits the orchestrator's workload signature, kind `orchestrator`,
and no other kind (`403 forbidden`); a bad or missing signature is `401 unauthenticated`. It reads no `x-edge-*` header. Answers are
CBOR; a failure is `{class, message}` with a fixed class and message.

| Route | Answers |
| --- | --- |
| `PUT /internal/own-keys/{person}/{provider}` | `200 {models}`, `422 {class: auth, quota, unreachable}`, `409 stale_version`, `503 vault_unavailable` |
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
