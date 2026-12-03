#!/usr/bin/env python3
"""Prints the worked examples of ADR-0034 from the test vectors: CBOR diagnostic notation (RFC 8949 section 8), annotated hex
and the bytes that are signed, for one message of each kind.

It READS the vectors (`calls.json`, `streams.json`, `assertions.json`, `records.json`) and never writes them. It does not
import `generate.py`, so the vectors cannot change by running it. Every example is verified against the public key of its
leaf as it prints, so a wrong rebuild of `external_aad` shows as `signature: INVALID`.

    python3 explain.py list                     the examples
    python3 explain.py show statement           one example in full (diagnostic, annotated hex, what is signed)
    python3 explain.py show statement --compact the short form that ADR-0034 quotes (long byte strings elided)
    python3 explain.py write                    writes EXAMPLES.md
    python3 explain.py check                    EXAMPLES.md is current, and ADR-0034 quotes the compact forms as they are

Needs only the Python `cryptography` package, as `generate.py` does. TEST ONLY: every key here is a public test key.
"""
from __future__ import annotations

import argparse
import base64
import datetime
import hashlib
import json
import pathlib
import sys

from cryptography import x509
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec, ed25519
from cryptography.hazmat.primitives.asymmetric.utils import encode_dss_signature

HERE = pathlib.Path(__file__).resolve().parent
ADR = HERE.parent.parent / "0034-prompt-signatures-the-device-path-and-the-turn-signature.md"
EXAMPLES = HERE / "EXAMPLES.md"
CHUNK_CONTEXT = "AnotherStreamChunk/1"

# ---- a strict CBOR decoder that remembers where every item sits ---------------------------------------


class N:
    """One decoded item. `start..hdr_end` is its head, `hdr_end..end` its content (for a string) or its children."""

    def __init__(self, kind, val, start, hdr_end, end, kids=None):
        self.kind, self.val, self.start, self.hdr_end, self.end, self.kids = kind, val, start, hdr_end, end, kids or []
        self.raw = b""
        self.inner = None  # the decoded content of a byte string that holds CBOR


def parse(buf: bytes, off: int = 0) -> N:
    ib = buf[off]
    major, info = ib >> 5, ib & 31
    p = off + 1
    if info < 24:
        arg = info
    elif info in (24, 25, 26, 27):
        n = 1 << (info - 24)
        arg = int.from_bytes(buf[p:p + n], "big")
        p += n
    else:
        raise ValueError("indefinite length or reserved: not in the profile")
    if major == 0: node = N("uint", arg, off, p, p)
    elif major == 1: node = N("nint", -1 - arg, off, p, p)
    elif major == 2: node = N("bstr", bytes(buf[p:p + arg]), off, p, p + arg)
    elif major == 3: node = N("tstr", buf[p:p + arg].decode(), off, p, p + arg)
    elif major == 4:
        kids, q = [], p
        for _ in range(arg):
            k = parse(buf, q)
            kids.append(k)
            q = k.end
        node = N("arr", arg, off, p, q, kids)
    elif major == 5:
        kids, q = [], p
        for _ in range(arg):
            k = parse(buf, q)
            v = parse(buf, k.end)
            kids.append((k, v))
            q = v.end
        node = N("map", arg, off, p, q, kids)
    elif major == 7 and info in (20, 21, 22):
        node = N("simple", {20: False, 21: True, 22: None}[info], off, p, p)
    else:
        raise ValueError("a tag, float or simple value: not in the profile")
    node.raw = bytes(buf[off:node.end])
    return node


def parse_all(buf: bytes) -> list[N]:
    """A CBOR sequence (RFC 8742)."""
    out, off = [], 0
    while off < len(buf):
        n = parse(buf, off)
        out.append(n)
        off = n.end
    return out


def val(n: N):
    if n.kind in ("uint", "nint", "bstr", "tstr", "simple"): return n.val
    if n.kind == "arr": return [val(k) for k in n.kids]
    return {val(k): val(v) for k, v in n.kids}


def b64u(b: bytes) -> str: return base64.urlsafe_b64encode(b).rstrip(b"=").decode()
def unb64(s: str) -> bytes: return base64.urlsafe_b64decode(s + "=" * (-len(s) % 4))
def sha(b: bytes) -> bytes: return hashlib.sha256(b).digest()


# The encoder is the generator's (deterministic CBOR, RFC 8949 4.2.1); it is repeated here so that this file never imports it.
def _head(major: int, n: int) -> bytes:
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
    if isinstance(v, int): return _head(0, v) if v >= 0 else _head(1, -1 - v)
    if isinstance(v, (bytes, bytearray)): return _head(2, len(v)) + bytes(v)
    if isinstance(v, str):
        b = v.encode()
        return _head(3, len(b)) + b
    if isinstance(v, (list, tuple)): return _head(4, len(v)) + b"".join(enc(x) for x in v)
    if isinstance(v, dict):
        items = sorted((enc(k), enc(x)) for k, x in v.items())
        return _head(5, len(items)) + b"".join(k + x for k, x in items)
    raise TypeError(type(v))


# ---- annotations: what each path of a message means ---------------------------------------------------

Path = tuple


def when(ts: int) -> str:
    return datetime.datetime.fromtimestamp(ts, datetime.timezone.utc).strftime("%Y-%m-%d %H:%M:%SZ")


class Spec:
    """Per message kind: a label per path, the byte strings that hold CBOR, and the names of map keys."""

    def __init__(self, labels=None, embed=(), keys=None):
        self.labels, self.embed, self.keys = labels or {}, set(embed), keys or {}


SIGN1_LABELS = {
    (): "COSE_Sign1, untagged: [protected, unprotected, payload, signature]",
    ("0",): "protected header: a bstr that holds a map, signed",
    ("1",): "unprotected header: always empty",
    ("3",): "signature: 64 bytes",
}
PROT_KEYS = {("0",): {1: "alg (-19 is Ed25519), stated here, not in external_aad", 4: "kid: first 8 bytes of the SHA-256 of the leaf's DER", 15: "CWT Claims, RFC 9597", -70000: "chunk hash algorithm (-16 is SHA-256)"},
             ("0", "15"): {6: "iat", 7: "nonce: 8 bytes"}}


def sign1_spec(payload_label, payload_embed=False, payload_labels=None, keys=None, prot_keys=None):
    labels = dict(SIGN1_LABELS)
    labels[("2",)] = payload_label
    labels.update(payload_labels or {})
    embed = {("0",)} | ({("2",)} if payload_embed else set())
    return Spec(labels, embed, {**PROT_KEYS, **(keys or {}), **(prot_keys or {})})


STATEMENT_FIELDS = ["context id", "message id", "agent", "thread", "SHA-256 of the content", "SHA-256 of the envelope's exact bytes, or null", "src"]
STREAM_KEYS = {("2",): {4: "exp", 7: "nonce", -1: "version", -2: "stream id", -3: "alg", -4: "chunk size", -5: "hash algorithm", -6: "content type",
                        -7: "kind", -8: "method", -9: "path", -10: "request id", -11: "total length", -12: "mode", -13: "body digest"}}
ASSERT_KEYS = {("2",): {2: "sub", 4: "exp", 6: "iat"}, ("0",): {4: "kid: another-idp's signing key"}}


def spec_for(example: str) -> Spec:
    if example == "statement":
        pl = {("2",): "payload, attached: an array of 7 that holds the chat request's facts"}
        pl |= {("2", str(i)): f for i, f in enumerate(STATEMENT_FIELDS)}
        return sign1_spec("payload, attached: a bstr that holds an array of 7", True, pl)
    if example.startswith("envelope"):
        return sign1_spec("payload, attached: p, 32 bytes, the SHA-256 of the five chat values")
    if example.startswith(("turn", "request")):
        return sign1_spec("payload: nil, detached (the binding is in external_aad)")
    if example == "assertion":
        return sign1_spec("payload, attached: a bstr that holds a CWT claims map (RFC 8392)", True, None, ASSERT_KEYS)
    if example == "stream-header":
        return Spec({**SIGN1_LABELS, ("2",): "payload, attached: a bstr that holds the stream's parameters"},
                    {("0",), ("2",)}, {**PROT_KEYS, **STREAM_KEYS})
    raise KeyError(example)


# ---- printing: diagnostic notation --------------------------------------------------------------------


def hx(b: bytes, elide: bool) -> str:
    if elide and len(b) > 12: return f"h'{b[:4].hex()}…{b[-2:].hex()}'"
    return f"h'{b.hex()}'"


def diag(n: N, spec: Spec, path: Path = (), ind: int = 0, elide: bool = False, note: dict | None = None) -> str:
    pad, pad2 = "  " * ind, "  " * (ind + 1)
    lab = lambda p: (f"/ {spec.labels[p]} / " if p in spec.labels else "")
    if n.kind in ("uint", "nint"):
        extra = f" / {when(n.val)} /" if (path and path[-1] == "6" and spec_is_iat(spec, path)) else ""
        return f"{n.val}{extra}"
    if n.kind == "simple": return {True: "true", False: "false", None: "null"}[n.val]
    if n.kind == "tstr": return json.dumps(n.val, ensure_ascii=False)
    if n.kind == "bstr":
        if path in spec.embed:
            inner = parse(n.val)
            return "<< " + diag(inner, spec, path, ind, elide) + " >>"
        return hx(n.val, elide) + (f" / {len(n.val)} bytes /" if elide and len(n.val) > 12 else "")
    if n.kind == "arr":
        if not n.kids: return "[]"
        rows = [f"{pad2}{lab(path + (str(i),))}{diag(k, spec, path + (str(i),), ind + 1, elide)}" for i, k in enumerate(n.kids)]
        return "[\n" + ",\n".join(rows) + f"\n{pad}]"
    if not n.kids: return "{}"
    names = spec.keys.get(path, {})
    rows = []
    for k, v in n.kids:
        kv, p = k.val, path + (str(k.val),)
        name = f"/ {names[kv]} / " if kv in names else ""
        rows.append(f"{pad2}{name}{json.dumps(kv) if k.kind == 'tstr' else kv}: {lab(p)}{diag(v, spec, p, ind + 1, elide)}")
    return "{\n" + ",\n".join(rows) + f"\n{pad}}}"


def spec_is_iat(spec: Spec, path: Path) -> bool:
    return path[:2] == ("0", "15") or (len(path) == 2 and path[0] == "2" and path[1] == "6" and ("2",) in spec.keys and spec.keys[("2",)].get(6) == "iat")


# ---- printing: annotated hex --------------------------------------------------------------------------


def hexrows(n: N, spec: Spec, path: Path = (), depth: int = 0, key_name: str | None = None) -> list[tuple[int, bytes, str]]:
    """Rows of (depth, bytes, comment), in the order of the bytes."""
    rows: list[tuple[int, bytes, str]] = []
    label = key_name or spec.labels.get(path, "")
    if n.kind in ("uint", "nint", "simple"):
        what = {"uint": "unsigned integer", "nint": "negative integer", "simple": "simple value"}[n.kind]
        extra = f" = {when(n.val)}" if (n.kind == "uint" and path[-1:] == ("6",) and spec_is_iat(spec, path)) else ""
        rows.append((depth, n.raw, (label or f"{what} {n.val}") + extra if not label else f"{label}: {n.val}{extra}"))
    elif n.kind == "tstr":
        rows.append((depth, n.raw, f"{label + ': ' if label else ''}text {json.dumps(n.val)}"))
    elif n.kind == "bstr":
        if path in spec.embed:
            rows.append((depth, n.raw[:n.hdr_end - n.start], f"{label or 'bstr'} ({len(n.val)} bytes), holds CBOR"))
            rows += hexrows(parse(n.val), spec, path, depth + 1, None)
        else:
            rows.append((depth, n.raw, f"{label or 'bstr'} ({len(n.val)} bytes)" if label else f"bstr of {len(n.val)} bytes"))
    elif n.kind == "arr":
        rows.append((depth, n.raw[:n.hdr_end - n.start], f"{label} (array of {n.val})" if label else f"array of {n.val}"))
        for i, k in enumerate(n.kids): rows += hexrows(k, spec, path + (str(i),), depth + 1)
    else:
        rows.append((depth, n.raw[:n.hdr_end - n.start], f"{label} (map of {n.val})" if label else f"map of {n.val}"))
        names = spec.keys.get(path, {})
        for k, v in n.kids:
            nm = names.get(k.val)
            rows.append((depth + 1, k.raw, f"key {k.val}" + (f": {nm}" if nm else "")))
            rows += hexrows(v, spec, path + (str(k.val),), depth + 2)
    return rows


def hexblock(rows, width: int = 16) -> str:
    out = []
    for depth, b, comment in rows:
        chunks = [b[i:i + width] for i in range(0, len(b), width)] or [b""]
        for j, c in enumerate(chunks):
            left = "  " * depth + " ".join(f"{x:02x}" for x in c)
            out.append(f"{left:<66} {comment if j == 0 else ''}".rstrip())
    return "\n".join(out)


# ---- the vectors --------------------------------------------------------------------------------------


def load(name): return json.loads((HERE / name).read_text())


class Vectors:
    def __init__(self):
        self.calls, self.streams, self.assertions, self.records = load("calls.json"), load("streams.json"), load("assertions.json"), load("records.json")
        self.cfg = self.calls["config"]
        self.reg = {r["kid"]: r for r in self.calls["key_registry"]}
        self.case = {c["id"]: c for c in self.calls["cases"]}

    def leaf(self, kid_hex: str):
        r = self.reg[kid_hex]
        return x509.load_der_x509_certificate(unb64(r["chain"][0])), r["stem"]


def verify(pub, alg: int, sig: bytes, tbs: bytes) -> bool:
    try:
        if alg == -19:
            pub.verify(sig, tbs)
        else:
            pub.verify(encode_dss_signature(int.from_bytes(sig[:32], "big"), int.from_bytes(sig[32:], "big")), tbs, ec.ECDSA(hashes.SHA256()))
        return True
    except Exception:
        return False


def alg_of(pub) -> int: return -19 if isinstance(pub, ed25519.Ed25519PublicKey) else -9


# ---- one example --------------------------------------------------------------------------------------


class Example:
    def __init__(self, name, title, case, where, header, why, wire, spec, aad_ctx, aad_notes, tbs, sig_ok, key_stem, alg, extra=None):
        self.__dict__.update(locals())


def sign1(raw: bytes):
    n = parse(raw)
    prot, _, payload, sig = n.kids
    return n, prot.val, payload.val, sig.val


def message_example(V: Vectors, name: str, case_id: str, header: str, title: str, why: str) -> Example:
    c = V.case[case_id]
    raw = unb64(c["headers"][header])
    n, prot, payload, sig = sign1(raw)
    p = val(parse(prot))
    kid = p[4].hex()
    cert, stem = V.leaf(kid)
    pub = cert.public_key()
    alg = alg_of(pub)
    req, cfg, ctx = c["request"], V.cfg, c["context"]
    body_hash = sha(req["body"].encode())
    cloud = "Prompt-Statement" in c["headers"]
    if name == "statement":
        ctxl, notes = [1, 1, alg, cfg["gateway_aud"], ctx["run_person"], ctx["azp"]], ["version of the profile", "use 1: statement", "alg: the key's, never sent", "audience: the model gateway", "the run's person", "the token's client"]
    elif name.startswith("envelope"):
        ctxl, notes = [1, 2, alg, cfg["api_aud"] if cloud else cfg["gateway_aud"]], ["version of the profile", "use 2: prompt envelope", "alg: the key's, never sent", "audience: the API origin" if cloud else "audience: the model gateway"]
    elif name.startswith("turn"):
        pj = val(parse(unb64(c["headers"]["Prompt-Statement"] if cloud else c["headers"]["Prompt-User-Signature"])))
        nonce = val(parse(pj[0]))[15][7]
        ctxl = [1, 3, alg, ctx["run_id"], req["method"], req["path"], req["query"], body_hash, nonce]
        notes = ["version of the profile", "use 3: turn", "alg: the key's, never sent", "the run (X-Run-Id)", "method", "path", "query, or null", "SHA-256 of the body", "the prompt's nonce (statement's or envelope's)"]
    else:
        ctxl = [1, 4, alg, cfg["api_aud"], req["method"], req["path"], req["query"], body_hash]
        notes = ["version of the profile", "use 4: request", "alg: the key's, never sent", "audience: the API origin", "method", "path", "query, or null", "SHA-256 of the body"]
    aad = enc(ctxl)
    tbs = enc(["Signature1", prot, aad, payload if payload is not None else b""])
    ok = verify(pub, alg, sig, tbs)
    return Example(name, title, case_id, f"calls.json, case {case_id}, header {header}", header, why, raw, spec_for(name), ctxl, notes, tbs, ok, stem, alg)


def assertion_example(V: Vectors) -> Example:
    c = next(x for x in V.assertions["cases"] if x["id"] == "A1")
    raw = unb64(c["message"])
    n, prot, payload, sig = sign1(raw)
    pub = ed25519.Ed25519PublicKey.from_public_bytes(bytes.fromhex(V.assertions["idp_public_key"]))
    tbs = enc(["Signature1", prot, b"", payload])
    return Example("assertion", "Role assertion", "A1", "assertions.json, case A1", "(a role assertion; no header named)", "", raw, spec_for("assertion"), [], [], tbs,
                   verify(pub, -19, sig, tbs), "idp-assertion", -19)


def stream_examples(V: Vectors) -> dict:
    s = V.streams
    pub = V.leaf(s["kid"])[0].public_key()
    stream = unb64(s["honest"]["stream"])
    items = parse_all(stream)
    head = items[0]
    _, prot, payload, sig = sign1(head.raw)
    htbs = enc(["Signature1", prot, b"", payload])
    hh = sha(head.raw)
    out = {"stream-header": Example("stream-header", "Stream header item", "honest", "streams.json, stream `honest`", "Stream-Header", "", head.raw, spec_for("stream-header"), [], [], htbs,
                                    verify(pub, -19, sig, htbs), V.leaf(s["kid"])[1], -19, {"media": s["honest"]["media_type"]})}
    sid = val(parse(payload))[-2]
    prev, total = hh, 0
    for i, it in enumerate(items[1:]):
        idx, fin, data, csig = val(it)
        total += len(data)
        pl = sid + idx.to_bytes(8, "big") + bytes([1 if fin else 0]) + prev + sha(data) + (total.to_bytes(8, "big") if fin else b"")
        tbs = enc([CHUNK_CONTEXT, hh, b"", pl])
        ok = verify(pub, -19, csig, tbs)
        key = "stream-chunk" if i == 0 else ("stream-final" if fin else None)
        if key:
            sp = Spec({(): "chunk: [idx, final, data, sig]", ("0",): "idx: 0, 1, 2 …", ("1",): "final: true on the last chunk only", ("2",): "data: the body's bytes", ("3",): "sig: 64 bytes"})
            out[key] = Example(key, "A chunk item" if key == "stream-chunk" else "The final chunk item", "honest", f"streams.json, stream `honest`, item {i + 1}", "", "", it.raw, sp, [], [], tbs, ok,
                               V.leaf(s["kid"])[1], -19, {"payload": pl, "sid": sid, "idx": idx, "fin": fin, "prev": prev, "data": data, "total": total})
        prev = sha(csig)
    sg = unb64(s["single"]["stream"])
    sitems = parse_all(sg)
    _, sprot, spay, ssig = sign1(sitems[0].raw)
    stbs = enc(["Signature1", sprot, b"", spay])
    sp = Spec({**SIGN1_LABELS, ("2",): "payload, attached: the stream's parameters"}, {("0",), ("2",)}, {**PROT_KEYS, **STREAM_KEYS})
    out["stream-single"] = Example("stream-single", "A single request in one signature", "single", "streams.json, stream `single`", "Stream-Header", "", sitems[0].raw, sp, [], [], stbs,
                                   verify(pub, -19, ssig, stbs), V.leaf(s["kid"])[1], -19, {"chunk_item": sitems[1], "media": s["single"]["media_type"], "body": unb64(s["single"]["body"])})
    return out


def record_example(V: Vectors) -> Example:
    r = next(x for x in V.records["records"] if x["stem"] == "request-ed25519")
    raw = unb64(r["sealed"])
    n = parse(raw)
    rec, sig = n.kids[0].val, n.kids[1].val
    idp = ed25519.Ed25519PublicKey.from_public_bytes(bytes.fromhex(V.assertions["idp_public_key"]))
    tbs = b"cert-cache/1" + bytes.fromhex(r["kid"]) + rec
    sp = Spec({(): "sealed record: [record, seal]", ("0",): "the record: a bstr that holds an array of 9", ("1",): "seal: another-idp's signature, 64 bytes",
               ("0", "0"): "the key is Ed25519 (true) or P-256 (false)", ("0", "1"): "the public key, raw: 32 bytes for Ed25519", ("0", "2"): "the person",
               ("0", "3"): "the device", ("0", "4"): "the kind", ("0", "5"): "the purpose: 1 prompt, 2 turn, 3 request, 4 statement, 5 git",
               ("0", "6"): "the issuer's class: 1 workload, 2 devices", ("0", "7"): "notBefore, seconds", ("0", "8"): "notAfter, seconds"}, {("0",)})
    return Example("cert-record", "Sealed certificate record", "request-ed25519", "records.json, record `request-ed25519`", "(Redis key cert:<kid>)", "", raw, sp, [], [], tbs,
                   verify(idp, -19, sig, tbs), "idp-assertion", -19, {"kid": r["kid"]})


WHY = {
    "statement": "Attached, because the verifier cannot rebuild it: it holds facts only the chat request has. The verifier rebuilds the audience, the run's person and the client, and puts them into `external_aad`.",
    "envelope-cloud": "Attached, because `p` is a hash of five values only the chat request holds, and the verifier never sees that request. The verifier rebuilds the API origin.",
    "envelope-device": "Attached, for the same reason. The verifier rebuilds the gateway's origin, because on the device path the envelope is presented to the gateway.",
    "turn-cloud": "Detached, because the verifier holds everything it covers. It rebuilds the run, the request and the statement's nonce, so the message carries only a header and a signature.",
    "turn-device": "Detached, as on the cloud. The prompt's nonce is the envelope's, not a statement's.",
    "request": "Detached, because the verifier holds the whole request. It rebuilds the API origin, the method, the path, the query and the body's hash.",
    "request-es256": "The same message under a P-256 key. The algorithm is `-9` in `external_aad`, and the signature is `r || s`, 64 bytes.",
}

CASES = [  # name, case, header, title
    ("statement", "C1", "Prompt-Statement", "Statement"),
    ("envelope-cloud", "C1", "Prompt-User-Signature", "Prompt envelope, cloud path"),
    ("envelope-device", "D1", "Prompt-User-Signature", "Prompt envelope, device path"),
    ("turn-cloud", "C1", "Turn-Signature", "Turn signature, cloud path"),
    ("turn-device", "D1", "Turn-Signature", "Turn signature, device path"),
    ("request", "Q1", "Request-Signature", "Request signature"),
    ("request-es256", "Q2", "Request-Signature", "Request signature under a P-256 key"),
]
ORDER = ["statement", "envelope-cloud", "envelope-device", "turn-cloud", "turn-device", "request", "request-es256", "assertion",
         "stream-header", "stream-chunk", "stream-final", "stream-single", "cert-record"]


def build_all(V: Vectors) -> dict:
    ex = {n: message_example(V, n, c, h, t, WHY[n]) for n, c, h, t in CASES}
    ex["assertion"] = assertion_example(V)
    ex.update(stream_examples(V))
    ex["cert-record"] = record_example(V)
    return ex


# ---- rendering ----------------------------------------------------------------------------------------


def aad_line(e: Example, elide=False) -> str:
    items = [json.dumps(x) if isinstance(x, str) else (hx(x, elide) if isinstance(x, bytes) else ("null" if x is None else str(x))) for x in e.aad_ctx]
    return "[" + ", ".join(items) + "]"


def compact(e: Example) -> str:
    """What ADR-0034 quotes: the message in diagnostic notation, long byte strings elided, and its external_aad."""
    n = parse(e.wire)
    if e.name.startswith("stream-") and e.name != "stream-header" and e.name != "stream-single":
        d = f"[{', '.join(diag(k, e.spec, (str(i),), 0, True) for i, k in enumerate(n.kids))}]"
        return d + f"\n/ signed: [\"{CHUNK_CONTEXT}\", SHA-256 of the header item, h'', p] /"
    out = diag(n, e.spec, (), 0, True)
    if e.aad_ctx: out += f"\nexternal_aad, rebuilt and never sent: {aad_line(e, True)}"
    return out


def full(e: Example) -> str:
    n = parse(e.wire)
    L = [f"### {e.title}", "", f"- Vector: {e.where}." + (f" Signed by the leaf `{e.key_stem}`." if e.name not in ("assertion", "cert-record") else f" Signed by another-idp's test key (`{e.key_stem}`)."), ]
    if e.header and not e.header.startswith("("): L.append(f"- Header: `{e.header}`.")
    if e.why: L.append(f"- {e.why}")
    if e.extra and "media" in e.extra: L.append(f"- Media type: `{e.extra['media']}`.")
    L += ["", "On the wire, base64url:", "", "```text", b64u(e.wire), "```", "", "Diagnostic notation:", "", "```text", diag(n, e.spec), "```", "",
          "Annotated hex:", "", "```text", hexblock(hexrows(n, e.spec)), "```", ""]
    if e.name.startswith("stream-") and e.name not in ("stream-header", "stream-single"):
        x = e.extra
        L += ["What is signed is not a `Signature1` structure. It is this array, with the context string of the stream:", "", "```text",
              f'["{CHUNK_CONTEXT}", h\'{sha(parse_all(unb64(load("streams.json")["honest"]["stream"]))[0].raw).hex()}\', h\'\', p]',
              f"p = stream id         {x['sid'].hex()}",
              f"  || index (8 bytes)   {x['idx']:016x}",
              f"  || final (1 byte)    {int(x['fin']):02x}",
              f"  || SHA-256 of {'the header item (the first chunk)' if x['idx'] == 0 else 'the previous chunk' + chr(39) + 's signature'}",
              f"                      {x['prev'].hex()}",
              f"  || SHA-256 of data   {sha(x['data']).hex()}" + (f"\n  || total (8 bytes)   {x['total']:016x}" if x["fin"] else ""), "```", "",
              f"The signature {'verifies' if e.sig_ok else 'DOES NOT VERIFY'} under the request key (`{e.key_stem}`).", ""]
        return "\n".join(L)
    if e.name == "cert-record":
        L += ["What is signed: the bytes `\"cert-cache/1\" || kid || record`, where `record` is the inner bstr above.", "", "```text", f"kid    {e.extra['kid']}", "```", ""]
    elif e.aad_ctx or e.name in ("assertion", "stream-header", "stream-single"):
        tn = parse(e.tbs)
        sp = Spec({(): "Sig_structure", ("0",): "context string", ("1",): "body_protected: the message's protected bytes", ("2",): "external_aad: empty here, so no use or alg is bound",
                   ("3",): "payload: the message's payload, or empty when detached"}, {("1",)}, {})
        for (q, names) in e.spec.keys.items():
            if q and q[0] == "0": sp.keys[("1",) + q[1:]] = names
            elif q and q[0] == "2": sp.keys[("3",) + q[1:]] = names
        for q, t in e.spec.labels.items():
            if len(q) > 1 and q[0] == "2": sp.labels[("3",) + q[1:]] = t
        if ("2",) in e.spec.embed: sp.embed.add(("3",))
        if e.aad_ctx:
            sp.embed.add(("2",))
            sp.labels[("2",)] = "external_aad: rebuilt by the verifier, never sent"
            for i, nt in enumerate(e.aad_notes): sp.labels[("2", str(i))] = nt
        L += ["What is signed, the `Sig_structure` of RFC 9052 section 4.4 "
              "(the verifier builds it; `external_aad` is its own `[1, use, alg, ...context]`):", "", "```text", diag(tn, sp), "```", "", "As hex:", "", "```text",
              "\n".join(e.tbs.hex()[i:i + 96] for i in range(0, len(e.tbs.hex()), 96)), "```", ""]
    L.append(f"Check: the signature {'verifies' if e.sig_ok else 'DOES NOT VERIFY'} over those bytes with the public key of `{e.key_stem}`.")
    L.append("")
    return "\n".join(L)


EXAMPLES_INTRO = """# Worked COSE examples (TEST ONLY)

Real messages from the test vectors of [ADR-0033](../../0033-prompt-signatures-the-cloud-path.md) and
[ADR-0034](../../0034-prompt-signatures-the-device-path-and-the-turn-signature.md), one for each message the ADR defines.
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
- [Stream header item](#stream-header-item)
- [A chunk item](#a-chunk-item)
- [The final chunk item](#the-final-chunk-item)
- [A single request in one signature](#a-single-request-in-one-signature)
- [Sealed certificate record](#sealed-certificate-record)

"""


def single_extra(e: Example) -> str:
    ci = e.extra["chunk_item"]
    sp = Spec({(): "the only chunk: [idx, final, data, sig]", ("0",): "idx", ("1",): "final: true", ("2",): "data: the whole body", ("3",): "sig: empty, the header's signature covers the body's digest"})
    return "\n".join(["The one chunk item that follows the header. Its signature is empty, because the header holds the body's digest and length:", "", "```text",
                      diag(ci, sp), "```", "", f"The body, decoded: `{e.extra['body'].decode()}`", ""])


def render_examples(V: Vectors) -> str:
    ex = build_all(V)
    parts = [EXAMPLES_INTRO]
    for name in ORDER:
        e = ex[name]
        parts.append(full(e))
        if name == "stream-single": parts.append(single_extra(e))
    return "\n".join(parts).rstrip() + "\n"


def check(V: Vectors) -> int:
    bad = 0
    ex = build_all(V)
    for n, e in ex.items():
        if not e.sig_ok:
            print(f"signature INVALID: {n}")
            bad += 1
    want = render_examples(V)
    if not EXAMPLES.exists() or EXAMPLES.read_text() != want:
        print("EXAMPLES.md is stale: run `python3 explain.py write`")
        bad += 1
    adr = ADR.read_text()
    for n, e in ex.items():
        if n in ("request-es256",): continue
        block = compact(e)
        if f"<!-- explain:{n} -->" in adr and block not in adr:
            print(f"ADR-0034's compact example is stale: {n}")
            bad += 1
    for n in ("envelope-cloud", "turn-cloud"):
        if f"<!-- explain-aad:{n} -->" in adr and aad_line(ex[n], True) not in adr:
            print(f"ADR-0034's external_aad line is stale: {n}")
            bad += 1
    for n in ex:
        if n not in ("request-es256", "stream-single", "envelope-cloud", "turn-cloud") and f"<!-- explain:{n} -->" not in adr:
            print(f"ADR-0034 does not quote the example: {n}")
            bad += 1
    if not bad: print("the examples are current and every signature verifies")
    return 1 if bad else 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("cmd", choices=["list", "show", "write", "check"])
    ap.add_argument("name", nargs="?")
    ap.add_argument("--compact", action="store_true")
    a = ap.parse_args()
    V = Vectors()
    if a.cmd == "list":
        for n in ORDER: print(n)
    elif a.cmd == "show":
        e = build_all(V)[a.name]
        print(compact(e) if a.compact else full(e))
    elif a.cmd == "write":
        EXAMPLES.write_text(render_examples(V))
        print(f"wrote {EXAMPLES.relative_to(HERE.parent.parent.parent.parent)}")
    else:
        return check(V)
    return 0


if __name__ == "__main__":
    sys.exit(main())
