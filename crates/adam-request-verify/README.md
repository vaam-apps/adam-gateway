# adam-request-verify

The check of a signed request (ADR-0068).
The edge uses it on every signed route. The model gateway uses it on its signed-agent path (`identity.signedAgents`), where
the in-cluster signer sends a cloud agent's calls straight to the gateway.

| Piece | What |
|---|---|
| `verify::Verifier` | the decision: `admit` for a request (`Request-Signature` for a call with no body, or a signed body: see [the signed body](#the-signed-body)), `admit_ws` for a WebSocket ticket, `prompt_record` for the key that signed a prompt envelope (purpose `prompt`, issuer class devices, an allowed kind, not denylisted; nothing claimed, since an envelope is reused until it expires) |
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

## The signed body

The only wire for a body is `application/vnd.another.cose+cbor-seq; v=1`, whose codec is `adam-cose-stream`. It has two
forms, told apart by the first item (`Incoming::parse`):

| Form | When | How the verifier decides |
|---|---|---|
| Single message | A body of at most 4096 bytes. One `COSE_Sign1` that attaches the body, with the configuration and the claims in its protected header. There is no `Stream-Header`. | `admit` checks the media type and returns `Plan::Message`; the caller reads the body (at most `verify::MAX_MESSAGE_WIRE` bytes) and calls `PendingMessage::finish`, which returns the identity, the inner content type and the inner body. |
| Stream | A larger body. Item 0 is the configuration, item 1 the header, then chained chunks. `Stream-Header` holds items 0 and 1 (at most 4096 characters). | `admit` decides on the header and returns `Plan::Stream`; the caller feeds the body to its `StreamBody` and forwards what verifies. |

A request with a signed body but no `Request-Signature` and no `Stream-Header` is a single message when its `Content-Type`
is of the family `application/vnd.another.cose` (`verify::is_signed_body`). An unknown `v`, no `v`, or the type of the
wire before this one is `Reason::UnsupportedMediaType`, which a caller answers with 415: nothing of the old wire is read.
A stream's item 0 that is not the one its header signs is `Reason::ConfigMismatch`, and a stream whose first item is the
header is `Reason::MissingConfig`. `Reason::as_str` gives their names for logs and metrics. A single message in a
`Stream-Header`, a stream's body with no `Stream-Header` and a message with no body are `Reason::Malformed`.

`sign::Signer::signed_body` writes what a client sends: a single message up to `sign::MESSAGE_MAX` (4096) bytes, a stream
of `sign::STREAM_CHUNK` bytes above that. `message` and `stream` write one form on purpose.

The caller supplies the audience a signature must name (`verify::Policy`). Two services that share one Redis prefix also
share the replay set and the key's rate counter: a signature made for one audience never verifies for the other, so a shared
replay set refuses nothing that would otherwise pass.

## Tests

```sh
cargo test -p adam-request-verify
ANOTHER_TEST_REDIS_URL=redis://127.0.0.1:6379/ ANOTHER_TEST_REQUIRE_REDIS=1 cargo test -p adam-request-verify --test stores
```

The tests run ADR-0033's and ADR-0034's [vectors](../../docs/adr/vectors/cose-signatures/README.md), the cases of
`forms.json` (both forms of the signed body, and every case a verifier refuses, through `Verifier::admit`), `tests/signed_body.rs`
(the decision around them: the threshold, the 415, replay, size), the stores' conformance suite, the record cache, and
(`--ignored`) the cost of the verify path against a real Redis.
