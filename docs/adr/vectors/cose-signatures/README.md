# COSE signature test vectors (TEST ONLY)

The shared test data of [ADR-0033](https://github.com/skyengpro/another-context/blob/main/adr/another-backend/0033-prompt-signatures-the-cloud-path.md) and
[ADR-0034](https://github.com/skyengpro/another-context/blob/main/adr/another-backend/0034-prompt-signatures-the-device-path-and-the-turn-signature.md), **as amended on 2026-11-30**. They
replace the JWS vectors in [`../prompt-signatures/`](../prompt-signatures/README.md), which stay as history. Every
implementation of the signatures reads these files: the verifier
([#183](https://github.com/skyengpro/another-backend/issues/183)), the cloud orchestrator, and the apps that sign
([another-app#176](https://github.com/skyengpro/another-app/issues/176) and
[#177](https://github.com/skyengpro/another-app/issues/177)).

**Every key here is public and test-only.** Key files are named `*.test-only.*` and start with a `TEST ONLY` line.
Every JSON file carries `"test_only": true`. No production key, identity or origin is a vector: origins end in
`.test.invalid`.

## The files

| File | What it holds |
|---|---|
| `calls.json` | The key registry (`key_registry`: the 8-byte `kid` in hex, the leaf and its intermediate) and 78 cases. Each case has the headers of one call, the request they cover, what the verifier knows besides (`context`: the clock, the CRL's age, the run, the run's person, the client, the replay store) and the answer. Eight cases pass; the other 70 are refused, each with its reason |
| `streams.json` | Signed streams in `application/vnd.another.cose-stream+cbor-seq`: a body in chunks of 32 bytes, an empty body, three events, a single request in one signature, and ten refused cuts, swaps and copies |
| `streams-p256.json` | The same kind of stream signed with a P-256 key (ESP256, COSE `-9`, RFC 9864; ADR-0034 B10 as amended by ADR-0072): a body in chunks of 32 bytes, an empty body, a single request in one signature, and eight refused cuts, swaps and algorithm confusions (some carry their own `media_type`). Written by `write_the_vectors` in `crates/lib/another-cose-stream/tests/p256_vectors.rs`, never by hand and not by `generate.py`. ECDSA signs with a random nonce, so a new run writes other bytes that verify the same |
| `assertions.json` | The role assertion, a CWT signed by another-idp: one honest case and six refusals |
| `records.json` | The certificate cache's sealed records, as another-idp writes them to Redis |
| `kids.json` | Two byte strings that collide on a 2-byte `kid`, to test that a registry refuses a collision, and the 8-byte `kid` of every leaf |
| `envelope-p.json` | The bytes of the prompt envelope's `p` ([ADR-0034](https://github.com/skyengpro/another-context/blob/main/adr/another-backend/0034-prompt-signatures-the-device-path-and-the-turn-signature.md), amended 2026-11-30, "the bytes of `p`"): 4 cases (plain, a float in the props, empty props, non-ASCII text). Each lists the inputs as they arrived, their JCS forms, the two inner SHA-256 hashes, the CBOR array in hex and `p`. The cloud envelopes in `calls.json` carry the `plain` case's `p`, the device envelopes the `float-props` case's |
| `chain/`, `keys/` | The test PKI: a root and two pinned intermediates (`workload` and `devices`) with their CRLs, and one leaf per case. A leaf names **one** purpose in its **one** URI SAN (below) and one extended key usage, `codeSigning`. `*-revoked` are on their intermediate's CRL; `*-unregistered` are valid and not in the registry; `device-expired` is past its seven days; `orchestrator-wrong-ca` has the orchestrator's identity and the devices intermediate as issuer; `request-two-uses` names two purposes; `request-old-san` uses the grammar from before the purpose moved into the SAN; `person-web-ed25519` is a web leaf with an Ed25519 key, which is refused |
| `generate.py` | Writes all of it. `--check` regenerates into a scratch directory and diffs. `--sizes` prints the bytes of each message. Needs only the Python `cryptography` package |
| `explain.py`, `EXAMPLES.md` | `explain.py` reads the vectors and prints one worked example per message: CBOR diagnostic notation, annotated hex and the signed bytes, checked against the leaf's public key. It never writes a vector. `EXAMPLES.md` is its generated output, quoted by ADR-0034. `python3 explain.py check` proves the page and the ADR's quotes are current |

The reference verifier is [`crates/lib/another-service/tests/cose_signature_vectors.rs`](../../../../crates/lib/another-service/tests/cose_signature_vectors.rs).
It is written in Rust from the ADRs, and the generator is Python. The two agree because the contract is clear, not because
they share code.

The request paths in `calls.json` (for example `/v1/chat/completions`) are test data. The signatures cover whatever path they are given, and the Responses API (`/v1/responses`) is the default wire everywhere else.

## What the wire carries

Every message is an untagged `COSE_Sign1` (RFC 9052) over deterministic CBOR (RFC 8949 4.2.1), sent as base64url
in a header:

```text
[ h'a2 04 48 <kid:8> 0f a2 06 <iat> 07 48 <nonce:8>' , {} , nil or payload , h'<64-byte signature>' ]
```

The protected header is `{4: kid, 15: {6: iat, 7: nonce}}` and nothing else. There is no `alg`: the key's type gives it
(Ed25519 is `-19`, P-256 is `-9`) and the verifier puts it into the signed `external_aad`. The unprotected header is
always empty.

| Message | Header | Payload | `external_aad` (after `[1, use, alg]`) |
|---|---|---|---|
| statement (use 1) | `Prompt-Statement` | attached: `[context id, message id, agent, thread, content hash, envelope hash or null, src]` | `[audience, the run's person, the client]` |
| prompt envelope (use 2) | `Prompt-User-Signature` | attached: `p`, 32 bytes: the SHA-256 of the CBOR array `[agent, content_sha256, msg, props_sha256, thread]` (`envelope-p.json`) | `[audience]` |
| turn (use 3) | `Turn-Signature` | nil | `[run, method, path, query or null, SHA-256 of the body, the prompt's nonce]` |
| request (use 4) | `Request-Signature` | nil | `[audience, method, path, query or null, SHA-256 of the body]` |

`kid` is the first 8 bytes of the SHA-256 of the leaf's DER. The nonce is 8 bytes. `iat` is a CBOR unsigned integer in
seconds. The audience is the model gateway's origin on the device path and the API origin on the cloud path.

## What a certificate says

The purpose is part of the certificate's one URI SAN. There is no custom OID, because OpenBao cannot issue one.

| Holder | URI SAN |
|---|---|
| a person's device | `urn:another:use:<purpose>:person:<sub>:<kind>:<device>`, purposes `prompt`, `turn`, `request`; kinds `phone`, `desktop`, `web` |
| a cloud run's turn leaf (ADR-0040) | `urn:another:use:turn:person:<sub>:agent:<run>` |
| the cloud orchestrator | `urn:another:use:statement:workload:<identity>` |

## Refusal reasons

The ten of ADR-0033 and `unknown_key`: `missing`, `malformed`, `expired`, `bad_chain`, `revoked`, `crl_stale`, `not_owner`,
`bad_signature`, `replayed`, `mismatch`, `unknown_key`. They go to the log and never into the response. A stream adds
`truncated`, `out_of_order`, `oversize` and `too_large`.

The order of the checks decides the reason. On the cloud path it is:

1. the statement's structure;
2. its key: unknown, chain, purpose, holder, CRL;
3. its signature, its lifetime and its claims;
4. the envelope's hash, then the envelope the same way;
5. replay;
6. the turn signature the same way.

A flipped bit in an envelope the statement vouches for is `bad_signature` (case N3b). A flipped bit in an envelope the
statement's hash already covers is `mismatch` (case N3).
