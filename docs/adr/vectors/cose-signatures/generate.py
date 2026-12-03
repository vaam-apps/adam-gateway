#!/usr/bin/env python3
"""Regenerate the COSE signature test vectors of ADR-0033 and ADR-0034, as amended on 2026-11-30. TEST ONLY:
every key here is public.

    python3 docs/adr/vectors/cose-signatures/generate.py          write the vectors
    python3 docs/adr/vectors/cose-signatures/generate.py --check  regenerate into a scratch directory and diff
                                                                   (exit 1 on drift)
    python3 docs/adr/vectors/cose-signatures/generate.py --sizes  print the header bytes per message

Needs only the Python `cryptography` package. Every input is fixed: the keys (in `keys/`), the serial numbers, the
validity windows, the nonces and the times, so two runs write the same bytes. Ed25519 is deterministic; ES256 uses
RFC 6979 nonces, but a verifier must treat an ES256 message as "this verifies", never compare its bytes.

The wire is the minimal profile of ADR-0034's second amendment: an untagged COSE_Sign1 (RFC 9052) over
deterministic CBOR (RFC 8949 4.2.1), protected header {4 kid, 15 {6 iat, 7 nonce}}, no alg, an empty unprotected
header, the context rebuilt by the verifier into external_aad. The reference verifier that reads these files is
crates/lib/another-service/tests/cose_signature_vectors.rs.
"""
from __future__ import annotations

import base64, datetime, filecmp, hashlib, json, pathlib, shutil, sys, tempfile

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, ed25519
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

HERE = pathlib.Path(__file__).resolve().parent
NOW = 1_795_000_600
GATEWAY_AUD = "https://models.test.invalid"
API_AUD = "https://api.test.invalid"
ORCH = "spiffe://another/ns/another-agentic/sa/orchestrator"
ALICE, BOB = "test-person-alice", "test-person-bob"
RUN = "run-test-0001"
PATH = "/v1/chat/completions"
BODY = '{"model":"test-model","messages":[{"role":"user","content":"Summarise the open pull requests of the example repository."}],"stream":true}'
SIGNING_CLIENTS = ["another-direct", "another-direct-software", "another-store", "another-web"]
USE = {"statement": 1, "prompt": 2, "turn": 3, "request": 4}
# A stream chunk is signed over a structure of its own, with its own context string, so that a chunk signature can never be read
# as a COSE_Sign1; the header item names the chunk hash with a private (below -65536) label, not RFC 9995's 258.
CHUNK_CONTEXT = "AnotherStreamChunk/1"
CHUNK_HASH_LABEL = -70000
TEST_ONLY_KEY = b"TEST ONLY: a published test-vector key of ADR-0033 and ADR-0034 (COSE). Never use it outside tests. opengrep-ignore\n"

# ---- deterministic CBOR (RFC 8949 4.2.1), the subset the vectors use ---------------------------------


def head(major: int, n: int) -> bytes:
    m = major << 5
    if n < 24: return bytes([m | n])
    if n < 1 << 8: return bytes([m | 24, n])
    if n < 1 << 16: return bytes([m | 25]) + n.to_bytes(2, "big")
    if n < 1 << 32: return bytes([m | 26]) + n.to_bytes(4, "big")
    return bytes([m | 27]) + n.to_bytes(8, "big")


def enc(v) -> bytes:
    if v is None: return b"\xf6"
    if v is True: return b"\xf5"
    if v is False: return b"\xf4"
    if isinstance(v, int): return head(0, v) if v >= 0 else head(1, -1 - v)
    if isinstance(v, (bytes, bytearray)): return head(2, len(v)) + bytes(v)
    if isinstance(v, str):
        b = v.encode()
        return head(3, len(b)) + b
    if isinstance(v, (list, tuple)): return head(4, len(v)) + b"".join(enc(x) for x in v)
    if isinstance(v, dict):
        items = sorted((enc(k), enc(x)) for k, x in v.items())
        assert len({k for k, _ in items}) == len(items), "duplicate key"
        return head(5, len(items)) + b"".join(k + x for k, x in items)
    raise TypeError(type(v))


def sha(b: bytes) -> bytes: return hashlib.sha256(b).digest()
def b64u(b: bytes) -> str: return base64.urlsafe_b64encode(b).rstrip(b"=").decode()
def label_bytes(label: str, n: int) -> bytes: return sha(label.encode())[:n]


# ---- the prompt envelope's `p` (ADR-0034, "the bytes of `p`") ----------------------------------------
# p = SHA-256 of the deterministic CBOR array [agent, content_sha256, msg, props_sha256, thread]: five items, three text strings and
# two 32-byte byte strings. The two inner hashes are SHA-256 of the RFC 8785 (JCS) form of the chat request's own JSON, because that
# JSON can hold floats and the CBOR profile refuses them.


def jcs(value) -> str:
    """RFC 8785 for the values the vectors use: no exponents (an integer above 2^53 prints as the double it rounds to), no lone surrogates. Keys sort by UTF-16 code units."""
    if value is None: return "null"
    if value is True: return "true"
    if value is False: return "false"
    if isinstance(value, int):
        # an integer above 2^53 is not a double: JCS prints the double it rounds to (RFC 8785 3.2.2.3)
        return str(value) if abs(value) <= 2**53 else str(int(float(value)))
    if isinstance(value, float):
        assert value == value and abs(value) != float("inf"), "JCS refuses NaN and infinities"
        if value.is_integer() and abs(value) < 1e21: return str(int(value))
        t = repr(value)
        assert "e" not in t and "E" not in t, "this generator does not print exponents"
        return t
    if isinstance(value, str):
        assert not any(0xD800 <= ord(c) <= 0xDFFF for c in value), "JCS refuses a lone surrogate"
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list): return "[" + ",".join(jcs(v) for v in value) + "]"
    if isinstance(value, dict):
        return "{" + ",".join(jcs(k) + ":" + jcs(value[k]) for k in sorted(value, key=lambda k: k.encode("utf-16-be"))) + "}"
    raise TypeError(type(value))


def p_of(agent: str, msg: str, thread: str, content, props) -> dict:
    cj, pj = jcs(content).encode(), jcs(props).encode()
    ch, ph = sha(cj), sha(pj)
    cbor = enc([agent, ch, msg, ph, thread])
    return {"content_jcs": cj.decode(), "props_jcs": pj.decode(), "content_sha256": ch.hex(), "props_sha256": ph.hex(), "cbor": cbor.hex(), "p": sha(cbor).hex()}


_TEXT = "Summarise the open pull requests of the example repository."
# id: (description, agent, msg, thread, content as it arrived, forwardedProps as it arrived)
P_CASES = {
    "plain": ("A string content and props of integers and strings.", "adam", "msg-test-0001", "thread-test-0001", _TEXT,
              {"vymalo": {"model": "test-model", "reasoning": "medium"}, "maxTurns": 12}),
    "float-props": ("The same content; props hold a float (0.25) and a negative integer. This is why the two inner hashes stay JSON: the CBOR profile refuses floats.", "adam", "msg-test-0002", "thread-test-0001", _TEXT,
                    {"maxTurns": 12, "temperature": 0.25, "limits": {"limit": 1500000, "offset": -3}}),
    "empty-props": ("No forwardedProps: they hash as {}.", "adam", "msg-test-0003", "thread-test-0001", _TEXT, {}),
    "non-ascii": ("Multi-part content with non-ASCII text, and a thread id with non-ASCII letters: CBOR counts the UTF-8 bytes, JCS keeps the characters as they are.", "adam", "msg-test-0004", "fil-\u00e9t\u00e9-0004",
                  [{"type": "text", "text": "Bonjour, \u00e7a va ? R\u00e9sume le fil \u00ab projet \u00bb \U0001F642"}, {"type": "text", "text": "\u65e5\u672c\u8a9e\u306e\u90e8\u5206\u3082\u3042\u308a\u307e\u3059\u3002"}], {"temperature": 0.5}),
    "jcs-edges": ("JCS edges: a string with a line feed, a tab, a quote and U+0001 (escaped as \\n, \\t, \\\" and \\u0001), an integer above 2^53 (9007199254740993 prints as the double 9007199254740992), 2^53 itself, and member names that sort differently by code point and by UTF-16 code unit.", "adam", "msg-test-0005", "thread-test-0001",
                  "line one\nline two\ttab \"quoted\" \u0001 end", {"big": 9007199254740993, "exact": 9007199254740992, "negative": -9007199254740993, "\uff5e": 1, "\U0001F600": 2}),
}


def p_value(case: str) -> bytes:
    _, agent, msg, thread, content, props = P_CASES[case]
    return bytes.fromhex(p_of(agent, msg, thread, content, props)["p"])


def p_vectors() -> dict:
    cases = []
    for id, (desc, agent, msg, thread, content, props) in P_CASES.items():
        cases.append({"id": id, "description": desc, "agent": agent, "msg": msg, "thread": thread, "content": content, "forwardedProps": props, **p_of(agent, msg, thread, content, props)})
    return {"test_only": True,
            "description": "The bytes of the prompt envelope's `p` (ADR-0034, amended 2026-11-30, \"the bytes of p\"). p is the SHA-256 of the deterministic CBOR array [agent, content_sha256, msg, props_sha256, thread]: agent, msg and thread are text strings; the two hashes are 32-byte byte strings. Each hash is the SHA-256 of the RFC 8785 (JCS) form of the chat request's JSON as it arrived. All hashes and `cbor` are in hex.",
            "order": ["agent", "content_sha256", "msg", "props_sha256", "thread"], "cases": cases}

# ---- the PKI ---------------------------------------------------------------------------------------

DAY = 86400
T0 = datetime.datetime(2026, 11, 18, 10, 6, 40, tzinfo=datetime.timezone.utc)
def at(d, **kw): return d + datetime.timedelta(**kw)

# stem: (serial, issuer, purpose, holder, validity (nb, na), key file)
def person(sub, kind, dev): return ("person", sub, kind, dev)
LEAVES = {
    "orchestrator": (4097, "workload", "statement", ("workload", ORCH), (T0, at(T0, days=3)), "orchestrator"),
    "orchestrator-revoked": (4098, "workload", "statement", ("workload", ORCH), (T0, at(T0, days=3)), "orchestrator-revoked"),
    "orchestrator-unregistered": (4099, "workload", "statement", ("workload", ORCH), (T0, at(T0, days=3)), "orchestrator-unregistered"),
    # a cloud run's turn leaf (ADR-0040): the person and the run are in the SAN, kind `agent`, the run id where a device id stands
    "adam": (8193, "workload", "turn", person(ALICE, "agent", RUN), (T0, at(T0, days=3)), "adam"),
    "adam-revoked": (8194, "workload", "turn", person(ALICE, "agent", RUN), (T0, at(T0, days=3)), "adam-revoked"),
    "adam-run-2": (8195, "workload", "turn", person(ALICE, "agent", "run-test-0002"), (T0, at(T0, days=3)), "adam"),
    "person-ed25519": (12289, "devices", "prompt", person(ALICE, "desktop", "dev-test-ed25519"), (T0, at(T0, days=7)), "person-ed25519"),
    "person-p256": (12290, "devices", "prompt", person(ALICE, "phone", "dev-test-p256"), (T0, at(T0, days=7)), "person-p256"),
    "device-turn": (12291, "devices", "turn", person(ALICE, "desktop", "dev-test-ed25519"), (T0, at(T0, days=7)), "device-turn"),
    "device-revoked": (12292, "devices", "prompt", person(ALICE, "phone", "dev-test-revoked"), (T0, at(T0, days=7)), "device-revoked"),
    "device-expired": (12293, "devices", "prompt", person(ALICE, "phone", "dev-test-expired"), (at(T0, days=-7), datetime.datetime(2026, 11, 18, 11, 5, 40, tzinfo=datetime.timezone.utc)), "device-expired"),
    "device-turn-unregistered": (12294, "devices", "turn", person(ALICE, "desktop", "dev-test-unregistered"), (T0, at(T0, days=7)), "device-turn-unregistered"),
    "orchestrator-wrong-ca": (12295, "devices", "statement", ("workload", ORCH), (T0, at(T0, days=7)), "orchestrator-wrong-ca"),
    "person-web": (12296, "devices", "prompt", person(ALICE, "web", "dev-test-web"), (T0, at(T0, days=7)), "person-web"),
    "person-web-ed25519": (12297, "devices", "prompt", person(ALICE, "web", "dev-test-web-ed25519"), (T0, at(T0, days=7)), "person-web-ed25519"),
    "request-ed25519": (0x3010, "devices", "request", person(ALICE, "phone", "dev-test-req-ed"), (T0, at(T0, days=7)), "request-ed25519"),
    "request-p256": (0x3011, "devices", "request", person(ALICE, "phone", "dev-test-req-p256"), (T0, at(T0, days=7)), "request-p256"),
    "request-two-uses": (0x3012, "devices", "request", person(ALICE, "phone", "dev-test-two"), (T0, at(T0, days=7)), "request-ed25519"),
    "request-old-san": (0x3013, "devices", "request", ("old", "urn:another:person:test-person-alice:phone:dev-test-old"), (T0, at(T0, days=7)), "request-ed25519"),
}


def san_uri(purpose, holder):
    kind = holder[0]
    if kind == "person": return f"urn:another:use:{purpose}:person:{holder[1]}:{holder[2]}:{holder[3]}"
    if kind in ("workload", "agent"): return f"urn:another:use:{purpose}:{kind}:{holder[1]}"
    return holder[1]


def load_key(stem):
    return serialization.load_pem_private_key((HERE / "keys" / f"{stem}.test-only.key.pem").read_bytes(), None)


class Pki:
    def __init__(self):
        self.inter = {n: (x509.load_pem_x509_certificate((HERE / "chain" / f"{n}-intermediate.test-only.crt.pem").read_bytes()), load_key(f"{n}-intermediate")) for n in ("workload", "devices")}
        self.keys = {s: load_key(v[5]) for s, v in LEAVES.items()}
        self.certs = {s: self.issue(s) for s in LEAVES}

    def issue(self, stem):
        serial, issuer, purpose, holder, (nb, na), _ = LEAVES[stem]
        ic, ik = self.inter[issuer]
        key = self.keys[stem]
        sans = [san_uri(purpose, holder)]
        if stem == "request-two-uses": sans.append(san_uri("turn", holder))
        b = (x509.CertificateBuilder().subject_name(x509.Name([x509.NameAttribute(NameOID.ORGANIZATION_NAME, "Another (TEST ONLY)"), x509.NameAttribute(NameOID.COMMON_NAME, f"{stem} (TEST ONLY)")]))
             .issuer_name(ic.subject).public_key(key.public_key()).serial_number(serial).not_valid_before(nb).not_valid_after(na)
             .add_extension(x509.BasicConstraints(ca=False, path_length=None), True)
             .add_extension(x509.KeyUsage(True, False, False, False, False, False, False, False, False), True)
             .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.CODE_SIGNING]), False)
             .add_extension(x509.SubjectAlternativeName([x509.UniformResourceIdentifier(s) for s in sans]), False)
             .add_extension(x509.SubjectKeyIdentifier.from_public_key(key.public_key()), False)
             .add_extension(x509.AuthorityKeyIdentifier.from_issuer_subject_key_identifier(ic.extensions.get_extension_for_class(x509.SubjectKeyIdentifier).value), False))
        return b.sign(ik, None)

    def der(self, stem): return self.certs[stem].public_bytes(serialization.Encoding.DER)
    def inter_der(self, stem): return self.inter[LEAVES[stem][1]][0].public_bytes(serialization.Encoding.DER)
    def kid(self, stem): return sha(self.der(stem))[:8]
    def is_ed(self, stem): return isinstance(self.keys[stem], ed25519.Ed25519PrivateKey)
    def alg(self, stem): return -19 if self.is_ed(stem) else -9

    def sign(self, stem, msg: bytes) -> bytes:
        k = self.keys[stem]
        if self.is_ed(stem): return k.sign(msg)
        r, s = decode_dss_signature(k.sign(msg, ec.ECDSA(hashes.SHA256(), deterministic_signing=True)))
        return r.to_bytes(32, "big") + s.to_bytes(32, "big")

# ---- the minimal profile -----------------------------------------------------------------------------


def protected(kid: bytes, iat: int, nonce: bytes) -> bytes:
    return enc({4: kid, 15: {6: iat, 7: nonce}})


def aad(use: str, alg: int, ctx: list) -> bytes:
    return enc([1, USE[use], alg, *ctx])


def cose_sign1(pki: Pki, stem: str, prot: bytes, aad_bytes: bytes, payload: bytes | None, *, detached_payload_signed: bytes = b"") -> bytes:
    """`payload` None is a detached message (nil); the Sig_structure then signs an empty payload."""
    tbs = enc(["Signature1", prot, aad_bytes, payload if payload is not None else detached_payload_signed])
    sig = pki.sign(stem, tbs)
    return enc([prot, {}, payload, sig])


def msg(pki, stem, use, iat, nonce, ctx, payload=None, *, alg=None, kid=None, prot=None):
    kid = pki.kid(stem) if kid is None else kid
    prot = protected(kid, iat, nonce) if prot is None else prot
    a = aad(use, pki.alg(stem) if alg is None else alg, ctx)
    return cose_sign1(pki, stem, prot, a, payload)


def turn_ctx(run, method, path, query, body, prompt_jti): return [run, method, path, query, sha(body.encode()), prompt_jti]
def request_ctx(aud, method, path, query, body): return [aud, method, path, query, sha(body.encode())]


def statement_payload(env_hash, content_hash=None):
    return enc(["ctx-test-0001", "a2a-msg-test-0001", "coder", "thread-test-0001", content_hash or sha(b"content"), env_hash, "chat"])

# ---- cases --------------------------------------------------------------------------------------------


def ctx0(**kw):
    c = {"now": NOW, "crl_fetched_at": NOW - 1800, "run_id": RUN, "run_person": ALICE, "azp": "another-direct", "seen": []}
    c.update(kw)
    return c


class Case:
    def __init__(self, id, description, headers, request, context, expect, registry_patch=None):
        self.d = {"id": id, "description": description, "headers": {k: b64u(v) for k, v in headers.items() if v is not None}, "request": request,
                  "context": context, "expect": expect}
        if registry_patch: self.d["registry_patch"] = registry_patch


def allow(): return {"result": "allow"}
def deny(reason): return {"result": "deny", "reason": reason}


def cloud(pki, *, st_stem="orchestrator", st_aud=GATEWAY_AUD, st_sub=ALICE, st_azp="another-direct", st_iat=NOW - 600, st_nonce=None,
          env_stem="person-ed25519", env_aud=API_AUD, env_iat=NOW - 605, env_nonce=None, env_hash_override=None, with_envelope=True, env_tamper=False,
          tn_stem="adam", tn_iat=NOW - 1, tn_nonce=None, tn_ctx=None, tn_alg=None, request=None, with_turn=True):
    st_nonce = st_nonce or label_bytes("jti-1", 8)
    env_nonce = env_nonce or label_bytes("env-nonce-1", 8)
    tn_nonce = tn_nonce or label_bytes("turn-nonce-1", 8)
    request = request or {"method": "POST", "path": PATH, "query": None, "body": BODY}
    env = msg(pki, env_stem, "prompt", env_iat, env_nonce, [env_aud], p_value("plain")) if with_envelope else None
    if env_tamper and env:
        env = env[:-1] + bytes([env[-1] ^ 1])
    env_hash = env_hash_override if env_hash_override is not None else (sha(env) if env else None)
    st = msg(pki, st_stem, "statement", st_iat, st_nonce, [st_aud, st_sub, st_azp], statement_payload(env_hash))
    tc = tn_ctx or turn_ctx(RUN, request["method"], request["path"], request["query"], request["body"], st_nonce)
    tn = msg(pki, tn_stem, "turn", tn_iat, tn_nonce, tc, None, alg=tn_alg) if with_turn else None
    return st, env, tn, request


def device(pki, *, env_stem="person-ed25519", env_aud=GATEWAY_AUD, env_iat=NOW - 30, env_nonce=None, tn_stem="device-turn", tn_iat=NOW - 1, tn_nonce=None, request=None, tn_ctx=None):
    env_nonce = env_nonce or label_bytes("env-nonce-2", 8)
    tn_nonce = tn_nonce or label_bytes("turn-nonce-2", 8)
    request = request or {"method": "POST", "path": PATH, "query": None, "body": BODY}
    env = msg(pki, env_stem, "prompt", env_iat, env_nonce, [env_aud], p_value("float-props"))
    tc = tn_ctx or turn_ctx(RUN, request["method"], request["path"], request["query"], request["body"], env_nonce)
    return env, msg(pki, tn_stem, "turn", tn_iat, tn_nonce, tc, None), request


def build_cases(pki: Pki):
    C = []
    H = lambda st=None, env=None, tn=None, rq=None: {"Prompt-Statement": st, "Prompt-User-Signature": env, "Turn-Signature": tn, "Request-Signature": rq}
    def add(id, desc, headers, request, ctx, expect, **kw): C.append(Case(id, desc, headers, request, ctx, expect, **kw).d)
    flip = lambda m: m[:-1] + bytes([m[-1] ^ 1])

    st, env, tn, rq = cloud(pki)
    add("C1", "An honest cloud call: the orchestrator's statement, the person's Ed25519 envelope, cloud adam's turn signature.", H(st, env, tn), rq, ctx0(), allow())
    st2, env2, tn2, _ = cloud(pki, env_stem="person-p256", env_nonce=label_bytes("env-nonce-3", 8), st_nonce=label_bytes("jti-3", 8), tn_nonce=label_bytes("turn-nonce-3", 8))
    add("C2", "The same with a phone's ES256 envelope. Verify it, never compare its bytes.", H(st2, env2, tn2), rq, ctx0(), allow())
    st3, env3, tn3, _ = cloud(pki, env_stem="person-web", st_azp="another-web", st_nonce=label_bytes("jti-4", 8), env_nonce=label_bytes("env-nonce-4", 8), tn_nonce=label_bytes("turn-nonce-4", 8))
    add("C3", "A web browser's envelope: a P-256 key under a certificate of kind web, the statement's client another-web.", H(st3, env3, tn3), rq, ctx0(azp="another-web"), allow())
    e1, t1, rqd = device(pki)
    add("D1", "An honest device call: the envelope for the gateway and the desktop's own turn signature.", H(None, e1, t1), rqd, ctx0(), allow())
    e2, t2, _ = device(pki, env_stem="person-p256", env_nonce=label_bytes("env-nonce-5", 8), tn_nonce=label_bytes("turn-nonce-5", 8))
    add("D2", "The same with a phone's ES256 envelope.", H(None, e2, t2), rqd, ctx0(), allow())

    # requests (row 276)
    def req(stem, nonce, **kw):
        r = {"method": kw.pop("method", "PUT"), "path": kw.pop("path", "/api/threads/7"), "query": kw.pop("query", "a=1"), "body": kw.pop("body", '{"x":1}')}
        iat = kw.pop("iat", NOW - 3)
        return msg(pki, stem, "request", iat, nonce, request_ctx(kw.pop("aud", API_AUD), r["method"], r["path"], r["query"], r["body"]), None, **kw), r
    rm, rr = req("request-ed25519", label_bytes("rq-1", 8))
    add("Q1", "An ordinary call's request signature, Ed25519.", H(rq=rm), rr, ctx0(), allow())
    rm2, _ = req("request-p256", label_bytes("rq-2", 8))
    add("Q2", "The same with a P-256 request key.", H(rq=rm2), rr, ctx0(), allow())

    # ---- refusals of the cloud path
    def cloud_neg(id, desc, reason, ctx=None, mutate=None, **kw):
        st, env, tn, rq = cloud(pki, **kw)
        h = H(st, env, tn)
        if mutate: h = mutate(h)
        add(id, desc, h, rq, ctx or ctx0(), deny(reason))
    cloud_neg("N1", "A bit of the turn signature flipped.", "bad_signature", mutate=lambda h: {**h, "Turn-Signature": flip(h["Turn-Signature"])})
    cloud_neg("N2", "A bit of the statement's signature flipped.", "bad_signature", mutate=lambda h: {**h, "Prompt-Statement": flip(h["Prompt-Statement"])})
    cloud_neg("N3", "A bit of the envelope's signature flipped after the statement was made: the statement's hash of the envelope no longer matches.", "mismatch", mutate=lambda h: {**h, "Prompt-User-Signature": flip(h["Prompt-User-Signature"])})
    cloud_neg("N3b", "The statement vouches for an envelope whose signature has a flipped bit: the envelope's own signature fails.", "bad_signature", env_tamper=True)
    st, env, tn, rq = cloud(pki)
    add("N4", "The body changed after the turn was signed.", H(st, env, tn), {**rq, "body": BODY.replace("true", "false")}, ctx0(), deny("bad_signature"))
    add("N5", "Another path.", H(st, env, tn), {**rq, "path": "/v1/responses"}, ctx0(), deny("bad_signature"))
    add("N6", "Another method.", H(st, env, tn), {**rq, "method": "PUT"}, ctx0(), deny("bad_signature"))
    add("N7", "A query the signature does not cover.", H(st, env, tn), {**rq, "query": "a=1"}, ctx0(), deny("bad_signature"))
    add("N8", "The call is run 2 and the turn leaf names run 1.", H(st, env, tn), rq, ctx0(run_id="run-test-0002"), deny("bad_chain"))
    cloud_neg("N9", "The turn signature binds another prompt `jti`.", "bad_signature", tn_ctx=turn_ctx(RUN, "POST", PATH, None, BODY, label_bytes("other", 8)))
    cloud_neg("N10", "The statement holds a hash that is not the envelope's.", "mismatch", env_hash_override=sha(b"another envelope"))
    cloud_neg("N11", "A signing client's statement with no envelope.", "missing", with_envelope=False)
    cloud_neg("N12", "The statement is signed for another audience.", "bad_signature", st_aud=API_AUD)
    cloud_neg("N13", "The statement names another person than the run's.", "bad_signature", st_sub=BOB)
    cloud_neg("N14", "The statement names another client than the token's.", "bad_signature", st_azp="another-store")
    cloud_neg("N15", "The envelope is signed for the gateway: the cloud path wants the API origin.", "bad_signature", env_aud=GATEWAY_AUD)
    cloud_neg("N16", "The statement is older than 24 hours.", "expired", ctx=ctx0(now=NOW + 90000, crl_fetched_at=NOW + 90000 - 1800), st_iat=NOW - 600, env_iat=NOW - 605, tn_iat=NOW + 90000 - 1)
    cloud_neg("N17", "The envelope is more than 300 seconds before the statement.", "expired", env_iat=NOW - 600 - 301)
    cloud_neg("N18", "The turn signature is 301 seconds old.", "expired", tn_iat=NOW - 301)
    cloud_neg("N19", "The statement is signed by a revoked leaf.", "revoked", st_stem="orchestrator-revoked")
    cloud_neg("N20", "The statement is signed by a leaf nobody registered.", "unknown_key", st_stem="orchestrator-unregistered")
    cloud_neg("N21", "The statement's leaf has the orchestrator's identity and was issued by the devices intermediate.", "bad_chain", st_stem="orchestrator-wrong-ca")
    cloud_neg("N22", "The turn signature is made by the orchestrator's key: a statement key is not a turn key.", "bad_chain", tn_stem="orchestrator")
    cloud_neg("N35", "The turn signature is made by the leaf of another run of the same person.", "bad_chain", tn_stem="adam-run-2")
    cloud_neg("N23", "The turn signature is made by a revoked cloud adam leaf.", "revoked", tn_stem="adam-revoked")
    cloud_neg("N24", "The envelope is signed by a prompt key of a person who is not the run's (the web leaf with an Ed25519 key).", "bad_chain", env_stem="person-web-ed25519")
    cloud_neg("N25", "The envelope's leaf is past its seven days.", "expired", env_stem="device-expired")
    cloud_neg("N26", "The envelope's leaf is on the devices CRL.", "revoked", env_stem="device-revoked")
    cloud_neg("N27", "The envelope is signed by a turn key: a turn certificate is not a prompt certificate.", "bad_chain", env_stem="device-turn")
    cloud_neg("N28", "The CRL was fetched three hours ago.", "crl_stale", ctx=ctx0(crl_fetched_at=NOW - 10800))
    cloud_neg("N29", "No turn signature.", "missing", with_turn=False)
    st, env, tn, rq = cloud(pki)
    add("N30", "The statement's `jti` was first seen with another run.", H(st, env, tn), rq, ctx0(seen=[{"kind": "statement_jti", "id": b64u(label_bytes("jti-1", 8)), "run": "run-test-0002"}]), deny("replayed"))
    add("N31", "The envelope's (kid, nonce) was first seen with another run.", H(st, env, tn), rq, ctx0(seen=[{"kind": "envelope", "id": b64u(pki.kid("person-ed25519")), "nonce": b64u(label_bytes("env-nonce-1", 8)), "run": "run-test-0002"}]), deny("replayed"))
    add("N32", "The turn signature's (kid, nonce) was seen.", H(st, env, tn), rq, ctx0(seen=[{"kind": "turn", "id": b64u(pki.kid("adam")), "nonce": b64u(label_bytes("turn-nonce-1", 8)), "run": RUN}]), deny("replayed"))
    add("N33", "The same call with the run's own seen entries is not a replay.", H(st, env, tn), rq, ctx0(seen=[{"kind": "statement_jti", "id": b64u(label_bytes("jti-1", 8)), "run": RUN}]), allow())
    add("N34", "A certificate registered under a kid that is not its own hash (the registry is patched): the leaf of another key.", H(st, env, tn), rq, ctx0(), deny("bad_chain"),
        registry_patch={b64u(pki.kid("orchestrator")): [b64u(pki.der("adam")), b64u(pki.inter_der("adam"))]})

    # ---- the device path
    def dev_neg(id, desc, reason, ctx=None, mutate=None, **kw):
        e, t, r = device(pki, **kw)
        h = H(None, e, t)
        if mutate: h = mutate(h)
        add(id, desc, h, r, ctx or ctx0(), deny(reason))
    dev_neg("DN1", "A bit of the envelope's signature flipped.", "bad_signature", mutate=lambda h: {**h, "Prompt-User-Signature": flip(h["Prompt-User-Signature"])})
    dev_neg("DN2", "The envelope is signed for the API origin: the device path wants the gateway.", "bad_signature", env_aud=API_AUD)
    dev_neg("DN3", "The envelope is more than 24 hours old.", "expired", env_iat=NOW - 86400 - 1)
    dev_neg("DN4", "The envelope's leaf is another person's: the run's person is Bob.", "not_owner", ctx=ctx0(run_person=BOB))
    dev_neg("DN5", "A turn signature made by the person's prompt key.", "bad_chain", tn_stem="person-ed25519")
    dev_neg("DN6", "A turn leaf nobody registered.", "unknown_key", tn_stem="device-turn-unregistered")
    e, t, r = device(pki)
    add("DN7", "No envelope and no statement: only a turn signature.", H(None, None, t), r, ctx0(), deny("missing"))
    add("DN8", "The envelope's (kid, nonce) was first seen with another run.", H(None, e, t), r, ctx0(seen=[{"kind": "envelope", "id": b64u(pki.kid("person-ed25519")), "nonce": b64u(label_bytes("env-nonce-2", 8)), "run": "run-test-0002"}]), deny("replayed"))

    # ---- the request signature
    def rq_neg(id, desc, reason, ctx=None, headers=None, request=None, **kw):
        m, r = req(kw.pop("stem", "request-ed25519"), kw.pop("nonce", label_bytes("rq-n", 8)), **kw)
        add(id, desc, headers if headers is not None else H(rq=m), request if request is not None else r, ctx or ctx0(), deny(reason))
    rq_neg("Q3", "The body changed.", "bad_signature", request={"method": "PUT", "path": "/api/threads/7", "query": "a=1", "body": '{"x":2}'})
    rq_neg("Q4", "Another path.", "bad_signature", request={"method": "PUT", "path": "/api/threads/8", "query": "a=1", "body": '{"x":1}'})
    rq_neg("Q5", "No query where the signature covers one.", "bad_signature", request={"method": "PUT", "path": "/api/threads/7", "query": None, "body": '{"x":1}'})
    rq_neg("Q6", "Another method.", "bad_signature", request={"method": "POST", "path": "/api/threads/7", "query": "a=1", "body": '{"x":1}'})
    rq_neg("Q7", "Signed for the gateway's audience.", "bad_signature", aud=GATEWAY_AUD)
    rq_neg("Q8", "A request signature 301 seconds old.", "expired", iat=NOW - 301)
    rq_neg("Q9", "The request key of another person: the call is Bob's.", "not_owner", ctx=ctx0(run_person=BOB))
    rq_neg("Q10", "A prompt key used as a request key.", "bad_chain", stem="person-ed25519")
    rq_neg("Q11", "A leaf with two purposes in its SANs.", "bad_chain", stem="request-two-uses")
    rq_neg("Q12", "A leaf in the grammar before the purpose moved into the SAN.", "bad_chain", stem="request-old-san")
    m, r = req("request-ed25519", label_bytes("rq-r", 8))
    add("Q13", "The (kid, nonce) of this request signature was seen.", H(rq=m), r, ctx0(seen=[{"kind": "request", "id": b64u(pki.kid("request-ed25519")), "nonce": b64u(label_bytes("rq-r", 8)), "run": ""}]), deny("replayed"))
    m, r = req("request-ed25519", label_bytes("rq-a", 8), alg=-9)
    add("Q14", "Algorithm substitution: signed under the AAD of ES256 with an Ed25519 key.", H(rq=m), r, ctx0(), deny("bad_signature"))
    m, r = req("request-p256", label_bytes("rq-b", 8), alg=-19)
    add("Q15", "Algorithm substitution the other way: signed under the AAD of Ed25519 with a P-256 key.", H(rq=m), r, ctx0(), deny("bad_signature"))

    # ---- the COSE structure
    kid = pki.kid("request-ed25519"); nonce = label_bytes("rq-s", 8)
    rr = {"method": "PUT", "path": "/api/threads/7", "query": "a=1", "body": '{"x":1}'}
    good_aad = aad("request", -19, request_ctx(API_AUD, "PUT", "/api/threads/7", "a=1", '{"x":1}'))
    def raw(prot, aad_bytes=good_aad, payload=None, unprotected=None, sig_len=64, tag=False, array_override=None):
        tbs = enc(["Signature1", prot, aad_bytes, b"" if payload is None else payload])
        sig = pki.sign("request-ed25519", tbs)
        body = enc([prot, unprotected if unprotected is not None else {}, payload, sig])
        return (b"\xd2" + body) if tag else body
    def s_neg(id, desc, reason, m):
        add(id, desc, H(rq=m), rr, ctx0(), deny(reason))
    s_neg("S1", "An explicit `alg` in the protected header, even the right one.", "malformed", raw(enc({1: -19, 4: kid, 15: {6: NOW - 3, 7: nonce}})))
    s_neg("S2", "An explicit deprecated `alg`, EdDSA -8.", "malformed", raw(enc({1: -8, 4: kid, 15: {6: NOW - 3, 7: nonce}})))
    s_neg("S3", "A payload where the request signature is detached.", "malformed", raw(protected(kid, NOW - 3, nonce), payload=b"x"))
    s_neg("S4", "A `kid` in the unprotected header.", "malformed", raw(protected(kid, NOW - 3, nonce), unprotected={4: b"smuggled"}))
    s_neg("S5", "A CBOR tag 18 in front of the message.", "malformed", raw(protected(kid, NOW - 3, nonce), tag=True))
    s_neg("S6", "An extra member in the protected header (a content type).", "malformed", raw(enc({3: "x", 4: kid, 15: {6: NOW - 3, 7: nonce}})))
    s_neg("S7", "A `kid` of 7 bytes.", "malformed", raw(enc({4: kid[:7], 15: {6: NOW - 3, 7: nonce}})))
    s_neg("S8", "A nonce of 16 bytes.", "malformed", raw(enc({4: kid, 15: {6: NOW - 3, 7: label_bytes("long", 16)}})))
    s_neg("S9", "The protected header's entries in the other order (not deterministic), signed validly.", "malformed",
          raw(bytes.fromhex("a2") + bytes.fromhex("0f") + enc({6: NOW - 3, 7: nonce}) + bytes.fromhex("04") + enc(kid)))
    long_iat = enc({4: kid, 15: {6: NOW - 3, 7: nonce}}).replace(b"\x1a" + (NOW - 3).to_bytes(4, "big"), b"\x1b" + (NOW - 3).to_bytes(8, "big"))
    s_neg("S10", "`iat` written as an eight-byte integer (not the shortest form), signed validly.", "malformed", raw(long_iat))
    s_neg("S11", "The signature is 63 bytes.", "malformed", enc([protected(kid, NOW - 3, nonce), {}, None, b"\x00" * 63]))
    m = bytearray(raw(protected(kid, NOW - 3, nonce)))
    m[m.index(0x1a) + 4] ^= 1  # a bit of `iat`, signature kept
    s_neg("S12", "A tampered protected header: `iat` changed by one second, the signature kept.", "bad_signature", bytes(m))
    s_neg("S13", "A message with trailing bytes.", "malformed", raw(protected(kid, NOW - 3, nonce)) + b"\x00")
    s_neg("S14", "Signed under the use of a turn signature (the use is in the AAD).", "bad_signature",
          raw(protected(kid, NOW - 3, nonce), aad_bytes=aad("turn", -19, request_ctx(API_AUD, "PUT", "/api/threads/7", "a=1", '{"x":1}'))))
    return C


def kid_vectors(pki: Pki):
    """Two byte strings that collide on a 2-byte `kid`, found by search; the real PKI has no collision at 8 bytes."""
    seen = {}
    for i in range(1 << 20):
        d = i.to_bytes(4, "big")
        k = sha(d)[:2]
        if k in seen:
            a, b = seen[k], d
            break
        seen[k] = d
    real = {s: pki.kid(s).hex() for s in LEAVES}
    assert len(set(real.values())) == len(real)
    return {"test_only": True, "description": "A registry refuses a second, different leaf whose kid (the first KID_LEN bytes of the SHA-256 of its DER) is already registered. At 2 bytes these two byte strings collide; at 8 no leaf of the test PKI does.",
            "kid_len_test": 2, "collision": {"first": a.hex(), "second": b.hex(), "kid": k.hex()}, "kid_len": 8, "kids": real}


def assertion_vectors(pki: Pki):
    idp = load_key("idp-assertion")
    kid = bytes([0x1D, 0x70, 0x01])
    def cwt(claims, kid=kid, key=idp, tamper=False):
        prot = enc({4: kid})
        tbs = enc(["Signature1", prot, b"", enc(claims)])
        sig = key.sign(tbs)
        m = enc([prot, {}, enc(claims), sig])
        return m[:-1] + bytes([m[-1] ^ 1]) if tamper else m
    ok = {2: ALICE, 4: NOW + 365 * DAY, 6: NOW - 10, "device": "dev-test-req-ed", "roles": ["user"]}
    ctx = {"now": NOW, "cert_sub": ALICE, "cert_device": "dev-test-req-ed"}
    pub = idp.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    cases = [
        ("A1", "An honest role assertion.", cwt(ok), ctx, allow()),
        ("A2", "Expired.", cwt(ok), {**ctx, "now": NOW + 366 * DAY}, deny("expired")),
        ("A3", "For another device than the certificate's.", cwt(ok), {**ctx, "cert_device": "dev-other"}, deny("mismatch")),
        ("A4", "For another person than the certificate's.", cwt(ok), {**ctx, "cert_sub": BOB}, deny("not_owner")),
        ("A5", "A signature bit flipped.", cwt(ok, tamper=True), ctx, deny("bad_signature")),
        ("A6", "A `kid` another-idp does not publish.", cwt(ok, kid=bytes([9, 9])), ctx, deny("unknown_key")),
        ("A7", "A role that does not exist.", cwt({**ok, "roles": ["admin"]}), ctx, deny("malformed")),
    ]
    return {"test_only": True, "idp_kid": kid.hex(), "idp_public_key": pub.hex(), "cases": [{"id": i, "description": d, "message": b64u(m), "context": c, "expect": e} for i, d, m, c, e in cases]}


def record_vectors(pki: Pki):
    """The certificate cache's sealed records: another-idp signs "cert-cache/1" || kid || record."""
    idp = load_key("idp-assertion")
    out = []
    for stem, (serial, issuer, purpose, holder, (nb, na), _) in LEAVES.items():
        if stem.endswith("unregistered") or holder[0] == "old": continue
        c = pki.certs[stem]
        pub = c.public_key()
        raw = pub.public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw) if isinstance(pub, ed25519.Ed25519PublicKey) else pub.public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)
        sub, kind, dev = (holder[1], holder[2], holder[3]) if holder[0] == "person" else (holder[1], "", "")
        rec = enc([isinstance(pub, ed25519.Ed25519PublicKey), raw, sub, dev, kind, {"prompt": 1, "turn": 2, "request": 3, "statement": 4, "git": 5}[purpose], 1 if issuer == "workload" else 2, int(nb.timestamp()), int(na.timestamp())])
        kid = pki.kid(stem)
        seal = enc([rec, idp.sign(b"cert-cache/1" + kid + rec)])
        out.append({"stem": stem, "kid": kid.hex(), "sealed": b64u(seal)})
    return {"test_only": True, "description": "The record another-idp writes to Redis under cert:<kid> at issuance, sealed with its key.", "records": out}

# ---- streams ------------------------------------------------------------------------------------------


def stream_vectors(pki: Pki):
    key = "request-ed25519"
    kid = pki.kid(key)
    def header_item(sid, nonce, kind, chunk, total=None, root=None, mode="sig"):
        payload = {4: NOW + 600, 7: nonce, -1: 1, -2: sid, -3: -19, -4: chunk, -5: -16, -6: "application/octet-stream", -7: kind, -8: "PUT", -9: "/upload/golden", -10: "req-golden", -12: mode}
        if total is not None: payload[-11] = total
        if root is not None: payload[-13] = root
        prot = enc({1: -19, 4: kid, CHUNK_HASH_LABEL: -16})
        pay = enc(payload)
        sig = pki.sign(key, enc(["Signature1", prot, b"", pay]))
        return enc([prot, {}, pay, sig])
    def chunks(item, sid, parts, kind):
        hh = sha(item); prev = hh; out = []; total = 0
        for i, (data, fin) in enumerate(parts):
            total += len(data)
            p = sid + i.to_bytes(8, "big") + bytes([1 if fin else 0]) + prev + sha(data) + (total.to_bytes(8, "big") if fin else b"")
            sig = pki.sign(key, enc([CHUNK_CONTEXT, hh, b"", p]))
            prev = sha(sig)
            out.append(enc([i, fin, data, sig]))
        return out
    body = bytes((i * 3 + 1) & 255 for i in range(70))
    sid, nonce = bytes([1] * 16), bytes([2] * 16)
    item = header_item(sid, nonce, "bytes", 32)
    parts = [(body[:32], False), (body[32:64], False), (body[64:], True)]
    cs = chunks(item, sid, parts, "bytes")
    honest = item + b"".join(cs)
    sid2, nonce2 = bytes([3] * 16), bytes([4] * 16)
    item2 = header_item(sid2, nonce2, "bytes", 32)
    empty = item2 + chunks(item2, sid2, [(b"", True)], "bytes")[0]
    sid3, nonce3 = bytes([5] * 16), bytes([6] * 16)
    item3 = header_item(sid3, nonce3, "events", 64)
    evs = [b'{"seq":0}', b'{"seq":1}', b'{"seq":2}']
    ev = item3 + b"".join(chunks(item3, sid3, [(e, False) for e in evs] + [(b"", True)], "events"))
    # a single request in one signature
    sid4, nonce4 = bytes([7] * 16), bytes([8] * 16)
    jb = b'{"model":"test-model","content":"hello"}'
    item4 = header_item(sid4, nonce4, "bytes", 1 << 20, total=len(jb), root=sha(jb), mode="single")
    single = item4 + enc([0, True, jb, b""])
    # negatives are cuts and swaps of the honest stream
    neg = {
        "no_final_item": b"".join([item] + cs[:-1]),
        "cut_mid_chunk": honest[:-30],
        "cut_mid_header": item[:-5],
        "reordered": item + cs[1] + cs[0] + cs[2],
        "duplicated": item + cs[0] + cs[0] + cs[1] + cs[2],
        "missing_chunk": item + cs[0] + cs[2],
        "bytes_after_final": honest + b"\x00",
        "changed_data": item + cs[0] + cs[1][:-70] + bytes([cs[1][-70] ^ 1]) + cs[1][-69:] + cs[2],
    }
    other_item = header_item(bytes([9] * 16), bytes([10] * 16), "bytes", 32)
    other_cs = chunks(other_item, bytes([9] * 16), parts, "bytes")
    neg["chunk_of_another_stream"] = item + cs[0] + other_cs[1] + cs[2]
    # the header item travels twice, in `Stream-Header` and as the first item of the body: the two must be byte-identical
    neg["header_copy_differs"] = other_item + b"".join(other_cs)
    expect = {"no_final_item": "truncated", "cut_mid_chunk": "truncated", "cut_mid_header": "truncated", "reordered": "out_of_order", "duplicated": "out_of_order",
              "missing_chunk": "out_of_order", "bytes_after_final": "malformed", "changed_data": "bad_signature", "chunk_of_another_stream": "bad_signature", "header_copy_differs": "mismatch"}
    return {"test_only": True, "description": "Signed streams (application/vnd.another.cose-stream+cbor-seq) built from fixed inputs. `honest` has a body of 70 bytes in chunks of 32. Verify with the media type's parameters and the request PUT /upload/golden.",
            "key": key, "kid": kid.hex(), "now": NOW,
            "honest": {"media_type": "application/vnd.another.cose-stream+cbor-seq; v=1; chunk=32; alg=-19; kind=bytes; mode=sig", "stream": b64u(honest), "body": b64u(body)},
            "empty": {"media_type": "application/vnd.another.cose-stream+cbor-seq; v=1; chunk=32; alg=-19; kind=bytes; mode=sig", "stream": b64u(empty), "body": ""},
            "events": {"media_type": "application/vnd.another.cose-stream+cbor-seq; v=1; chunk=64; alg=-19; kind=events; mode=sig", "stream": b64u(ev), "events": [e.decode() for e in evs]},
            "single": {"media_type": "application/vnd.another.cose-stream+cbor-seq; v=1; chunk=1048576; alg=-19; kind=bytes; mode=single", "stream": b64u(single), "body": b64u(jb)},
            "stream_headers": {"honest": b64u(item), "empty": b64u(item2), "events": b64u(item3), "single": b64u(item4)},
            "negatives": [{"id": k, "stream": b64u(v), "stream_header": b64u(item), "expect": expect[k]} for k, v in neg.items()]}

# ---- output --------------------------------------------------------------------------------------------


def write(out: pathlib.Path):
    pki = Pki()
    (out / "chain").mkdir(parents=True, exist_ok=True)
    if out != HERE:
        for n in ("root.test-only.crt.pem", "workload-intermediate.test-only.crt.pem", "devices-intermediate.test-only.crt.pem",
                  "workload-intermediate.test-only.crl.pem", "devices-intermediate.test-only.crl.pem"):
            shutil.copy(HERE / "chain" / n, out / "chain")
    for stem in LEAVES:
        (out / "chain" / f"{stem}.test-only.crt.pem").write_bytes(pki.certs[stem].public_bytes(serialization.Encoding.PEM))
    if out != HERE:
        shutil.copytree(HERE / "keys", out / "keys", dirs_exist_ok=True)
    registry = [{"kid": pki.kid(s).hex(), "stem": s, "chain": [b64u(pki.der(s)), b64u(pki.inter_der(s))]} for s in LEAVES if not s.endswith("unregistered")]
    calls = {"test_only": True,
             "description": "Each case is the headers of one call (base64url COSE_Sign1 messages), the request they cover, what the verifier knows besides (context) and the answer. The reason is for the log, never the response. A case with Prompt-Statement is the cloud path, one with only Prompt-User-Signature the device path, one with only Request-Signature an ordinary call (the context's run_person is its owner).",
             "config": {"gateway_aud": GATEWAY_AUD, "api_aud": API_AUD, "orchestrator_identity": ORCH, "signing_clients": SIGNING_CLIENTS,
                        "statement_skew_s": 60, "statement_lifetime_s": 86400, "envelope_window_s": {"before": 300, "after": 60}, "device_envelope_lifetime_s": 86400,
                        "turn_window_s": {"before": 300, "after": 60}, "crl_max_age_s": 7200, "kid_len": 8, "nonce_len": 8, "use": USE, "profile": 1},
             "key_registry": registry, "cases": build_cases(pki)}
    for name, obj in (("calls.json", calls), ("streams.json", stream_vectors(pki)), ("assertions.json", assertion_vectors(pki)), ("records.json", record_vectors(pki)), ("kids.json", kid_vectors(pki)), ("envelope-p.json", p_vectors())):
        (out / name).write_text(json.dumps(obj, indent=1) + "\n")


def sizes():
    pki = Pki()
    st, env, tn, rq = cloud(pki)
    for name, m in (("Prompt-Statement", st), ("Prompt-User-Signature", env), ("Turn-Signature", tn)):
        print(f"{name:<24} {len(m):>4} bytes, {len(name) + 2 + len(b64u(m)) + 2:>4} as a header line")
    m, _ = (lambda r: (msg(pki, "request-ed25519", "request", NOW - 3, label_bytes("a", 8), request_ctx(API_AUD, "PUT", "/x", None, ""), None), r))(0)
    print(f"{'Request-Signature':<24} {len(m):>4} bytes, {len('Request-Signature') + 2 + len(b64u(m)) + 2:>4} as a header line")


if __name__ == "__main__":
    if "--sizes" in sys.argv:
        sizes()
    elif "--check" in sys.argv:
        with tempfile.TemporaryDirectory() as t:
            tmp = pathlib.Path(t)
            write(tmp)
            drift = []
            for p in sorted(tmp.rglob("*")):
                if p.is_file():
                    q = HERE / p.relative_to(tmp)
                    if not q.exists() or not filecmp.cmp(p, q, shallow=False): drift.append(str(p.relative_to(tmp)))
            for q in sorted(HERE.rglob("*")):
                rel = q.relative_to(HERE)
                if q.is_file() and q.name not in ("generate.py", "README.md", "explain.py", "EXAMPLES.md") and not (tmp / rel).exists(): drift.append(f"{rel} (no longer written)")
            if drift:
                print("drift:", *drift, sep="\n  ")
                sys.exit(1)
            print("the vectors are current")
    else:
        write(HERE)
        print("wrote", HERE)
