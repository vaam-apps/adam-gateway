# Golden files of the own-key internal API

One file per route and answer of the internal API (`/internal/own-keys/...`). They are the contract between the
gateway and its one caller, the orchestrator, which copies them. The gateway's tests (`tests/own_keys_internal.rs`)
fail when a handler's answer differs from its file. A change to a route changes its file in the same pull request.

Each file holds `request` (`method`, `path`, `body` when there is one), and `response` (`status`, the `headers` that
matter, and `body` when there is one). Bodies are written in JSON notation. On the wire they are one CBOR map with the
same text keys, `null` as CBOR null, and numbers as CBOR integers. An answer is `Content-Type: application/cbor`; a `204`
has no body. A failure is always `{class, message}` with a fixed `class` and a fixed `message`: never the provider's words.
`lastUsedAt` is RFC 3339 in UTC. A check carries `{vaultId, version, dailyTokens}`: `dailyTokens` is always there, a whole number from 1 to 2^53-1 or `null` for no cap, so a repeated check can never bring a capped key back uncapped. A request body is CBOR; a JSON body is refused with `400 bad_request`.
