# adam-request-verify

The check of a signed request (ADR-0068).
The edge uses it on every signed route. The model gateway uses it on its signed-agent path (`identity.signedAgents`), where
the in-cluster signer sends a cloud agent's calls straight to the gateway.

| Piece | What |
|---|---|
| `verify::Verifier` | the decision: `admit` for a request (`Request-Signature`, or a signed stream in `mode=single` or `mode=sig`), `admit_ws` for a WebSocket ticket, `prompt_record` for the key that signed a prompt envelope (purpose `prompt`, issuer class devices, an allowed kind, not denylisted; nothing claimed, since an envelope is reused until it expires) |
| `cose::Binding`, `cose::USE_PROMPT` | the strict read of a prompt's binding `[agent, content_sha256, msg, props_sha256, thread]` and the envelope's use number |
| `record::open` | the identity provider's sealed record (`[record, seal]`), opened under one of its seal keys |
| `redis_store::RedisStore` | the Redis adapter of the three ports, one node or a cluster, every key under one prefix |
| `ports` | `CredentialStore`, `ReplayStore` (its `denied` is a read of the two denylists, with no claim), `RateStore`, `Clock` |
| `record_cache`, `shed` | the short in-process memories: opened records, and refusals Redis gave |
| `sign` | the signing side, for tests, tools and the load generator |
| `testkit` | the in-memory fakes and the conformance suite every store adapter passes |

The order is cheap before dear: size, strict decode, the time window, one Redis round trip for the record and the denylist,
the signature, and only then the replay claim, so a forged request never writes to Redis. A refusal is a `error::Reason`
from a closed set; the caller chooses the HTTP answer. The keys under the prefix are listed in the edge's
State section.

The caller supplies the audience a signature must name (`verify::Policy`). Two services that share one Redis prefix also
share the replay set and the key's rate counter: a signature made for one audience never verifies for the other, so a shared
replay set refuses nothing that would otherwise pass.

## Tests

```sh
cargo test -p adam-request-verify
ANOTHER_TEST_REDIS_URL=redis://127.0.0.1:6379/ ANOTHER_TEST_REQUIRE_REDIS=1 cargo test -p adam-request-verify --test stores
```

The tests run ADR-0033's and ADR-0034's [vectors](../../docs/adr/vectors/cose-signatures/README.md), the stores'
conformance suite, the record cache, and (`--ignored`) the cost of the verify path against a real Redis.
