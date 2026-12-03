# Prompt-signature test vectors (TEST ONLY)

> **Superseded on 2026-11-30.** The signature format is now COSE; the contract's vectors are in [`../cose-signatures/`](../cose-signatures/README.md). These JWS vectors and their reference test stay as history of the first amendments.

The shared test data of [ADR-0033](https://github.com/skyengpro/another-context/blob/main/adr/another-backend/0033-prompt-signatures-the-cloud-path.md) (the cloud path)
and [ADR-0034](https://github.com/skyengpro/another-context/blob/main/adr/another-backend/0034-prompt-signatures-the-device-path-and-the-turn-signature.md) (the device
path and the turn signature), **as amended on 2026-11-25 (ANR-739 and ANR-745)**, for every implementation of
the prompt signatures: the verifier
([another-backend#183](https://github.com/skyengpro/another-backend/issues/183)), the cloud
orchestrator, and the apps that sign
([another-app#176](https://github.com/skyengpro/another-app/issues/176)). **Every key here is
public and test-only**: key files are named `*.test-only.*` and start with a `TEST ONLY` line, every
JSON file carries `"test_only": true`, and no production key, identity or origin is a vector
(origins end in `.test.invalid`).

| File | Vector | What it holds |
|---|---|---|
| `chain/*.test-only.crt.pem`, `chain/*-intermediate.test-only.crl.pem`, `v1-chain.json` | V1 | An Ed25519 test PKI: the root (the pinned anchor) and **two pinned intermediates**, `workload` (the orchestrator's and cloud adam's leaves, 72 h) and `devices` (the people's device leaves, 7 days). Every leaf has **one EKU** (prompt signing `1.3.6.1.4.1.99999.1.1` or turn signing `.1.2`) and a `kid` that is its serial, base64url. Leaves: `orchestrator` (prompt, the orchestrator's URI SAN), `adam` (turn, adam's), `person-ed25519` (prompt, a desktop), `person-p256` (prompt, a phone), `person-web` (prompt, a web browser, P-256) and `device-turn` (turn, the desktop's), each with ONE URI SAN `urn:another:person:<sub>:<kind>:<device>`; `person-web-ed25519` is a web certificate with an Ed25519 key, which is refused. Also `*-revoked` (on their intermediate's CRL), `orchestrator-unregistered` and `device-turn-unregistered` (valid, never registered), `device-expired` (past its seven days) and `orchestrator-wrong-ca` (the orchestrator's SAN and EKU, issued by the devices intermediate). One CRL per intermediate |
| `v2-statement.json` | V2 | The orchestrator's prompt statement for V3a: attached RFC 8785 payload of eleven members, header `{alg, kid}`, exact bytes |
| `v3-envelope-ed25519.json` | V3a, V3b, V3c | The person's envelope (system ADR 0087, amended) signed with the RFC 8032 §7.1 TEST 1 key under `person-ed25519`, for a string, a multi-part array with non-ASCII text, and `forwardedProps` with numbers: the JCS bytes, the hashes, **`p`** and its five members, the attached payload `{aud, iat, nonce, p}` |
| `v4-envelope-es256.json` | V4 | The same with a fixed P-256 key (ES256, raw `r‖s`) under `person-p256`. ECDSA is randomized in general: **verify it, never compare its bytes** |
| `v5-device-envelope-ed25519.json` | V5 | The device path: the same envelope with `aud` the model gateway; exact bytes |
| `v6-device-envelope-es256.json` | V6 | The same with the P-256 key and V3c's `forwardedProps`. **Verify it, never compare its bytes** |
| `v8-web-envelope-es256.json` | V8 | The web's envelope (row 29): the browser is a device of kind `web`, a P-256 key under the certificate `person-web`, ES256, the cloud path with a statement of `azp` `another-web`. **Verify it, never compare its bytes** |
| `v9-paths-and-continuation.json` | V9 | Not bytes but rules: Authorino's order of paths (P1 to P9), the injector's lease (I1 to I3, row 27) and the continuation of a signed run without a signature (C1 to C4, B1, CN1 to CN10, row 30). A continuation case is a list of steps on one run: signed calls (the first records the person, kind and device from the leaf's URI SAN) and unsigned calls with the person's token |
| `v7-turn-signature.json` | V7a, V7b | Two turn signatures: V7a cloud adam's (workload intermediate), V7b the device adam's (devices intermediate). The request each covers, the **rebuilt binding**, the exact signing input and the wire form |
| `calls.json` | V2…V4, N1…N17, D1, D2, R1, R2, RN1, DN1…DN10, TN1…TN14, W1, WN1 | The key registry (`key_registry`: `kid` to the registered chain) and each case: the headers of one model call, the request they cover (method, path, body), the verifier's context (clock, run, its person, CRL fetch time, replay store, an optional `registry_patch`), the configuration and the expected answer with its reason. Every case but TN10 carries a valid `Turn-Signature` unless the case changes it |
| `calls.json`, R1, R2, RN1 | R1, R2, RN1 | The same headers on the Responses API, `POST /v1/responses`, the system's default model API (the owner's rule of 2026-11-29): the turn signature covers that path and a Responses body (`input`, not `messages`), on the cloud path (R1) and the device path (R2); RN1 is a turn signature made over the Chat path and sent to `/v1/responses`, which is refused. Signing is path-agnostic ([adam ADR 0097](https://github.com/vymalo/another-adam-rs/blob/main/docs/decisions/0097-prompt-signatures-the-model-call-path-is-the-clients-choice.md)); the Chat cases stay because the Chat API is still served. Marked *unverified*: the ADR 0097 file name, not opened here |
| `keys/*.test-only.key.pem` | — | The private keys, from fixed seeds (SHA-256 of a label), so anyone can re-sign |
| `generate.py` | — | Regenerates everything: OpenSSL 3 (`openssl ca`) makes the PKI and the CRLs, Python `cryptography` the JWS. `--check` regenerates into a scratch directory and diffs (a file no longer written is drift too); `--sizes` prints the header bytes per path |

## What the wire carries

```text
Prompt-Statement:      <b64u {alg,kid}> . <b64u statement payload> . <sig>        cloud only
Prompt-User-Signature: <b64u {alg,kid}> . <b64u {aud,iat,nonce,p}> . <sig>        both paths
Turn-Signature:        <b64u {alg,kid}> . <b64u {iat,nonce}>        . <sig>        both paths
```

Every header is the RFC 8785 form of exactly `{alg, kid}`; `kid` is a certificate's serial. The
turn signature's signed bytes add a third segment the wire never carries:

```text
signing input = b64u(header) "." b64u(payload) "." b64u(binding)
binding       = RFC 8785 of { body_sha256, method, path, prompt_jti, run }
```

`body_sha256` is the base64url SHA-256 of the request body's bytes as forwarded; `method` and
`path` (target with query) are as sent; `prompt_jti` is the statement's `jti` (cloud) or the
envelope's payload `nonce` (device); `run` is `X-Run-Id`. `v7-turn-signature.json` has each of these
for an honest call.

## The checks, in order (the order decides which reason a case gets)

0. **The path**: `Prompt-Statement` present → the cloud path (steps 1 to 3); absent and
   `Prompt-User-Signature` present → the device path (step 3D); neither → `missing`. (A request with
   none of the three headers and no turn signature never reaches the verifier: Authorino sends it to
   the injector's rules.)
- **The key step**, which every signature below runs (statement, envelope, turn):
  1. `kid` not in the registry → `unknown_key`, before any chain work;
  2. the registered leaf's serial is not the `kid` → `bad_chain`;
  3. the chain is valid at the call's time **and** at the signature's `iat`, to the pinned root, with
     exactly the use's one EKU → else `expired` (only a validity window fails), else `bad_chain`; a
     cached chain is never served past the leaf's `notAfter`;
  4. the chain's intermediate is the pinned one of the signer's class (workload for the
     orchestrator and cloud adam, devices for a person) → else `bad_chain`;
  5. the URI SAN: the orchestrator's or adam's identity → else `bad_chain`; for a person, one
     `urn:another:person:<owner>`: none → `bad_chain`, not the expected owner → `not_owner`;
  6. the class's CRL was fetched at most 2 h ago and its `nextUpdate` has not passed → else
     `crl_stale`; the leaf is not on it → else `revoked`;
  7. the key fits `alg`; the signature verifies → else `bad_signature`.
1. **Statement** (`Prompt-Statement`): not three base64url parts, the header not exactly `{alg, kid}`
   (an `x5c` or a `typ` is `malformed`), `alg` not `EdDSA`, the payload not the RFC 8785 form of
   exactly the eleven members → `malformed`; then the key step as the orchestrator.
2. **Claims**: `aud` is the gateway → else `mismatch`; `iat` ≤ now + 60 s and now ≤ `iat` + 24 h →
   else `expired`; `sub` is the run's person (from the lease of `X-Run-Id`) → else `mismatch`.
3. **Envelope**, when `azp` is a signing client (or one is present): absent, or `env_sha256` null →
   `missing`; SHA-256 of its exact bytes ≠ `env_sha256` → `mismatch`; then the **envelope step**:
   not three parts with a non-empty payload, the header not exactly `{alg, kid}`, the payload not
   exactly `{aud, iat, nonce, p}` in RFC 8785 form, `alg` ∉ {`EdDSA`, `ES256`} → `malformed`;
   `aud` ≠ the path's (the app-facing origin on the cloud, the gateway on the device) → `mismatch`;
   the key step as a person's prompt certificate (owner = the statement's `sub`, on the device the
   run's person); then `iat` outside the window (cloud: [statement `iat` − 300 s, + 60 s]; device:
   [now − 86400 s, now + 60 s]) → `expired`.
3D. **Device**: no statement: the envelope step alone.
4. **Replay**: the statement's `jti`, or the envelope's (`kid`, `nonce`), first seen with another
   run → `replayed`.
5. **Turn signature** (`Turn-Signature`): absent → `missing`; not three base64url parts, the header
   not exactly `{alg, kid}`, `alg` ≠ `EdDSA`, the payload not exactly `{iat, nonce}` → `malformed`;
   the key step with the **rebuilt** signing input, as cloud adam (a statement is present) or as the
   run's person's turn certificate (none is); `iat` outside [now − 300 s, now + 60 s] → `expired`;
   its (`kid`, `nonce`) already seen, on any run → `replayed`.

| Case | One change | Reason |
|---|---|---|
| N1 | a byte of the statement's payload | `bad_signature` |
| N2 | a byte of the registered leaf (the issuer's signature) | `bad_chain` |
| N3 | a byte of the envelope's signature (statement re-signed over its hash) | `bad_signature` |
| N4 | a character of the envelope payload's `p` (statement re-signed) | `bad_signature` |
| N5 | the envelope's `aud` is the gateway on a cloud call (signed; statement re-signed) | `mismatch` |
| N6 | a character of the statement's `env_sha256` (re-signed) | `mismatch` |
| N7 | the statement signed by a leaf on the workload CRL | `revoked` |
| N8 | the statement signed by cloud adam's leaf (turn EKU, adam's SAN) | `bad_chain` |
| N9 | the envelope's `iat` 301 s before the statement's | `expired` |
| N10 | the call is at `iat` + 25 h (the certificate is still valid) | `expired` |
| N11 | `sub` (and the run's person) is not the envelope certificate's owner | `not_owner` |
| N12 | the same `jti` on a second run | `replayed` |
| N13 | the statement's `kid` is a valid orchestrator leaf nobody registered | `unknown_key` |
| N14 | the clock is one second past the leaf's 72 hours (a stale cached chain) | `expired` |
| N15 | the workload CRL was fetched three hours ago | `crl_stale` |
| N16 | a leaf with the orchestrator's SAN and EKU from the devices intermediate | `bad_chain` |
| N17 | an `x5c` member in the statement's header | `malformed` |
| D1, D2 | none: honest device calls, Ed25519 (V5) and ES256 (V6) envelopes, turn by the device's certificate | allow |
| DN1 | a character of the attached payload's `p`, signature unchanged | `bad_signature` |
| DN2 | the envelope's `aud` is the app-facing origin (signed) | `mismatch` |
| DN3 | the envelope one second past its day | `expired` |
| DN4 | the envelope signed by a device certificate on the devices CRL | `revoked` |
| DN5 | V5's envelope sent detached, with no statement | `malformed` |
| DN6 | V5's (`kid`, `nonce`) on a second run | `replayed` |
| DN7 | the run is bob's, the certificate alice's | `not_owner` |
| DN8 | no statement and no envelope (a turn signature is present) | `missing` |
| DN9 | the envelope under a device certificate past its seven days | `expired` |
| DN10 | the envelope signed under the turn-signing certificate (the wrong use) | `bad_chain` |
| TN1 | one byte of the body sent (the rebuild differs) | `bad_signature` |
| TN2 | the method sent | `bad_signature` |
| TN3 | the path sent | `bad_signature` |
| TN4 | the turn was made over another statement's `jti` | `bad_signature` |
| TN5 | the turn's `iat` 301 s old (signed correctly) | `expired` |
| TN6 | a device turn by a certificate nobody registered | `unknown_key` |
| TN7 | a turn by an adam leaf on the CRL | `revoked` |
| TN8 | a turn by an orchestrator leaf (prompt EKU, the orchestrator's SAN) | `bad_chain` |
| TN9 | a byte of the turn's signature | `bad_signature` |
| TN10 | no turn signature | `missing` |
| TN11 | a device turn under the person's prompt-signing certificate | `bad_chain` |
| TN12 | a cloud turn under a device's turn certificate | `bad_chain` |
| TN13 | the turn's (`kid`, `nonce`) already seen | `replayed` |
| TN14 | a turn made for run-test-0001 on a call of run-test-0002 (`X-Run-Id` is rebuilt) | `bad_signature` |
| W1 | none: an honest web call, a statement of `azp` `another-web` and the ES256 envelope of V8 | allow |
| WN1 | a certificate of kind `web` whose key is Ed25519 (the web is ES256 only) | `bad_chain` |

V9's continuation reasons, in the order they are checked: `no_signed_start`, `not_desktop`, `not_owner`,
`other_device`, `window_closed`, `not_allowed` (each seen once by a case that changes only that one thing;
CN9 and CN10 pin the order).

N16 and TN12 are the cases only the **pinned intermediate** check separates from the others: the
orchestrator's SAN and EKU, a chain to the same root, and the wrong issuer. Removing that check in
the reference verifier turns N16 red (*verified 2026-11-25*).

## Use and regenerate

The reference verifier is `crates/lib/another-service/tests/prompt_signature_vectors.rs`; CI's `rust`
job runs it (`tools/ci/rust.sh`, and `tools/ci/changes.sh` starts that job when a file here
changes):

```bash
cargo test -p another-service --test prompt_signature_vectors -- --nocapture
python3 docs/adr/vectors/prompt-signatures/generate.py --check   # the files are what the script writes
python3 docs/adr/vectors/prompt-signatures/generate.py           # rewrite them (then commit)
python3 docs/adr/vectors/prompt-signatures/generate.py --sizes   # header bytes of the honest calls
```

The names marked *proposed* in ADR-0033 and ADR-0034 (the two EKU OIDs, the
`urn:another:person:<sub>:<kind>:<device>` URI SAN, the header names, the SPIFFE identities) are test values until the
contract is accepted; when it is, change `generate.py`, regenerate and commit.
