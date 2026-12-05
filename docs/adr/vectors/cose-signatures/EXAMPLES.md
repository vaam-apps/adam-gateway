# Worked COSE examples (TEST ONLY)

Real messages from the test vectors of ADR-0033 and
ADR-0034, one for each message the ADR defines.
Each shows the bytes on the wire and the same bytes in CBOR diagnostic notation (RFC 8949 section 8). It then annotates the hex
and shows the bytes that are signed.

**This page is generated.** Do not edit it. Run `python3 explain.py write` in this folder to regenerate it, and
`python3 explain.py check` to prove it is current. The helper [`explain.py`](explain.py) reads the vector files and never
writes them. It checks every signature against the public key of its leaf as it prints.

Every key here is public and test-only. No private key appears on this page.

## How to read the examples

- Diagnostic notation shows a byte string `h'..'` and a byte string that holds CBOR as `<< .. >>` (RFC 8949 section 8.1). A comment is `/ .. /`.
- Every message is an untagged `COSE_Sign1`: `[protected, unprotected, payload, signature]`.
- `external_aad` is not in the message. The verifier rebuilds it from the call, and it is part of the signed bytes.
- A detached message has `null` as its payload. The signed structure then holds an empty byte string in its place.
- `iat` is given with its date in a comment. The vectors fix the clock, so every date here is a test value.

## Contents

- [Statement](#statement)
- [Prompt envelope, cloud path](#prompt-envelope-cloud-path)
- [Prompt envelope, device path](#prompt-envelope-device-path)
- [Turn signature, cloud path](#turn-signature-cloud-path)
- [Turn signature, device path](#turn-signature-device-path)
- [Request signature](#request-signature)
- [Request signature under a P-256 key](#request-signature-under-a-p-256-key)
- [Role assertion](#role-assertion)
- [Sealed certificate record](#sealed-certificate-record)


### Statement

- Vector: calls.json, case C1, header Prompt-Statement. Signed by the leaf `orchestrator`.
- Header: `Prompt-Statement`.
- Attached, because the verifier cannot rebuild it: it holds facts only the chat request has. The verifier rebuilds the audience, the run's person and the client, and puts them into `external_aad`.

On the wire, base64url:

```text
hFgdogRISoRcZdh1LGwPogYaav2GwAdIWWTaBVrjHPigWIGHbWN0eC10ZXN0LTAwMDFxYTJhLW1zZy10ZXN0LTAwMDFlY29kZXJwdGhyZWFkLXRlc3QtMDAwMVgg7XACtDnprIRfIjV9giusFERzD722AW0-yUMil7nsn3NYIC9QmPGYwDW2xfZ2_sEZTqU1dL6MeUjXlmBK4yww5PcbZGNoYXRYQMgHtnife3DB6zi-Vcvqhc1Rt28_nqYeXQN3dJD17CFU6kyJE6KB3sNouystu9GCdbj6MS6OL87k-xwa9HICvA0
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'4a845c65d8752c6c',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000000 / 2026-11-18 11:06:40Z /,
      / nonce: 8 bytes / 7: h'5964da055ae31cf8'
    }
  } >>,
  / unprotected header: always empty / {},
  / payload, attached: an array of 7 that holds the chat request's facts / << [
    / context id / "ctx-test-0001",
    / message id / "a2a-msg-test-0001",
    / agent / "coder",
    / thread / "thread-test-0001",
    / SHA-256 of the content / h'ed7002b439e9ac845f22357d822bac1444730fbdb6016d3ec9432297b9ec9f73',
    / SHA-256 of the envelope's exact bytes, or null / h'2f5098f198c035b6c5f676fec1194ea53574be8c7948d796604ae32c30e4f71b',
    / src / "chat"
  ] >>,
  / signature: 64 bytes / h'c807b6789f7b70c1eb38be55cbea85cd51b76f3f9ea61e5d03777490f5ec2154ea4c8913a281dec368bb2b2dbbd18275b8fa312e8e2fcee4fb1c1af47202bc0d'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  58 1d                                                            protected header: a bstr that holds a map, signed (29 bytes), holds CBOR
    a2                                                             protected header: a bstr that holds a map, signed (map of 2)
      04                                                           key 4: kid: first 8 bytes of the SHA-256 of the leaf's DER
        48 4a 84 5c 65 d8 75 2c 6c                                 bstr of 8 bytes
      0f                                                           key 15: CWT Claims, RFC 9597
        a2                                                         map of 2
          06                                                       key 6: iat
            1a 6a fd 86 c0                                         unsigned integer 1795000000 = 2026-11-18 11:06:40Z
          07                                                       key 7: nonce: 8 bytes
            48 59 64 da 05 5a e3 1c f8                             bstr of 8 bytes
  a0                                                               unprotected header: always empty (map of 0)
  58 81                                                            payload, attached: an array of 7 that holds the chat request's facts (129 bytes), holds CBOR
    87                                                             payload, attached: an array of 7 that holds the chat request's facts (array of 7)
      6d 63 74 78 2d 74 65 73 74 2d 30 30 30 31                    context id: text "ctx-test-0001"
      71 61 32 61 2d 6d 73 67 2d 74 65 73 74 2d 30 30              message id: text "a2a-msg-test-0001"
      30 31
      65 63 6f 64 65 72                                            agent: text "coder"
      70 74 68 72 65 61 64 2d 74 65 73 74 2d 30 30 30              thread: text "thread-test-0001"
      31
      58 20 ed 70 02 b4 39 e9 ac 84 5f 22 35 7d 82 2b              SHA-256 of the content (32 bytes)
      ac 14 44 73 0f bd b6 01 6d 3e c9 43 22 97 b9 ec
      9f 73
      58 20 2f 50 98 f1 98 c0 35 b6 c5 f6 76 fe c1 19              SHA-256 of the envelope's exact bytes, or null (32 bytes)
      4e a5 35 74 be 8c 79 48 d7 96 60 4a e3 2c 30 e4
      f7 1b
      64 63 68 61 74                                               src: text "chat"
  58 40 c8 07 b6 78 9f 7b 70 c1 eb 38 be 55 cb ea                  signature: 64 bytes (64 bytes)
  85 cd 51 b7 6f 3f 9e a6 1e 5d 03 77 74 90 f5 ec
  21 54 ea 4c 89 13 a2 81 de c3 68 bb 2b 2d bb d1
  82 75 b8 fa 31 2e 8e 2f ce e4 fb 1c 1a f4 72 02
  bc 0d
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'4a845c65d8752c6c',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000000,
      / nonce: 8 bytes / 7: h'5964da055ae31cf8'
    }
  } >>,
  / external_aad: rebuilt by the verifier, never sent / << [
    / version of the profile / 1,
    / use 1: statement / 1,
    / alg: the key's, never sent / -19,
    / audience: the model gateway / "https://models.test.invalid",
    / the run's person / "test-person-alice",
    / the token's client / "another-direct"
  ] >>,
  / payload: the message's payload, or empty when detached / << [
    / context id / "ctx-test-0001",
    / message id / "a2a-msg-test-0001",
    / agent / "coder",
    / thread / "thread-test-0001",
    / SHA-256 of the content / h'ed7002b439e9ac845f22357d822bac1444730fbdb6016d3ec9432297b9ec9f73',
    / SHA-256 of the envelope's exact bytes, or null / h'2f5098f198c035b6c5f676fec1194ea53574be8c7948d796604ae32c30e4f71b',
    / src / "chat"
  ] >>
]
```

As hex:

```text
846a5369676e617475726531581da204484a845c65d8752c6c0fa2061a6afd86c007485964da055ae31cf85842860101
32781b68747470733a2f2f6d6f64656c732e746573742e696e76616c696471746573742d706572736f6e2d616c696365
6e616e6f746865722d6469726563745881876d6374782d746573742d30303031716132612d6d73672d746573742d3030
303165636f646572707468726561642d746573742d303030315820ed7002b439e9ac845f22357d822bac1444730fbdb6
016d3ec9432297b9ec9f7358202f5098f198c035b6c5f676fec1194ea53574be8c7948d796604ae32c30e4f71b646368
6174
```

Check: the signature verifies over those bytes with the public key of `orchestrator`.

### Prompt envelope, cloud path

- Vector: calls.json, case C1, header Prompt-User-Signature. Signed by the leaf `person-ed25519`.
- Header: `Prompt-User-Signature`.
- Attached, because `p` is a hash of five values only the chat request holds, and the verifier never sees that request. The verifier rebuilds the API origin.

On the wire, base64url:

```text
hFgdogRItOXkVRCcnw8PogYaav2GuwdImfuKJ1N-7wKgWCAbU3ESrxBicn4CoTIjwa-TUKrhtxn2YaBtppgbQlMHLVhA565rs_zZKDUcJme4F6QhpgUSmlWuF1hJkw13jvSdZR3nUPEs-yzJtUOcQfNKfsdPvVxe5MFV-wmb4-AFkSpwBQ
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'b4e5e455109c9f0f',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1794999995 / 2026-11-18 11:06:35Z /,
      / nonce: 8 bytes / 7: h'99fb8a27537eef02'
    }
  } >>,
  / unprotected header: always empty / {},
  / payload, attached: p, 32 bytes, the SHA-256 of the five chat values / h'1b537112af1062727e02a13223c1af9350aae1b719f661a06da6981b4253072d',
  / signature: 64 bytes / h'e7ae6bb3fcd928351c2667b817a421a605129a55ae175849930d778ef49d651de750f12cfb2cc9b5439c41f34a7ec74fbd5c5ee4c155fb099be3e005912a7005'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  58 1d                                                            protected header: a bstr that holds a map, signed (29 bytes), holds CBOR
    a2                                                             protected header: a bstr that holds a map, signed (map of 2)
      04                                                           key 4: kid: first 8 bytes of the SHA-256 of the leaf's DER
        48 b4 e5 e4 55 10 9c 9f 0f                                 bstr of 8 bytes
      0f                                                           key 15: CWT Claims, RFC 9597
        a2                                                         map of 2
          06                                                       key 6: iat
            1a 6a fd 86 bb                                         unsigned integer 1794999995 = 2026-11-18 11:06:35Z
          07                                                       key 7: nonce: 8 bytes
            48 99 fb 8a 27 53 7e ef 02                             bstr of 8 bytes
  a0                                                               unprotected header: always empty (map of 0)
  58 20 1b 53 71 12 af 10 62 72 7e 02 a1 32 23 c1                  payload, attached: p, 32 bytes, the SHA-256 of the five chat values (32 bytes)
  af 93 50 aa e1 b7 19 f6 61 a0 6d a6 98 1b 42 53
  07 2d
  58 40 e7 ae 6b b3 fc d9 28 35 1c 26 67 b8 17 a4                  signature: 64 bytes (64 bytes)
  21 a6 05 12 9a 55 ae 17 58 49 93 0d 77 8e f4 9d
  65 1d e7 50 f1 2c fb 2c c9 b5 43 9c 41 f3 4a 7e
  c7 4f bd 5c 5e e4 c1 55 fb 09 9b e3 e0 05 91 2a
  70 05
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'b4e5e455109c9f0f',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1794999995,
      / nonce: 8 bytes / 7: h'99fb8a27537eef02'
    }
  } >>,
  / external_aad: rebuilt by the verifier, never sent / << [
    / version of the profile / 1,
    / use 2: prompt envelope / 2,
    / alg: the key's, never sent / -19,
    / audience: the API origin / "https://api.test.invalid"
  ] >>,
  / payload: the message's payload, or empty when detached / h'1b537112af1062727e02a13223c1af9350aae1b719f661a06da6981b4253072d'
]
```

As hex:

```text
846a5369676e617475726531581da20448b4e5e455109c9f0f0fa2061a6afd86bb074899fb8a27537eef02581e840102
32781868747470733a2f2f6170692e746573742e696e76616c696458201b537112af1062727e02a13223c1af9350aae1
b719f661a06da6981b4253072d
```

Check: the signature verifies over those bytes with the public key of `person-ed25519`.

### Prompt envelope, device path

- Vector: calls.json, case D1, header Prompt-User-Signature. Signed by the leaf `person-ed25519`.
- Header: `Prompt-User-Signature`.
- Attached, for the same reason. The verifier rebuilds the gateway's origin, because on the device path the envelope is presented to the gateway.

On the wire, base64url:

```text
hFgdogRItOXkVRCcnw8PogYaav2I-gdItPk2i3m91HegWCC2jSiqIRFHehtEwlxEZ3E3XplRPqzmPzy5FTeNWI88tVhA_ex0UZRaf-lU9ag5jod6cL0LsizvCYkw2Uvq4pn05wagywU6rWR1F2Dj6NnUhSikgYRRO_Qo7fHjb0MtBwnFBA
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'b4e5e455109c9f0f',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000570 / 2026-11-18 11:16:10Z /,
      / nonce: 8 bytes / 7: h'b4f9368b79bdd477'
    }
  } >>,
  / unprotected header: always empty / {},
  / payload, attached: p, 32 bytes, the SHA-256 of the five chat values / h'b68d28aa2111477a1b44c25c446771375e99513eace63f3cb915378d588f3cb5',
  / signature: 64 bytes / h'fdec7451945a7fe954f5a8398e877a70bd0bb22cef098930d94beae299f4e706a0cb053aad64751760e3e8d9d48528a48184513bf428edf1e36f432d0709c504'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  58 1d                                                            protected header: a bstr that holds a map, signed (29 bytes), holds CBOR
    a2                                                             protected header: a bstr that holds a map, signed (map of 2)
      04                                                           key 4: kid: first 8 bytes of the SHA-256 of the leaf's DER
        48 b4 e5 e4 55 10 9c 9f 0f                                 bstr of 8 bytes
      0f                                                           key 15: CWT Claims, RFC 9597
        a2                                                         map of 2
          06                                                       key 6: iat
            1a 6a fd 88 fa                                         unsigned integer 1795000570 = 2026-11-18 11:16:10Z
          07                                                       key 7: nonce: 8 bytes
            48 b4 f9 36 8b 79 bd d4 77                             bstr of 8 bytes
  a0                                                               unprotected header: always empty (map of 0)
  58 20 b6 8d 28 aa 21 11 47 7a 1b 44 c2 5c 44 67                  payload, attached: p, 32 bytes, the SHA-256 of the five chat values (32 bytes)
  71 37 5e 99 51 3e ac e6 3f 3c b9 15 37 8d 58 8f
  3c b5
  58 40 fd ec 74 51 94 5a 7f e9 54 f5 a8 39 8e 87                  signature: 64 bytes (64 bytes)
  7a 70 bd 0b b2 2c ef 09 89 30 d9 4b ea e2 99 f4
  e7 06 a0 cb 05 3a ad 64 75 17 60 e3 e8 d9 d4 85
  28 a4 81 84 51 3b f4 28 ed f1 e3 6f 43 2d 07 09
  c5 04
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'b4e5e455109c9f0f',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000570,
      / nonce: 8 bytes / 7: h'b4f9368b79bdd477'
    }
  } >>,
  / external_aad: rebuilt by the verifier, never sent / << [
    / version of the profile / 1,
    / use 2: prompt envelope / 2,
    / alg: the key's, never sent / -19,
    / audience: the model gateway / "https://models.test.invalid"
  ] >>,
  / payload: the message's payload, or empty when detached / h'b68d28aa2111477a1b44c25c446771375e99513eace63f3cb915378d588f3cb5'
]
```

As hex:

```text
846a5369676e617475726531581da20448b4e5e455109c9f0f0fa2061a6afd88fa0748b4f9368b79bdd4775821840102
32781b68747470733a2f2f6d6f64656c732e746573742e696e76616c69645820b68d28aa2111477a1b44c25c44677137
5e99513eace63f3cb915378d588f3cb5
```

Check: the signature verifies over those bytes with the public key of `person-ed25519`.

### Turn signature, cloud path

- Vector: calls.json, case C1, header Turn-Signature. Signed by the leaf `adam`.
- Header: `Turn-Signature`.
- Detached, because the verifier holds everything it covers. It rebuilds the run, the request and the statement's nonce, so the message carries only a header and a signature.

On the wire, base64url:

```text
hFgdogRIgzM0X0EM4jMPogYaav2JFwdITBWeAjR0sIGg9lhANcq-aqJ9nRsDN6Us4vnTYDzWrfOn4ae6ZmtXk-GQ2r6WtyYbbFRK_KspotAmA9Mi1HQnRYP32XZCoCkQmWaqCg
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'8333345f410ce233',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000599 / 2026-11-18 11:16:39Z /,
      / nonce: 8 bytes / 7: h'4c159e023474b081'
    }
  } >>,
  / unprotected header: always empty / {},
  / payload: nil, detached (the binding is in external_aad) / null,
  / signature: 64 bytes / h'35cabe6aa27d9d1b0337a52ce2f9d3603cd6adf3a7e1a7ba666b5793e190dabe96b7261b6c544afcab29a2d02603d322d474274583f7d97642a029109966aa0a'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  58 1d                                                            protected header: a bstr that holds a map, signed (29 bytes), holds CBOR
    a2                                                             protected header: a bstr that holds a map, signed (map of 2)
      04                                                           key 4: kid: first 8 bytes of the SHA-256 of the leaf's DER
        48 83 33 34 5f 41 0c e2 33                                 bstr of 8 bytes
      0f                                                           key 15: CWT Claims, RFC 9597
        a2                                                         map of 2
          06                                                       key 6: iat
            1a 6a fd 89 17                                         unsigned integer 1795000599 = 2026-11-18 11:16:39Z
          07                                                       key 7: nonce: 8 bytes
            48 4c 15 9e 02 34 74 b0 81                             bstr of 8 bytes
  a0                                                               unprotected header: always empty (map of 0)
  f6                                                               payload: nil, detached (the binding is in external_aad): None
  58 40 35 ca be 6a a2 7d 9d 1b 03 37 a5 2c e2 f9                  signature: 64 bytes (64 bytes)
  d3 60 3c d6 ad f3 a7 e1 a7 ba 66 6b 57 93 e1 90
  da be 96 b7 26 1b 6c 54 4a fc ab 29 a2 d0 26 03
  d3 22 d4 74 27 45 83 f7 d9 76 42 a0 29 10 99 66
  aa 0a
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'8333345f410ce233',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000599,
      / nonce: 8 bytes / 7: h'4c159e023474b081'
    }
  } >>,
  / external_aad: rebuilt by the verifier, never sent / << [
    / version of the profile / 1,
    / use 3: turn / 3,
    / alg: the key's, never sent / -19,
    / the run (X-Run-Id) / "run-test-0001",
    / method / "POST",
    / path / "/v1/chat/completions",
    / query, or null / null,
    / SHA-256 of the body / h'97dea652e1d8043773bede15b74167d0e0959c5dcdeb6d19050689253769f972',
    / the prompt's nonce (statement's or envelope's) / h'5964da055ae31cf8'
  ] >>,
  / payload: the message's payload, or empty when detached / h''
]
```

As hex:

```text
846a5369676e617475726531581da204488333345f410ce2330fa2061a6afd891707484c159e023474b0815858890103
326d72756e2d746573742d3030303164504f5354742f76312f636861742f636f6d706c6574696f6e73f6582097dea652
e1d8043773bede15b74167d0e0959c5dcdeb6d19050689253769f972485964da055ae31cf840
```

Check: the signature verifies over those bytes with the public key of `adam`.

### Turn signature, device path

- Vector: calls.json, case D1, header Turn-Signature. Signed by the leaf `device-turn`.
- Header: `Turn-Signature`.
- Detached, as on the cloud. The prompt's nonce is the envelope's, not a statement's.

On the wire, base64url:

```text
hFgdogRIqNLWBHAqowwPogYaav2JFwdIHUUxtLnRBSmg9lhAJscMV2Shaby-yq0dSkhj7AwI-J2H1gK1PHfxzKl-YOhT07qRj0-ATDiXawFxA3ENQhsJqQ4OCYPPOHikt624Ag
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'a8d2d604702aa30c',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000599 / 2026-11-18 11:16:39Z /,
      / nonce: 8 bytes / 7: h'1d4531b4b9d10529'
    }
  } >>,
  / unprotected header: always empty / {},
  / payload: nil, detached (the binding is in external_aad) / null,
  / signature: 64 bytes / h'26c70c5764a169bcbecaad1d4a4863ec0c08f89d87d602b53c77f1cca97e60e853d3ba918f4f804c38976b017103710d421b09a90e0e0983cf3878a4b7adb802'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  58 1d                                                            protected header: a bstr that holds a map, signed (29 bytes), holds CBOR
    a2                                                             protected header: a bstr that holds a map, signed (map of 2)
      04                                                           key 4: kid: first 8 bytes of the SHA-256 of the leaf's DER
        48 a8 d2 d6 04 70 2a a3 0c                                 bstr of 8 bytes
      0f                                                           key 15: CWT Claims, RFC 9597
        a2                                                         map of 2
          06                                                       key 6: iat
            1a 6a fd 89 17                                         unsigned integer 1795000599 = 2026-11-18 11:16:39Z
          07                                                       key 7: nonce: 8 bytes
            48 1d 45 31 b4 b9 d1 05 29                             bstr of 8 bytes
  a0                                                               unprotected header: always empty (map of 0)
  f6                                                               payload: nil, detached (the binding is in external_aad): None
  58 40 26 c7 0c 57 64 a1 69 bc be ca ad 1d 4a 48                  signature: 64 bytes (64 bytes)
  63 ec 0c 08 f8 9d 87 d6 02 b5 3c 77 f1 cc a9 7e
  60 e8 53 d3 ba 91 8f 4f 80 4c 38 97 6b 01 71 03
  71 0d 42 1b 09 a9 0e 0e 09 83 cf 38 78 a4 b7 ad
  b8 02
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'a8d2d604702aa30c',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000599,
      / nonce: 8 bytes / 7: h'1d4531b4b9d10529'
    }
  } >>,
  / external_aad: rebuilt by the verifier, never sent / << [
    / version of the profile / 1,
    / use 3: turn / 3,
    / alg: the key's, never sent / -19,
    / the run (X-Run-Id) / "run-test-0001",
    / method / "POST",
    / path / "/v1/chat/completions",
    / query, or null / null,
    / SHA-256 of the body / h'97dea652e1d8043773bede15b74167d0e0959c5dcdeb6d19050689253769f972',
    / the prompt's nonce (statement's or envelope's) / h'b4f9368b79bdd477'
  ] >>,
  / payload: the message's payload, or empty when detached / h''
]
```

As hex:

```text
846a5369676e617475726531581da20448a8d2d604702aa30c0fa2061a6afd891707481d4531b4b9d105295858890103
326d72756e2d746573742d3030303164504f5354742f76312f636861742f636f6d706c6574696f6e73f6582097dea652
e1d8043773bede15b74167d0e0959c5dcdeb6d19050689253769f97248b4f9368b79bdd47740
```

Check: the signature verifies over those bytes with the public key of `device-turn`.

### Request signature

- Vector: calls.json, case Q1, header Request-Signature. Signed by the leaf `request-ed25519`.
- Header: `Request-Signature`.
- Detached, because the verifier holds the whole request. It rebuilds the API origin, the method, the path, the query and the body's hash.

On the wire, base64url:

```text
hFgdogRIrQ6A8X_d2I4PogYaav2JFQdIPWfzrYlbs6Wg9lhAu9HJfWIQ-nI-DmH5Nh16tBIfonviV9Rlx4lVIPHE8G149BukSPhGctv0uIdcptAIQnALnc0Ag6AbaLBpRU_DDQ
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'ad0e80f17fddd88e',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000597 / 2026-11-18 11:16:37Z /,
      / nonce: 8 bytes / 7: h'3d67f3ad895bb3a5'
    }
  } >>,
  / unprotected header: always empty / {},
  / payload: nil, detached (the binding is in external_aad) / null,
  / signature: 64 bytes / h'bbd1c97d6210fa723e0e61f9361d7ab4121fa27be257d465c7895520f1c4f06d78f41ba448f84672dbf4b8875ca6d00842700b9dcd0083a01b68b069454fc30d'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  58 1d                                                            protected header: a bstr that holds a map, signed (29 bytes), holds CBOR
    a2                                                             protected header: a bstr that holds a map, signed (map of 2)
      04                                                           key 4: kid: first 8 bytes of the SHA-256 of the leaf's DER
        48 ad 0e 80 f1 7f dd d8 8e                                 bstr of 8 bytes
      0f                                                           key 15: CWT Claims, RFC 9597
        a2                                                         map of 2
          06                                                       key 6: iat
            1a 6a fd 89 15                                         unsigned integer 1795000597 = 2026-11-18 11:16:37Z
          07                                                       key 7: nonce: 8 bytes
            48 3d 67 f3 ad 89 5b b3 a5                             bstr of 8 bytes
  a0                                                               unprotected header: always empty (map of 0)
  f6                                                               payload: nil, detached (the binding is in external_aad): None
  58 40 bb d1 c9 7d 62 10 fa 72 3e 0e 61 f9 36 1d                  signature: 64 bytes (64 bytes)
  7a b4 12 1f a2 7b e2 57 d4 65 c7 89 55 20 f1 c4
  f0 6d 78 f4 1b a4 48 f8 46 72 db f4 b8 87 5c a6
  d0 08 42 70 0b 9d cd 00 83 a0 1b 68 b0 69 45 4f
  c3 0d
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'ad0e80f17fddd88e',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000597,
      / nonce: 8 bytes / 7: h'3d67f3ad895bb3a5'
    }
  } >>,
  / external_aad: rebuilt by the verifier, never sent / << [
    / version of the profile / 1,
    / use 4: request / 4,
    / alg: the key's, never sent / -19,
    / audience: the API origin / "https://api.test.invalid",
    / method / "PUT",
    / path / "/api/threads/7",
    / query, or null / "a=1",
    / SHA-256 of the body / h'5041bf1f713df204784353e82f6a4a535931cb64f1f4b4a5aeaffcb720918b22'
  ] >>,
  / payload: the message's payload, or empty when detached / h''
]
```

As hex:

```text
846a5369676e617475726531581da20448ad0e80f17fddd88e0fa2061a6afd891507483d67f3ad895bb3a55857880104
32781868747470733a2f2f6170692e746573742e696e76616c6964635055546e2f6170692f746872656164732f376361
3d3158205041bf1f713df204784353e82f6a4a535931cb64f1f4b4a5aeaffcb720918b2240
```

Check: the signature verifies over those bytes with the public key of `request-ed25519`.

### Request signature under a P-256 key

- Vector: calls.json, case Q2, header Request-Signature. Signed by the leaf `request-p256`.
- Header: `Request-Signature`.
- The same message under a P-256 key. The algorithm is `-9` in `external_aad`, and the signature is `r || s`, 64 bytes.

On the wire, base64url:

```text
hFgdogRIXntUTfiB4-sPogYaav2JFQdIr-saDHdWE5Kg9lhAjZquEGvCuZXfhjvqeHYKotEm1MM2ojLY8czNlajqufYcWg2b3ogJ-zcIrGOLPxF85UlNFW3LxGAkSET23Qll8Q
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'5e7b544df881e3eb',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000597 / 2026-11-18 11:16:37Z /,
      / nonce: 8 bytes / 7: h'afeb1a0c77561392'
    }
  } >>,
  / unprotected header: always empty / {},
  / payload: nil, detached (the binding is in external_aad) / null,
  / signature: 64 bytes / h'8d9aae106bc2b995df863bea78760aa2d126d4c336a232d8f1cccd95a8eab9f61c5a0d9bde8809fb3708ac638b3f117ce5494d156dcbc460244844f6dd0965f1'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  58 1d                                                            protected header: a bstr that holds a map, signed (29 bytes), holds CBOR
    a2                                                             protected header: a bstr that holds a map, signed (map of 2)
      04                                                           key 4: kid: first 8 bytes of the SHA-256 of the leaf's DER
        48 5e 7b 54 4d f8 81 e3 eb                                 bstr of 8 bytes
      0f                                                           key 15: CWT Claims, RFC 9597
        a2                                                         map of 2
          06                                                       key 6: iat
            1a 6a fd 89 15                                         unsigned integer 1795000597 = 2026-11-18 11:16:37Z
          07                                                       key 7: nonce: 8 bytes
            48 af eb 1a 0c 77 56 13 92                             bstr of 8 bytes
  a0                                                               unprotected header: always empty (map of 0)
  f6                                                               payload: nil, detached (the binding is in external_aad): None
  58 40 8d 9a ae 10 6b c2 b9 95 df 86 3b ea 78 76                  signature: 64 bytes (64 bytes)
  0a a2 d1 26 d4 c3 36 a2 32 d8 f1 cc cd 95 a8 ea
  b9 f6 1c 5a 0d 9b de 88 09 fb 37 08 ac 63 8b 3f
  11 7c e5 49 4d 15 6d cb c4 60 24 48 44 f6 dd 09
  65 f1
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: first 8 bytes of the SHA-256 of the leaf's DER / 4: h'5e7b544df881e3eb',
    / CWT Claims, RFC 9597 / 15: {
      / iat / 6: 1795000597,
      / nonce: 8 bytes / 7: h'afeb1a0c77561392'
    }
  } >>,
  / external_aad: rebuilt by the verifier, never sent / << [
    / version of the profile / 1,
    / use 4: request / 4,
    / alg: the key's, never sent / -9,
    / audience: the API origin / "https://api.test.invalid",
    / method / "PUT",
    / path / "/api/threads/7",
    / query, or null / "a=1",
    / SHA-256 of the body / h'5041bf1f713df204784353e82f6a4a535931cb64f1f4b4a5aeaffcb720918b22'
  ] >>,
  / payload: the message's payload, or empty when detached / h''
]
```

As hex:

```text
846a5369676e617475726531581da204485e7b544df881e3eb0fa2061a6afd89150748afeb1a0c775613925857880104
28781868747470733a2f2f6170692e746573742e696e76616c6964635055546e2f6170692f746872656164732f376361
3d3158205041bf1f713df204784353e82f6a4a535931cb64f1f4b4a5aeaffcb720918b2240
```

Check: the signature verifies over those bytes with the public key of `request-p256`.

### Role assertion

- Vector: assertions.json, case A1. Signed by another-idp's test key (`idp-assertion`).

On the wire, base64url:

```text
hEahBEMdcAGgWEOlAnF0ZXN0LXBlcnNvbi1hbGljZQQabN68mAYaav2JDmVyb2xlc4FkdXNlcmZkZXZpY2VvZGV2LXRlc3QtcmVxLWVkWEBnl5r8gZoVFOaj0yHkiOqzMCs0rkhGryE68txKKuERDyxc1T2YH5V4UKBuzanEhzPcSogIDByPeYv2eWhNTkgB
```

Diagnostic notation:

```text
[
  / protected header: a bstr that holds a map, signed / << {
    / kid: another-idp's signing key / 4: h'1d7001'
  } >>,
  / unprotected header: always empty / {},
  / payload, attached: a bstr that holds a CWT claims map (RFC 8392) / << {
    / sub / 2: "test-person-alice",
    / exp / 4: 1826536600,
    / iat / 6: 1795000590 / 2026-11-18 11:16:30Z /,
    "roles": [
      "user"
    ],
    "device": "dev-test-req-ed"
  } >>,
  / signature: 64 bytes / h'67979afc819a1514e6a3d321e488eab3302b34ae4846af213af2dc4a2ae1110f2c5cd53d981f957850a06ecda9c48733dc4a88080c1c8f798bf679684d4e4801'
]
```

Annotated hex:

```text
84                                                                 COSE_Sign1, untagged: [protected, unprotected, payload, signature] (array of 4)
  46                                                               protected header: a bstr that holds a map, signed (6 bytes), holds CBOR
    a1                                                             protected header: a bstr that holds a map, signed (map of 1)
      04                                                           key 4: kid: another-idp's signing key
        43 1d 70 01                                                bstr of 3 bytes
  a0                                                               unprotected header: always empty (map of 0)
  58 43                                                            payload, attached: a bstr that holds a CWT claims map (RFC 8392) (67 bytes), holds CBOR
    a5                                                             payload, attached: a bstr that holds a CWT claims map (RFC 8392) (map of 5)
      02                                                           key 2: sub
        71 74 65 73 74 2d 70 65 72 73 6f 6e 2d 61 6c 69            text "test-person-alice"
        63 65
      04                                                           key 4: exp
        1a 6c de bc 98                                             unsigned integer 1826536600
      06                                                           key 6: iat
        1a 6a fd 89 0e                                             unsigned integer 1795000590 = 2026-11-18 11:16:30Z
      65 72 6f 6c 65 73                                            key roles
        81                                                         array of 1
          64 75 73 65 72                                           text "user"
      66 64 65 76 69 63 65                                         key device
        6f 64 65 76 2d 74 65 73 74 2d 72 65 71 2d 65 64            text "dev-test-req-ed"
  58 40 67 97 9a fc 81 9a 15 14 e6 a3 d3 21 e4 88                  signature: 64 bytes (64 bytes)
  ea b3 30 2b 34 ae 48 46 af 21 3a f2 dc 4a 2a e1
  11 0f 2c 5c d5 3d 98 1f 95 78 50 a0 6e cd a9 c4
  87 33 dc 4a 88 08 0c 1c 8f 79 8b f6 79 68 4d 4e
  48 01
```

What is signed, the `Sig_structure` of RFC 9052 section 4.4 (the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):

```text
[
  / context string / "Signature1",
  / body_protected: the message's protected bytes / << {
    / kid: another-idp's signing key / 4: h'1d7001'
  } >>,
  / external_aad: empty here, so no use or alg is bound / h'',
  / payload: the message's payload, or empty when detached / << {
    / sub / 2: "test-person-alice",
    / exp / 4: 1826536600,
    / iat / 6: 1795000590,
    "roles": [
      "user"
    ],
    "device": "dev-test-req-ed"
  } >>
]
```

As hex:

```text
846a5369676e61747572653146a104431d7001405843a50271746573742d706572736f6e2d616c696365041a6cdebc98
061a6afd890e65726f6c6573816475736572666465766963656f6465762d746573742d7265712d6564
```

Check: the signature verifies over those bytes with the public key of `idp-assertion`.

### Sealed certificate record

- Vector: records.json, record `request-ed25519`. Signed by another-idp's test key (`idp-assertion`).

On the wire, base64url:

```text
glhYifVYIEcBIYmbRLPU4aRjMa4G-oR-8E53_2M1zgBGyMlbsqvmcXRlc3QtcGVyc29uLWFsaWNlb2Rldi10ZXN0LXJlcS1lZGVwaG9uZQMCGmr9eLAaawazMFhAiMyaDnmkoCEhOvUa9ef6PhgMrfxl5rsBqOajB4WWjm2pAYvAj659zj7j8u5wq5tw8DLcNOYckxH-xNNNy3pqAA
```

Diagnostic notation:

```text
[
  / the record: a bstr that holds an array of 9 / << [
    / the key is Ed25519 (true) or P-256 (false) / true,
    / the public key, raw: 32 bytes for Ed25519 / h'470121899b44b3d4e1a46331ae06fa847ef04e77ff6335ce0046c8c95bb2abe6',
    / the person / "test-person-alice",
    / the device / "dev-test-req-ed",
    / the kind / "phone",
    / the purpose: 1 prompt, 2 turn, 3 request, 4 statement, 5 git / 3,
    / the issuer's class: 1 workload, 2 devices / 2,
    / notBefore, seconds / 1794996400,
    / notAfter, seconds / 1795601200
  ] >>,
  / seal: another-idp's signature, 64 bytes / h'88cc9a0e79a4a021213af51af5e7fa3e180cadfc65e6bb01a8e6a30785968e6da9018bc08fae7dce3ee3f2ee70ab9b70f032dc34e61c9311fec4d34dcb7a6a00'
]
```

Annotated hex:

```text
82                                                                 sealed record: [record, seal] (array of 2)
  58 58                                                            the record: a bstr that holds an array of 9 (88 bytes), holds CBOR
    89                                                             the record: a bstr that holds an array of 9 (array of 9)
      f5                                                           the key is Ed25519 (true) or P-256 (false): True
      58 20 47 01 21 89 9b 44 b3 d4 e1 a4 63 31 ae 06              the public key, raw: 32 bytes for Ed25519 (32 bytes)
      fa 84 7e f0 4e 77 ff 63 35 ce 00 46 c8 c9 5b b2
      ab e6
      71 74 65 73 74 2d 70 65 72 73 6f 6e 2d 61 6c 69              the person: text "test-person-alice"
      63 65
      6f 64 65 76 2d 74 65 73 74 2d 72 65 71 2d 65 64              the device: text "dev-test-req-ed"
      65 70 68 6f 6e 65                                            the kind: text "phone"
      03                                                           the purpose: 1 prompt, 2 turn, 3 request, 4 statement, 5 git: 3
      02                                                           the issuer's class: 1 workload, 2 devices: 2
      1a 6a fd 78 b0                                               notBefore, seconds: 1794996400
      1a 6b 06 b3 30                                               notAfter, seconds: 1795601200
  58 40 88 cc 9a 0e 79 a4 a0 21 21 3a f5 1a f5 e7                  seal: another-idp's signature, 64 bytes (64 bytes)
  fa 3e 18 0c ad fc 65 e6 bb 01 a8 e6 a3 07 85 96
  8e 6d a9 01 8b c0 8f ae 7d ce 3e e3 f2 ee 70 ab
  9b 70 f0 32 dc 34 e6 1c 93 11 fe c4 d3 4d cb 7a
  6a 00
```

What is signed: the bytes `"cert-cache/1" || kid || record`, where `record` is the inner bstr above.

```text
kid    ad0e80f17fddd88e
```

Check: the signature verifies over those bytes with the public key of `idp-assertion`.
