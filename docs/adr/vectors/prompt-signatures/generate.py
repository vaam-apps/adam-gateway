#!/usr/bin/env python3
"""Regenerate the prompt-signature test vectors of ADR-0033 (the cloud path) and ADR-0034 (the device
path and the turn signature), as amended on 2026-11-25 (ANR-739: `kid`-only headers, every key a
certificate, the turn signature's payload `{iat, nonce}`). TEST ONLY: every key here is public.

    python3 docs/adr/vectors/prompt-signatures/generate.py          write the vectors
    python3 docs/adr/vectors/prompt-signatures/generate.py --check  regenerate into a scratch
                                                                    directory and diff (exit 1 on drift)
    python3 docs/adr/vectors/prompt-signatures/generate.py --sizes  print the header bytes per path

Needs OpenSSL 3 (`openssl` on PATH; it makes the certificate chain and the CRL) and the Python
`cryptography` package (keys from fixed seeds, the JWS signatures). Every input is fixed: the seeds,
the serial numbers, the validity windows, the nonces and the times, so two runs write the same bytes.
Ed25519 is deterministic by construction; the ES256 signature uses RFC 6979 deterministic nonces
(`deterministic_signing=True`), but a verifier must treat V4 as "this verifies", never compare bytes.

The reference verifier that reads these files is
crates/lib/another-service/tests/prompt_signature_vectors.rs (run by `cargo test`, CI's rust job).
"""

from __future__ import annotations

import base64
import datetime
import filecmp
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, ed25519
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature

HERE = Path(__file__).resolve().parent
TEST_ONLY_LINE = "TEST ONLY: a published test-vector key of ADR-0033. Never use it outside tests.\n"

# ---------------------------------------------------------------------------------------------
# Fixed inputs. Every name here is a test value; none is a production identity.
# ---------------------------------------------------------------------------------------------

GATEWAY_AUD = "https://models.test.invalid"  # the model gateway's canonical origin (test)
APP_AUD = "https://api.test.invalid"  # the app-facing origin a cloud-path person signs for (test)
ORCHESTRATOR_SAN = "spiffe://another/ns/another-agentic/sa/orchestrator"
ADAM_SAN = "spiffe://another/ns/another-agents/sa/adam"
PERSON_SAN_PREFIX = "urn:another:person:"  # a device certificate names its owner (proposed)
KINDS = ["phone", "desktop", "web"]  # the kind of device: another-idp sets it from the token's `azp`, never the CSR
CONTINUATION_WINDOW = 24 * 3600  # an unsigned call must come within a day of the run's last signed call
# One use per certificate (owner, 2026-11-25 row 25): two test OIDs under the documentation arc.
OID_PROMPT = "1.3.6.1.4.1.99999.1.1"  # proposed: signs prompts (the person's envelope, the statement)
OID_TURN = "1.3.6.1.4.1.99999.1.2"  # proposed: signs model requests (adam's turn signature)
SIGNING_CLIENTS = ["another-direct", "another-direct-software", "another-store", "another-web"]  # another-web from the cutover (2026-12-09)
ALICE = "test-person-alice"
BOB = "test-person-bob"
RUN_1 = "run-test-0001"
RUN_2 = "run-test-0002"

IAT = 1795000000  # the statement's iat, 2026-11-18T11:06:40Z
NOW = IAT + 600  # the verifier's clock: a model call ten minutes into the run
LEAF_NOT_BEFORE = IAT - 3600
LEAF_NOT_AFTER = LEAF_NOT_BEFORE + 72 * 3600  # workload leaves: 72 h (owner, 2026-11-25 row 11)
DEVICE_NOT_BEFORE = IAT - 3600
DEVICE_NOT_AFTER = DEVICE_NOT_BEFORE + 7 * 24 * 3600  # device leaves: 7 days (row 24)
EXPIRED_NOT_BEFORE = IAT - 7 * 24 * 3600 - 3600
EXPIRED_NOT_AFTER = IAT - 60  # a device leaf whose 7 days are over
CRL_LAST_UPDATE = NOW - 1800  # fetched half an hour before the call
CRL_NEXT_UPDATE = CRL_LAST_UPDATE + 72 * 3600  # the mounts' `expiry=72h`
REVOKED_AT = IAT - 1800
ENVELOPE_IAT = IAT - 5  # the person signed five seconds before the orchestrator

TURN_HEADER = "Turn-Signature"  # proposed
MODEL_METHOD = "POST"
MODEL_PATH = "/v1/chat/completions"
RESPONSES_PATH = "/v1/responses"  # the system's default model API (owner, 2026-11-29); signing is path-agnostic
TURN_IAT = NOW - 1  # adam signs each request just before it sends it
DEVICE_ENVELOPE_LIFETIME = 24 * 3600  # a device envelope is good for one day after its iat

# RFC 8032 section 7.1, TEST 1: a public, well-known Ed25519 key.
RFC8032_TEST1_SEED = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
RFC8032_TEST1_PUBLIC = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"


def seed(label: str) -> bytes:
    return hashlib.sha256(("another prompt-signature test vector: " + label).encode()).digest()


def b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def b64u_decode(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def sha256_b64u(data: bytes) -> str:
    return b64u(hashlib.sha256(data).digest())


# ---------------------------------------------------------------------------------------------
# RFC 8785 (JCS) for the values these vectors use: objects, arrays, strings, integers, the few
# fractions ECMAScript prints without an exponent, booleans and null.
# ---------------------------------------------------------------------------------------------


def jcs(value) -> bytes:
    return _jcs(value).encode("utf-8")


def _jcs(value) -> str:
    if value is None:
        return "null"
    if value is True:
        return "true"
    if value is False:
        return "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        if value != value or value in (float("inf"), float("-inf")):
            raise ValueError("JCS refuses NaN and infinities")
        if value.is_integer() and abs(value) < 1e21:
            return str(int(value))
        text = repr(value)
        if "e" in text or "E" in text:
            raise ValueError(f"this generator does not print exponents: {value!r}")
        return text
    if isinstance(value, str):
        for ch in value:
            if 0xD800 <= ord(ch) <= 0xDFFF:
                raise ValueError("JCS refuses a lone surrogate")
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ",".join(_jcs(v) for v in value) + "]"
    if isinstance(value, dict):
        keys = sorted(value, key=lambda k: k.encode("utf-16-be"))
        return "{" + ",".join(_jcs(k) + ":" + _jcs(value[k]) for k in keys) + "}"
    raise TypeError(f"JCS cannot encode {type(value).__name__}")


# ---------------------------------------------------------------------------------------------
# Keys
# ---------------------------------------------------------------------------------------------


def ed_key(seed_bytes: bytes) -> ed25519.Ed25519PrivateKey:
    return ed25519.Ed25519PrivateKey.from_private_bytes(seed_bytes)


P256_ORDER = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551


def p256_key(label: str) -> ec.EllipticCurvePrivateKey:
    scalar = int.from_bytes(seed(label), "big") % (P256_ORDER - 1) + 1
    return ec.derive_private_key(scalar, ec.SECP256R1())


def private_pem(key) -> bytes:
    return key.private_bytes(
        serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()
    )


def ed_public_raw(key: ed25519.Ed25519PrivateKey) -> bytes:
    return key.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)


def ed_jwk(key: ed25519.Ed25519PrivateKey) -> dict:
    return {"crv": "Ed25519", "kty": "OKP", "x": b64u(ed_public_raw(key))}


def p256_jwk(key: ec.EllipticCurvePrivateKey) -> dict:
    nums = key.public_key().public_numbers()
    return {
        "crv": "P-256",
        "kty": "EC",
        "x": b64u(nums.x.to_bytes(32, "big")),
        "y": b64u(nums.y.to_bytes(32, "big")),
    }


# ---------------------------------------------------------------------------------------------
# The chain, with OpenSSL 3
# ---------------------------------------------------------------------------------------------

OPENSSL_CNF = """\
# TEST ONLY: the extensions of ADR-0033's test chain (generate.py writes and runs this).
[ca]
default_ca = ca_default

[ca_default]
dir = {dir}
database = $dir/index.txt
new_certs_dir = $dir/new
serial = $dir/serial
crlnumber = $dir/crlnumber
default_md = default
policy = policy_any
unique_subject = no
copy_extensions = none
email_in_dn = no
preserve = yes

[policy_any]
organizationName = optional
commonName = supplied

[req]
distinguished_name = req_dn
prompt = no

[req_dn]
CN = unused

[v3_root]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash

[v3_intermediate]
basicConstraints = critical,CA:TRUE,pathlen:0
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always

[crl_ext]
authorityKeyIdentifier = keyid:always
"""


def leaf_section(name: str, eku: str, sans: list[str]) -> str:
    return (f"\n[{name}]\nbasicConstraints = critical,CA:FALSE\nkeyUsage = critical,digitalSignature\n"
            f"extendedKeyUsage = {eku}\nsubjectAltName = {','.join('URI:' + s for s in sans)}\n"
            "subjectKeyIdentifier = hash\nauthorityKeyIdentifier = keyid:always\n")


def person_san(owner: str, kind: str, device: str) -> str:
    """ONE URI SAN: urn:another:person:<sub>:<kind>:<device> (ADR-0034, amended for rows 29 and 30)."""
    assert kind in KINDS
    return f"{PERSON_SAN_PREFIX}{owner}:{kind}:{device}"


# name, serial, issuing CA, EKU, URI SANs, validity. The serial is the `kid` (base64url), so every
# serial is unique across both intermediates.
WORKLOAD_VALID = (LEAF_NOT_BEFORE, LEAF_NOT_AFTER)
DEVICE_VALID = (DEVICE_NOT_BEFORE, DEVICE_NOT_AFTER)
LEAVES = [
    ("orchestrator", 0x1001, "workload", OID_PROMPT, [ORCHESTRATOR_SAN], WORKLOAD_VALID),
    ("orchestrator-revoked", 0x1002, "workload", OID_PROMPT, [ORCHESTRATOR_SAN], WORKLOAD_VALID),
    ("orchestrator-unregistered", 0x1003, "workload", OID_PROMPT, [ORCHESTRATOR_SAN], WORKLOAD_VALID),
    ("adam", 0x2001, "workload", OID_TURN, [ADAM_SAN], WORKLOAD_VALID),
    ("adam-revoked", 0x2002, "workload", OID_TURN, [ADAM_SAN], WORKLOAD_VALID),
    ("person-ed25519", 0x3001, "devices", OID_PROMPT,
     [person_san(ALICE, "desktop", "dev-test-ed25519")], DEVICE_VALID),
    ("person-p256", 0x3002, "devices", OID_PROMPT,
     [person_san(ALICE, "phone", "dev-test-p256")], DEVICE_VALID),
    ("device-turn", 0x3003, "devices", OID_TURN,
     [person_san(ALICE, "desktop", "dev-test-ed25519")], DEVICE_VALID),
    ("device-revoked", 0x3004, "devices", OID_PROMPT,
     [person_san(ALICE, "phone", "dev-test-revoked")], DEVICE_VALID),
    ("device-expired", 0x3005, "devices", OID_PROMPT,
     [person_san(ALICE, "phone", "dev-test-expired")], (EXPIRED_NOT_BEFORE, EXPIRED_NOT_AFTER)),
    # Right EKU, right URI SAN, but issued by the devices intermediate: only the pinned intermediate
    # of the signer's class refuses it.
    ("orchestrator-wrong-ca", 0x3007, "devices", OID_PROMPT, [ORCHESTRATOR_SAN], DEVICE_VALID),
    # The web (row 29): a browser's prompt certificate, kind `web`, P-256 only; and a web certificate whose
    # key is Ed25519, which the verifier refuses (another-idp refuses such a CSR too).
    ("person-web", 0x3008, "devices", OID_PROMPT,
     [person_san(ALICE, "web", "dev-test-web")], DEVICE_VALID),
    ("person-web-ed25519", 0x3009, "devices", OID_PROMPT,
     [person_san(ALICE, "web", "dev-test-web-ed25519")], DEVICE_VALID),
    ("device-turn-unregistered", 0x3006, "devices", OID_TURN,
     [person_san(ALICE, "desktop", "dev-test-unregistered")], DEVICE_VALID),
]
LEAF_SAN = {  # name -> (sub, kind, device) of the leaf's one URI SAN, for the vectors that name a leaf
    "person-ed25519": (ALICE, "desktop", "dev-test-ed25519"),
    "person-p256": (ALICE, "phone", "dev-test-p256"),
    "person-web": (ALICE, "web", "dev-test-web"),
}
REGISTERED_NOT = {"orchestrator-unregistered", "device-turn-unregistered"}


def kid_of_serial(serial: int) -> str:
    """ADR-0034 (amended): a certificate's `kid` is its serial number, big-endian, minimal bytes, base64url."""
    return b64u(serial.to_bytes((serial.bit_length() + 7) // 8, "big"))


def asn1_time(ts: int) -> str:
    return datetime.datetime.fromtimestamp(ts, datetime.UTC).strftime("%Y%m%d%H%M%SZ")


def utc_time(ts: int) -> str:
    return datetime.datetime.fromtimestamp(ts, datetime.UTC).strftime("%y%m%d%H%M%SZ")


def openssl(*args: str, cwd: Path) -> None:
    done = subprocess.run(["openssl", *args], cwd=cwd, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"openssl {args[0]} failed:\n{done.stderr}")


class Ca:
    """One `openssl ca` database in a scratch directory."""

    def __init__(self, work: Path, name: str):
        self.dir = work / name
        (self.dir / "new").mkdir(parents=True)
        (self.dir / "index.txt").write_text("")
        (self.dir / "crlnumber").write_text("1000\n")
        self.cnf = self.dir / "openssl.cnf"
        sections = "".join(leaf_section(n, eku, sans) for n, _, _, eku, sans, _ in LEAVES)
        self.cnf.write_text(OPENSSL_CNF.format(dir=self.dir) + sections)

    def issue(self, *, csr_key: Path, subject: str, serial: int, start: int, end: int,
              extensions: str, out: Path, issuer_key: Path, issuer_cert: Path | None) -> None:
        csr = self.dir / (out.name + ".csr")
        openssl("req", "-new", "-config", str(self.cnf), "-key", str(csr_key), "-subj", subject,
                "-out", str(csr), cwd=self.dir)
        (self.dir / "serial").write_text(f"{serial:04X}\n")
        args = ["ca", "-batch", "-notext", "-config", str(self.cnf), "-in", str(csr), "-out", str(out),
                "-startdate", asn1_time(start), "-enddate", asn1_time(end),
                "-extensions", extensions, "-keyfile", str(issuer_key)]
        args += ["-selfsign"] if issuer_cert is None else ["-cert", str(issuer_cert)]
        openssl(*args, cwd=self.dir)

    def revoke_at(self, serial: int, when: int, reason: str) -> None:
        index = self.dir / "index.txt"
        lines = []
        for line in index.read_text().splitlines():
            cols = line.split("\t")
            if cols[3] == f"{serial:04X}":
                cols[0] = "R"
                cols[2] = f"{utc_time(when)},{reason}"
            lines.append("\t".join(cols))
        index.write_text("\n".join(lines) + "\n")

    def crl(self, *, key: Path, cert: Path, last: int, next_: int, out: Path) -> None:
        openssl("ca", "-gencrl", "-config", str(self.cnf), "-keyfile", str(key), "-cert", str(cert),
                "-crlexts", "crl_ext", "-crl_lastupdate", asn1_time(last),
                "-crl_nextupdate", asn1_time(next_), "-out", str(out), cwd=self.dir)


def pem_to_der(pem: bytes) -> bytes:
    return x509.load_pem_x509_certificate(pem).public_bytes(serialization.Encoding.DER)


def crl_der(pem: bytes) -> bytes:
    return x509.load_pem_x509_crl(pem).public_bytes(serialization.Encoding.DER)


# ---------------------------------------------------------------------------------------------
# JWS
# ---------------------------------------------------------------------------------------------


def sign_ed(key: ed25519.Ed25519PrivateKey, data: bytes) -> bytes:
    return key.sign(data)


def sign_es256(key: ec.EllipticCurvePrivateKey, data: bytes) -> bytes:
    der = key.sign(data, ec.ECDSA(hashes.SHA256(), deterministic_signing=True))
    r, s = decode_dss_signature(der)
    return r.to_bytes(32, "big") + s.to_bytes(32, "big")


def jws_header(alg: str, kid: str) -> bytes:
    """Every signature's protected header is the RFC 8785 form of exactly {alg, kid} (row 26)."""
    return jcs({"alg": alg, "kid": kid})


def sign_with(alg: str, key, data: bytes) -> bytes:
    return sign_ed(key, data) if alg == "EdDSA" else sign_es256(key, data)


def person_p(members: dict) -> str:
    """`p`: the SHA-256 of the RFC 8785 form of the five members only the chat request holds."""
    assert sorted(members) == ["agent", "content_sha256", "msg", "props_sha256", "thread"], members
    return sha256_b64u(jcs(members))


def envelope(*, alg: str, kid: str, nonce: str, iat: int, aud: str, p: str, key) -> tuple[str, bytes, bytes]:
    """The person's prompt signature: compact JWS, payload attached on both paths. The payload is the
    RFC 8785 form of {aud, iat, nonce, p}."""
    header_b = jws_header(alg, kid)
    payload = jcs({"aud": aud, "iat": iat, "nonce": nonce, "p": p})
    signing_input = (b64u(header_b) + "." + b64u(payload)).encode("ascii")
    sig = sign_with(alg, key, signing_input)
    return b64u(header_b) + "." + b64u(payload) + "." + b64u(sig), header_b, payload


def statement(*, key, kid: str, payload: dict, header_extra: dict | None = None) -> str:
    """The orchestrator's prompt statement: compact JWS, attached payload, header {alg, kid}."""
    header = {"alg": "EdDSA", "kid": kid, **(header_extra or {})}
    signing_input = (b64u(jcs(header)) + "." + b64u(jcs(payload))).encode("ascii")
    return signing_input.decode("ascii") + "." + b64u(sign_ed(key, signing_input))


def turn_binding(*, run: str, method: str, path: str, body: bytes, prompt_jti: str) -> bytes:
    """What the verifier rebuilds from the request and the prompt headers, byte for byte (ADR-0034, amended)."""
    return jcs({"body_sha256": sha256_b64u(body), "method": method, "path": path,
                "prompt_jti": prompt_jti, "run": run})


def turn_signature(*, key, kid: str, run: str, method: str, path: str, body: bytes, prompt_jti: str,
                   iat: int, nonce: str) -> str:
    """adam's signature of one model request. The wire form is header.payload.signature with the
    payload {iat, nonce}; the signed bytes are header.payload.BASE64URL(binding), where the binding
    is rebuilt by the verifier."""
    header = b64u(jws_header("EdDSA", kid))
    payload = b64u(jcs({"iat": iat, "nonce": nonce}))
    binding = b64u(turn_binding(run=run, method=method, path=path, body=body, prompt_jti=prompt_jti))
    signing_input = f"{header}.{payload}.{binding}".encode("ascii")
    return f"{header}.{payload}.{b64u(sign_ed(key, signing_input))}"


def model_body(text: str) -> bytes:
    """An illustrative model request body; the turn signature covers its exact bytes."""
    return json.dumps({"model": "test-model", "messages": [{"role": "user", "content": text}],
                       "stream": True}, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def responses_body(text: str) -> bytes:
    """An illustrative Responses API request body (`POST /v1/responses`), the system's default model API."""
    return json.dumps({"model": "test-model", "input": [{"role": "user", "content": text}],
                       "stream": True}, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def tamper_b64u(segment: str, index: int) -> str:
    """Flip the low bit of one decoded byte and re-encode: one changed byte."""
    raw = bytearray(b64u_decode(segment))
    raw[index] ^= 0x01
    return b64u(bytes(raw))


def change_char(text: str) -> str:
    """One changed character of a base64url value (the first one, to another letter)."""
    return ("B" if text[0] != "B" else "C") + text[1:]


# ---------------------------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------------------------


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def write_key(path: Path, key) -> None:
    path.write_bytes(TEST_ONLY_LINE.encode() + private_pem(key))


def serial_of(der: bytes) -> int:
    return x509.load_der_x509_certificate(der).serial_number


def build(out: Path) -> None:
    (out / "keys").mkdir(parents=True, exist_ok=True)
    (out / "chain").mkdir(parents=True, exist_ok=True)

    person_ed = ed_key(bytes.fromhex(RFC8032_TEST1_SEED))
    assert ed_public_raw(person_ed).hex() == RFC8032_TEST1_PUBLIC, "RFC 8032 TEST 1 public key"
    person_p256 = p256_key("person P-256 key")
    person_web = p256_key("web prompt P-256 key")
    leaf_keys = {
        "orchestrator": ed_key(seed("orchestrator leaf")),
        "orchestrator-revoked": ed_key(seed("orchestrator leaf, revoked")),
        "orchestrator-unregistered": ed_key(seed("orchestrator leaf, unregistered")),
        "orchestrator-wrong-ca": ed_key(seed("orchestrator leaf, wrong intermediate")),
        "adam": ed_key(seed("adam leaf")),
        "adam-revoked": ed_key(seed("adam leaf, revoked")),
        "person-ed25519": person_ed,
        "person-p256": person_p256,
        "person-web": person_web,
        "person-web-ed25519": ed_key(seed("web certificate with an Ed25519 key")),
        "device-turn": ed_key(seed("device turn key")),
        "device-revoked": ed_key(seed("device prompt key, revoked")),
        "device-expired": ed_key(seed("device prompt key, expired")),
        "device-turn-unregistered": ed_key(seed("unregistered turn key")),
    }
    ca_keys = {"root": ed_key(seed("root")),
               "workload-intermediate": ed_key(seed("intermediate")),
               "devices-intermediate": ed_key(seed("devices intermediate"))}
    key_paths = {}
    for name, key in {**ca_keys, **leaf_keys}.items():
        key_paths[name] = out / "keys" / f"{name}.test-only.key.pem"
        write_key(key_paths[name], key)

    # V1: root -> {workload, devices} intermediate -> leaves, each intermediate's CRL, by `openssl ca`.
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        root_ca = Ca(work, "root")
        cas = {"workload": Ca(work, "workload"), "devices": Ca(work, "devices")}
        crt = {name: out / "chain" / f"{name}.test-only.crt.pem"
               for name in ["root", "workload-intermediate", "devices-intermediate"] + [l[0] for l in LEAVES]}
        org = "/O=Another (TEST ONLY)"
        root_ca.issue(csr_key=key_paths["root"], subject=f"{org}/CN=Another prompt root (TEST ONLY)",
                      serial=0x01, start=1767225600, end=2082758400, extensions="v3_root",
                      out=crt["root"], issuer_key=key_paths["root"], issuer_cert=None)
        for serial, name, cn in [(0x02, "workload-intermediate", "Another workload intermediate (TEST ONLY)"),
                                 (0x03, "devices-intermediate", "Another devices intermediate (TEST ONLY)")]:
            root_ca.issue(csr_key=key_paths[name], subject=f"{org}/CN={cn}", serial=serial,
                          start=1767225600, end=1830297600, extensions="v3_intermediate",
                          out=crt[name], issuer_key=key_paths["root"], issuer_cert=crt["root"])
        for name, serial, ca, _eku, _sans, (start, end) in LEAVES:
            cas[ca].issue(csr_key=key_paths[name], subject=f"{org}/CN={name} (TEST ONLY)", serial=serial,
                          start=start, end=end, extensions=name, out=crt[name],
                          issuer_key=key_paths[f"{ca}-intermediate"], issuer_cert=crt[f"{ca}-intermediate"])
        cas["workload"].revoke_at(0x1002, REVOKED_AT, "keyCompromise")
        cas["workload"].revoke_at(0x2002, REVOKED_AT, "keyCompromise")
        cas["devices"].revoke_at(0x3004, REVOKED_AT, "keyCompromise")
        crl_paths = {}
        for ca in ("workload", "devices"):
            crl_paths[ca] = out / "chain" / f"{ca}-intermediate.test-only.crl.pem"
            cas[ca].crl(key=key_paths[f"{ca}-intermediate"], cert=crt[f"{ca}-intermediate"],
                        last=CRL_LAST_UPDATE, next_=CRL_NEXT_UPDATE, out=crl_paths[ca])

    der = {name: pem_to_der(path.read_bytes()) for name, path in crt.items()}
    b64 = {name: base64.b64encode(d).decode() for name, d in der.items()}
    crls = {ca: crl_der(p.read_bytes()) for ca, p in crl_paths.items()}
    kid = {name: kid_of_serial(serial_of(der[name])) for name, *_ in LEAVES}
    for name, serial, *_ in LEAVES:
        assert kid[name] == kid_of_serial(serial)
    ca_of = {name: ca for name, _, ca, *_ in LEAVES}
    chain_of = {name: [der[name], der[f"{ca_of[name]}-intermediate"]] for name in kid}
    chain_b64 = {name: [base64.b64encode(c).decode() for c in chain] for name, chain in chain_of.items()}

    write_json(out / "v1-chain.json", {
        "test_only": True,
        "vector": "V1",
        "description": "The test PKI: an Ed25519 root (the pinned trust anchor) and two pinned intermediates: "
                       "`workload` (the orchestrator's and cloud adam's leaves) and `devices` (the people's "
                       "devices' leaves, 7 days). Every leaf has one EKU (a prompt-signing or a turn-signing "
                       "OID) and its `kid` is its serial, big-endian, minimal bytes, base64url. Leaves named "
                       "`*-revoked` are on their intermediate's CRL; `*-unregistered` are valid but not in "
                       "the key registry; `device-expired` is past its seven days. DER, standard base64. The "
                       "PEM files in chain/ are the same.",
        "root": {"der_b64": b64["root"], "subject_cn": "Another prompt root (TEST ONLY)"},
        "intermediates": {
            "workload": {"der_b64": b64["workload-intermediate"]},
            "devices": {"der_b64": b64["devices-intermediate"]},
        },
        "eku": {"prompt": OID_PROMPT, "turn": OID_TURN},
        "leaves": {name: {"der_b64": b64[name], "serial_hex": f"{serial:x}", "kid": kid[name],
                          "intermediate": ca, "eku": "prompt" if eku == OID_PROMPT else "turn",
                          "uri_sans": sans, "not_before": valid[0], "not_after": valid[1],
                          "registered": name not in REGISTERED_NOT}
                   for name, serial, ca, eku, sans, valid in LEAVES},
        "crls": {ca: {"der_b64": base64.b64encode(crls[ca]).decode(), "this_update": CRL_LAST_UPDATE,
                      "next_update": CRL_NEXT_UPDATE,
                      "revoked_serials_hex": {"workload": ["1002", "2002"], "devices": ["3004"]}[ca]}
                 for ca in ("workload", "devices")},
    })

    # The key registry another-idp keeps (ADR-0034, amended): kid -> the leaf's chain. A workload or a
    # device registers before it signs; the verifier validates the chain once and caches it.
    registry = [{"kid": kid[name], "chain": chain_b64[name]} for name, *_ in LEAVES
                if name not in REGISTERED_NOT]

    # ---- the person's contents (system ADR 0087), three shapes -------------------------------
    contents = {
        "V3a": {"description": "content is one string; no forwardedProps (hashed as {})",
                "msg": "msg-test-0001",
                "content": "Summarise the open pull requests of the example repository.",
                "forwardedProps": None, "nonce_bytes": bytes(range(0x00, 0x10))},
        "V3b": {"description": "content is a multi-part array with non-ASCII text; no forwardedProps",
                "msg": "msg-test-0002",
                "content": [{"type": "text", "text": "Bonjour, ça va ? Résume le fil « projet » 🙂"},
                            {"type": "text", "text": "日本語の部分もあります。"}],
                "forwardedProps": None, "nonce_bytes": bytes(range(0x10, 0x20))},
        "V3c": {"description": "content is one string; forwardedProps holds integers, a fraction and a "
                               "nested object",
                "msg": "msg-test-0003", "content": "Run the tests again with more turns.",
                "forwardedProps": {"vymalo": {"accessTier": "read", "reasoning": "medium",
                                              "model": "test-model"},
                                   "maxTurns": 12, "temperature": 0.25,
                                   "limits": {"limit": 1500000, "offset": -3}},
                "nonce_bytes": bytes(range(0x20, 0x30))},
    }

    def p_members(c: dict) -> dict:
        props = c["forwardedProps"] if c["forwardedProps"] is not None else {}
        return {"agent": "adam",  # the agentId as sent (system ADR 0049: the coder is shown as adam)
                "content_sha256": sha256_b64u(jcs(c["content"])), "msg": c["msg"],
                "props_sha256": sha256_b64u(jcs(props)), "thread": "thread-test-0001"}

    def a2a_parts(c: dict) -> list:
        if isinstance(c["content"], str):
            return [{"text": c["content"]}]
        return [{"text": p["text"]} for p in c["content"]]

    signers = {  # person-side signers: name -> (alg, key)
        "person-ed25519": "EdDSA", "person-p256": "ES256", "person-web": "ES256",
        "person-web-ed25519": "EdDSA", "device-revoked": "EdDSA",
        "device-expired": "EdDSA", "device-turn": "EdDSA",
    }

    def make_env(c: dict, *, aud: str, nonce_bytes: bytes | None = None, iat: int = ENVELOPE_IAT,
                 signer: str = "person-ed25519", p: str | None = None):
        return envelope(alg=signers[signer], kid=kid[signer],
                        nonce=b64u(nonce_bytes if nonce_bytes is not None else c["nonce_bytes"]),
                        iat=iat, aud=aud, p=p if p is not None else person_p(p_members(c)),
                        key=leaf_keys[signer])

    def stmt_payload(c: dict, env: str | None, *, jti: bytes, sub: str = ALICE, iat: int = IAT,
                     env_sha: str | None = None, azp: str = "another-direct") -> dict:
        return {
            "a2a": {"contextId": "ctx-test-0001", "messageId": "a2a-" + c["msg"]},
            "agent": "coder",  # the agent as resolved
            "aud": GATEWAY_AUD,
            "azp": azp,
            "content_sha256": sha256_b64u(jcs(a2a_parts(c))),
            "env_sha256": env_sha if env_sha is not None else (sha256_b64u(env.encode("ascii")) if env else None),
            "iat": iat,
            "jti": b64u(jti),
            "src": "chat",
            "sub": sub,
            "thread": "thread-test-0001",
        }

    def make_stmt(c: dict, env: str | None, *, jti: int, signer: str = "orchestrator", sub: str = ALICE,
                  iat: int = IAT, env_sha: str | None = None, header_extra: dict | None = None,
                  azp: str = "another-direct") -> str:
        return statement(key=leaf_keys[signer], kid=kid[signer], header_extra=header_extra,
                         payload=stmt_payload(c, env, jti=bytes([jti]) * 16, sub=sub, iat=iat, env_sha=env_sha,
                                              azp=azp))

    # V3: the cloud path's envelopes (Ed25519, the RFC 8032 TEST 1 key), three contents.
    env_vectors, pairs = {}, {}
    for vid, c in contents.items():
        env, header_b, payload_b = make_env(c, aud=APP_AUD)
        stmt = make_stmt(c, env, jti={"V3a": 1, "V3b": 2, "V3c": 3}[vid])
        pairs[vid] = (stmt, env)
        props = c["forwardedProps"] if c["forwardedProps"] is not None else {}
        env_vectors[vid] = {
            "description": c["description"], "content": c["content"], "forwardedProps": c["forwardedProps"],
            "content_jcs": jcs(c["content"]).decode("utf-8"), "content_sha256": p_members(c)["content_sha256"],
            "props_jcs": jcs(props).decode("utf-8"), "props_sha256": p_members(c)["props_sha256"],
            "p_members": p_members(c), "p_jcs": jcs(p_members(c)).decode("utf-8"), "p": person_p(p_members(c)),
            "protected_header_jcs": header_b.decode("ascii"), "payload_jcs": payload_b.decode("utf-8"),
            "envelope": env, "env_sha256": sha256_b64u(env.encode("ascii")),
        }
    write_json(out / "v3-envelope-ed25519.json", {
        "test_only": True,
        "vector": "V3",
        "description": "The person's envelope (system ADR 0087, amended by ADR-0034): a compact JWS with an "
                       "ATTACHED payload, header {alg, kid}, payload {aud, iat, nonce, p}, signed with the "
                       "RFC 8032 section 7.1 TEST 1 key under the certificate `person-ed25519`. `p` is the "
                       "SHA-256 (base64url) of the RFC 8785 form of p_members: the five values only the chat "
                       "request holds, which the cloud orchestrator recomputes at intake. On the cloud path "
                       "`aud` is the app-facing origin the person signed for.",
        "key": {"kid": kid["person-ed25519"], "certificate": "person-ed25519 (V1)", "owner": ALICE,
                "alg": "EdDSA", "seed_hex": RFC8032_TEST1_SEED, "public_hex": RFC8032_TEST1_PUBLIC},
        "vectors": env_vectors,
    })

    v2_stmt, v2_env = pairs["V3a"]
    write_json(out / "v2-statement.json", {
        "test_only": True,
        "vector": "V2",
        "description": "The orchestrator's prompt statement for V3a: a compact JWS with an attached payload "
                       "(RFC 8785 canonical JSON), header {alg, kid} (no x5c, no typ), `kid` the "
                       "orchestrator leaf's serial. Ed25519 is deterministic: these are exact bytes.",
        "signer_seed_hex": seed("orchestrator leaf").hex(),
        "kid": kid["orchestrator"],
        "protected_header": json.loads(b64u_decode(v2_stmt.split(".")[0])),
        "payload": json.loads(b64u_decode(v2_stmt.split(".")[1])),
        "payload_jcs": b64u_decode(v2_stmt.split(".")[1]).decode("utf-8"),
        "statement": v2_stmt,
    })

    c4 = dict(contents["V3a"], msg="msg-test-0004", nonce_bytes=bytes(range(0x40, 0x50)))
    env4, header4, payload4 = make_env(c4, aud=APP_AUD, signer="person-p256")
    stmt4 = make_stmt(c4, env4, jti=4)
    write_json(out / "v4-envelope-es256.json", {
        "test_only": True,
        "vector": "V4",
        "description": "The person's envelope with ES256 (P-256, raw r||s as JWS requires) under the "
                       "certificate `person-p256`. ECDSA is randomized in general: the vector is a signature "
                       "that verifies, not a byte string to reproduce (this generator uses RFC 6979 nonces).",
        "key": {"kid": kid["person-p256"], "certificate": "person-p256 (V1)", "owner": ALICE, "alg": "ES256",
                "jwk": p256_jwk(person_p256),
                "private_scalar_hex": format(person_p256.private_numbers().private_value, "064x")},
        "protected_header_jcs": header4.decode("ascii"), "payload_jcs": payload4.decode("utf-8"),
        "envelope": env4, "statement": stmt4,
    })

    c5 = dict(contents["V3a"], msg="msg-test-0005", nonce_bytes=bytes(range(0x60, 0x70)))
    env5, header5, payload5 = make_env(c5, aud=GATEWAY_AUD)
    c6 = dict(contents["V3c"], msg="msg-test-0006", nonce_bytes=bytes(range(0x70, 0x80)))
    env6, header6, payload6 = make_env(c6, aud=GATEWAY_AUD, signer="person-p256")
    write_json(out / "v5-device-envelope-ed25519.json", {
        "test_only": True,
        "vector": "V5",
        "description": "The device path: the same envelope, `aud` the model gateway, no statement. "
                       "Ed25519 is deterministic: exact bytes.",
        "key": {"kid": kid["person-ed25519"], "certificate": "person-ed25519 (V1)", "owner": ALICE,
                "use": "prompt", "alg": "EdDSA"},
        "content": c5["content"], "forwardedProps": c5["forwardedProps"],
        "p_members": p_members(c5), "protected_header_jcs": header5.decode("ascii"),
        "payload_jcs": payload5.decode("utf-8"), "envelope": env5,
    })
    write_json(out / "v6-device-envelope-es256.json", {
        "test_only": True,
        "vector": "V6",
        "description": "The device path with an ES256 prompt key (P-256, raw r||s), the forwardedProps of V3c. "
                       "ECDSA is randomized in general: verify it, never compare its bytes.",
        "key": {"kid": kid["person-p256"], "certificate": "person-p256 (V1)", "owner": ALICE, "use": "prompt",
                "alg": "ES256", "jwk": p256_jwk(person_p256)},
        "content": c6["content"], "forwardedProps": c6["forwardedProps"],
        "p_members": p_members(c6), "protected_header_jcs": header6.decode("ascii"),
        "payload_jcs": payload6.decode("utf-8"), "envelope": env6,
    })

    # V8 (row 29): the web's envelope. The browser is a device of kind `web`: a P-256 key that cannot be
    # exported, a 7-day certificate, ES256 only, and the cloud path (a statement of azp another-web).
    c8 = dict(contents["V3b"], msg="msg-test-0008", nonce_bytes=bytes(range(0x80, 0x90)))
    env8, header8, payload8 = make_env(c8, aud=APP_AUD, signer="person-web")
    stmt8 = make_stmt(c8, env8, jti=8, azp="another-web")
    write_json(out / "v8-web-envelope-es256.json", {
        "test_only": True,
        "vector": "V8",
        "description": "The web signs (owner, 2026-11-25 row 29): the browser is a device of kind `web`. Its prompt "
                       "certificate `person-web` has the one URI SAN urn:another:person:<sub>:web:<device>, "
                       "a P-256 key (ES256 only: the certificate of a web device with another key is refused "
                       "as `bad_chain`, see WN1) and 7 days of life. The envelope is the cloud path's, "
                       "`aud` the app-facing origin, with a statement whose `azp` is `another-web`. "
                       "ECDSA is randomized in general: verify it, never compare its bytes.",
        "key": {"kid": kid["person-web"], "certificate": "person-web (V1)", "owner": ALICE, "kind": "web",
                "device": "dev-test-web", "alg": "ES256", "jwk": p256_jwk(person_web)},
        "content": c8["content"], "p_members": p_members(c8),
        "protected_header_jcs": header8.decode("ascii"), "payload_jcs": payload8.decode("utf-8"),
        "envelope": env8, "statement": stmt8,
    })
    c9 = dict(contents["V3a"], msg="msg-test-0009", nonce_bytes=bytes(range(0x90, 0xa0)))
    env9, _h9, _p9 = make_env(c9, aud=APP_AUD, signer="person-web-ed25519")
    stmt9 = make_stmt(c9, env9, jti=9, azp="another-web")

    # ---- the calls ---------------------------------------------------------------------------
    calls = []
    body = model_body(contents["V3a"]["content"])

    def jti_of(stmt: str) -> str:
        return json.loads(b64u_decode(stmt.split(".")[1]))["jti"]

    def nonce_of(env: str) -> str:
        return json.loads(b64u_decode(env.split(".")[1]))["nonce"]

    def turn_nonce(cid: str) -> str:
        return b64u(seed("turn nonce " + cid)[:16])

    def turn_for(cid: str, *, stmt: str | None, env: str | None, run: str, signer: str,
                 prompt_jti: str | None = None, iat: int = TURN_IAT, method: str = MODEL_METHOD,
                 path: str = MODEL_PATH, body_: bytes | None = None) -> str:
        if prompt_jti is None:
            prompt_jti = jti_of(stmt) if stmt is not None else nonce_of(env)
        return turn_signature(key=leaf_keys[signer], kid=kid[signer], run=run, method=method, path=path,
                              body=body if body_ is None else body_, prompt_jti=prompt_jti, iat=iat,
                              nonce=turn_nonce(cid))

    auto = object()

    def call(cid: str, description: str, stmt: str | None, env: str | None, expect: str,
             reason: str | None = None, context: dict | None = None, *, turn=auto,
             request: dict | None = None) -> None:
        context = context or {}
        headers = {}
        if stmt is not None:
            headers["Prompt-Statement"] = stmt
        if env is not None:
            headers["Prompt-User-Signature"] = env
        if turn is auto:  # cloud adam beside a statement, the device's adam without one
            turn = turn_for(cid, stmt=stmt, env=env, run=context.get("run_id", RUN_1),
                            signer="adam" if stmt is not None else "device-turn")
        if turn is not None:
            headers[TURN_HEADER] = turn
        request = request or {}
        entry = {"id": cid, "description": description, "headers": headers,
                 "request": {"method": request.get("method", MODEL_METHOD),
                             "path": request.get("path", MODEL_PATH),
                             "body": request.get("body", body.decode("utf-8"))},
                 "context": context, "expect": {"result": expect}}
        if reason:
            entry["expect"]["reason"] = reason
        calls.append(entry)

    for vid in ("V3a", "V3b", "V3c"):
        s, e = pairs[vid]
        call("V2+V3a" if vid == "V3a" else vid,
             f"An honest call: the orchestrator's statement and the person's attached Ed25519 envelope ({vid}).",
             s, e, "allow")
    call("V4", "An honest call with the person's ES256 envelope.", stmt4, env4, "allow")

    s, e = pairs["V3a"]
    pl = json.loads(b64u_decode(s.split(".")[1]))
    c = contents["V3a"]
    call("V2-same-run", "The same headers on a later model call of the same run: seen before, same run.",
         s, e, "allow", {"seen": [
             {"kind": "statement_jti", "value": pl["jti"], "run": RUN_1},
             {"kind": "envelope", "kid": kid["person-ed25519"], "nonce": nonce_of(e), "run": RUN_1}]})

    # Negatives. Each changes exactly one thing; every other check still passes.
    h, pb, sg = s.split(".")
    raw_payload = bytearray(b64u_decode(pb))
    at = raw_payload.index(b"thread-test-0001") + len("thread-test-000")
    raw_payload[at] ^= 0x01
    call("N1", "One changed byte of the statement's payload (a digit of `thread`), signature unchanged.",
         h + "." + b64u(bytes(raw_payload)) + "." + sg, e, "deny", "bad_signature")

    leaf = bytearray(chain_of["orchestrator"][0])
    leaf[-1] ^= 0x01  # the last byte of the intermediate's signature over the leaf
    call("N2", "One changed byte of the registered leaf (in the issuer's signature): the registry returns a "
               "chain that does not verify.", s, e, "deny", "bad_chain",
         {"registry_patch": {kid["orchestrator"]: [base64.b64encode(bytes(leaf)).decode(),
                                                   chain_b64["orchestrator"][1]]}})

    eh, ep, es = e.split(".")
    env_bad = eh + "." + ep + "." + tamper_b64u(es, 10)
    call("N3", "One changed byte of the envelope's signature; the statement attests that envelope's hash "
               "(re-signed), so only the person's signature fails.",
         make_stmt(c, env_bad, jti=0x31), env_bad, "deny", "bad_signature")

    ep_obj = json.loads(b64u_decode(ep))
    ep_obj["p"] = change_char(ep_obj["p"])
    env_p = eh + "." + b64u(jcs(ep_obj)) + "." + es
    call("N4", "One changed character of the envelope payload's `p` (still RFC 8785), signature unchanged; "
               "the statement attests the changed envelope's hash (re-signed).",
         make_stmt(c, env_p, jti=0x32), env_p, "deny", "bad_signature")

    env_aud, _, _ = make_env(c, aud=GATEWAY_AUD, nonce_bytes=bytes(range(0xC0, 0xD0)))
    call("N5", "On the cloud path the envelope's `aud` is the model gateway, not the app-facing origin the "
               "person signed for (signed correctly, statement re-signed).",
         make_stmt(c, env_aud, jti=0x33), env_aud, "deny", "mismatch")

    call("N6", "One changed character of the statement's env_sha256 (re-signed): the envelope is not the one "
               "the statement names.", make_stmt(c, e, jti=0x34, env_sha=change_char(sha256_b64u(e.encode()))),
         e, "deny", "mismatch")

    call("N7", "The statement is signed by a leaf that is on the workload intermediate's CRL.",
         make_stmt(c, e, jti=0x35, signer="orchestrator-revoked"), e, "deny", "revoked")

    call("N8", "The statement is signed by cloud adam's leaf (turn-signing EKU, adam's URI SAN).",
         make_stmt(c, e, jti=0x36, signer="adam"), e, "deny", "bad_chain")

    env_old, _, _ = make_env(c, aud=APP_AUD, nonce_bytes=bytes(range(0x50, 0x60)), iat=IAT - 301)
    call("N9", "The envelope's iat is 301 s before the statement's iat (the window is 300 s back, 60 s "
               "ahead); statement re-signed over it.", make_stmt(c, env_old, jti=0x37), env_old, "deny",
         "expired")

    call("N10", "The statement is more than 24 h old: the call is at iat + 25 h, the certificate is still "
                "valid (72 h).", s, e, "deny", "expired",
         {"now": IAT + 25 * 3600, "crl_fetched_at": IAT + 25 * 3600 - 1800})

    call("N11", "The statement names bob (and the run is bob's), but the envelope's certificate is alice's.",
         make_stmt(c, e, jti=0x39, sub=BOB), e, "deny", "not_owner", {"run_person": BOB})

    call("N12", "V2's statement on a second run: its jti was first seen with run-test-0001.",
         s, e, "deny", "replayed", {"run_id": RUN_2, "seen": [
             {"kind": "statement_jti", "value": pl["jti"], "run": RUN_1}]})

    call("N13", "The statement's kid is a valid orchestrator leaf that was never registered: unknown, "
                "refused before any chain work.",
         make_stmt(c, e, jti=0x3A, signer="orchestrator-unregistered"), e, "deny", "unknown_key")

    call("N14", "A cached chain past its notAfter: the verifier's clock is one second after the leaf's "
                "72 hours; a cache is never served past it.", s, e, "deny", "expired",
         {"now": LEAF_NOT_AFTER + 1, "crl_fetched_at": LEAF_NOT_AFTER + 1 - 1800})

    call("N15", "The workload CRL was fetched three hours ago (the limit is two).", s, e, "deny", "crl_stale",
         {"crl_fetched_at": NOW - 3 * 3600})

    call("N16", "The statement is signed by a leaf with the orchestrator's URI SAN and the prompt-signing EKU "
                "that the devices intermediate issued: not the workload intermediate the verifier pins "
                "for the orchestrator.", make_stmt(c, e, jti=0x3C, signer="orchestrator-wrong-ca"), e,
         "deny", "bad_chain")

    call("N17", "The statement's header carries an extra member (`x5c`): the header is exactly {alg, kid}.",
         make_stmt(c, e, jti=0x3B, header_extra={"x5c": chain_b64["orchestrator"]}), e, "deny", "malformed")

    # The device path: no statement, the envelope attached, the turn by a device turn certificate.
    call("D1", "The device path: the person's Ed25519 envelope (V5) and the device adam's turn signature.",
         None, env5, "allow")
    call("D2", "The device path with the person's ES256 envelope (V6).", None, env6, "allow")

    # The Responses API (`/v1/responses`) is the system's default model API: the signatures are
    # path-agnostic, so the same headers verify when the turn signature covers that path and body.
    rbody = responses_body(contents["V3a"]["content"])
    rreq = {"path": RESPONSES_PATH, "body": rbody.decode("utf-8")}
    call("R1", "The cloud path on the Responses API: V3a's headers, the turn signature made over "
               "POST /v1/responses and its body.", s, e, "allow", request=rreq,
         turn=turn_for("R1", stmt=s, env=e, run=RUN_1, signer="adam", path=RESPONSES_PATH, body_=rbody))
    call("R2", "The device path on the Responses API: the person's Ed25519 envelope (V5) and the device "
               "adam's turn signature over POST /v1/responses.", None, env5, "allow", request=rreq,
         turn=turn_for("R2", stmt=None, env=env5, run=RUN_1, signer="device-turn", path=RESPONSES_PATH,
                       body_=rbody))
    call("RN1", "A turn signature made over the Chat path, sent to /v1/responses: the rebuilt binding "
                "differs.", s, e, "deny", "bad_signature", request=rreq,
         turn=turn_for("RN1", stmt=s, env=e, run=RUN_1, signer="adam", body_=rbody))

    # The web (row 29): a phone in flow (a), ES256 only.
    call("W1", "The web signs: the cloud path with a statement of azp another-web and the ES256 envelope "
         "of a certificate of kind `web` (V8).", stmt8, env8, "allow")
    call("WN1", "A web certificate whose key is Ed25519 (the web is ES256 only): its envelope verifies, "
         "the certificate does not qualify.", stmt9, env9, "deny", "bad_chain")

    eh5, ep5, es5 = env5.split(".")
    tampered = json.loads(b64u_decode(ep5))
    tampered["p"] = change_char(tampered["p"])
    call("DN1", "One changed character of the attached payload's `p` (still RFC 8785), signature "
                "unchanged.", None, eh5 + "." + b64u(jcs(tampered)) + "." + es5, "deny", "bad_signature")

    c_dn = dict(c5, nonce_bytes=bytes(range(0x90, 0xA0)))
    env_dn, _, _ = make_env(c_dn, aud=APP_AUD)
    call("DN2", "A device envelope whose aud is the app-facing origin, not the model gateway (signed "
                "correctly).", None, env_dn, "deny", "mismatch")

    c_dn = dict(c5, nonce_bytes=bytes(range(0xA0, 0xB0)))
    env_dn, _, _ = make_env(c_dn, aud=GATEWAY_AUD, iat=NOW - DEVICE_ENVELOPE_LIFETIME - 1)
    call("DN3", "A device envelope one second past its day (iat + 86400 < now).", None, env_dn, "deny",
         "expired")

    c_dn = dict(c5, nonce_bytes=bytes(range(0xB0, 0xC0)))
    env_dn, _, _ = make_env(c_dn, aud=GATEWAY_AUD, signer="device-revoked")
    call("DN4", "A device envelope signed by a device certificate the CRL revokes (compromised).", None,
         env_dn, "deny", "revoked")

    call("DN5", "V5's envelope sent detached (no payload) with no statement to rebuild it from.", None,
         eh5 + ".." + es5, "deny", "malformed",
         turn=turn_for("DN5", stmt=None, env=env5, run=RUN_1, signer="device-turn"))

    call("DN6", "V5's envelope on a second run: its (kid, nonce) was first seen with run-test-0001.", None,
         env5, "deny", "replayed", {"run_id": RUN_2, "seen": [
             {"kind": "envelope", "kid": kid["person-ed25519"], "nonce": nonce_of(env5), "run": RUN_1}]})

    call("DN7", "V5's envelope on a run of bob's: the certificate is alice's.", None, env5, "deny",
         "not_owner", {"run_person": BOB})

    call("DN8", "No prompt signature at all: no statement and no envelope (a turn signature is present, so "
                "the call reached the verifier).", None, None, "deny", "missing",
         turn=turn_for("DN8", stmt=None, env=env5, run=RUN_1, signer="device-turn"))

    c_dn = dict(c5, nonce_bytes=bytes(range(0xD0, 0xE0)))
    env_dn, _, _ = make_env(c_dn, aud=GATEWAY_AUD, signer="device-expired")
    call("DN9", "A device envelope under a device certificate past its seven days.", None, env_dn, "deny",
         "expired")

    c_dn = dict(c5, nonce_bytes=bytes(range(0xE0, 0xF0)))
    env_dn, _, _ = make_env(c_dn, aud=GATEWAY_AUD, signer="device-turn")
    call("DN10", "A device envelope signed under the turn-signing certificate (the wrong use).", None,
         env_dn, "deny", "bad_chain")

    # The turn signature. Each changes one thing of an honest call (V2+V3a on the cloud, D1 on the device).
    call("TN1", "The body sent differs by one byte from the body the turn signature was made over: the "
                "verifier's rebuild differs.", s, e, "deny", "bad_signature",
         request={"body": body.decode("utf-8").replace("Summarise", "Summarize")})
    call("TN2", "The method sent is not the one the turn signature was made over.", s, e, "deny",
         "bad_signature", request={"method": "PUT"})
    call("TN3", "The path sent is not the one the turn signature was made over.", s, e, "deny",
         "bad_signature", request={"path": "/v1/embeddings"})
    call("TN4", "The turn signature was made over another statement's jti (V3b's).", s, e, "deny",
         "bad_signature",
         turn=turn_for("TN4", stmt=s, env=e, run=RUN_1, signer="adam", prompt_jti=jti_of(pairs["V3b"][0])))
    call("TN5", "The turn signature's iat is 301 s before the verifier's clock (signed correctly).", s, e,
         "deny", "expired", turn=turn_for("TN5", stmt=s, env=e, run=RUN_1, signer="adam", iat=NOW - 301))
    call("TN6", "On the device path, a turn signature by a device certificate nobody registered.", None, env5,
         "deny", "unknown_key",
         turn=turn_for("TN6", stmt=None, env=env5, run=RUN_1, signer="device-turn-unregistered"))
    call("TN7", "A turn signature by an adam leaf that is on the CRL.", s, e, "deny", "revoked",
         turn=turn_for("TN7", stmt=s, env=e, run=RUN_1, signer="adam-revoked"))
    call("TN8", "A turn signature by an orchestrator leaf (prompt-signing EKU, the orchestrator's URI SAN).",
         s, e, "deny", "bad_chain", turn=turn_for("TN8", stmt=s, env=e, run=RUN_1, signer="orchestrator"))
    th, tp, ts = turn_for("TN9", stmt=s, env=e, run=RUN_1, signer="adam").split(".")
    call("TN9", "One changed byte of the turn signature's signature.", s, e, "deny", "bad_signature",
         turn=th + "." + tp + "." + tamper_b64u(ts, 10))
    call("TN10", "No turn signature.", s, e, "deny", "missing", turn=None)
    call("TN11", "On the device path, a turn signed under the person's prompt-signing certificate (the "
                 "wrong use).", None, env5, "deny", "bad_chain",
         turn=turn_for("TN11", stmt=None, env=env5, run=RUN_1, signer="person-ed25519"))
    call("TN12", "On the cloud path, a turn signature under a device's turn certificate (the cloud path "
                 "takes cloud adam's, from the workload intermediate).", s, e, "deny", "bad_chain",
         turn=turn_for("TN12", stmt=s, env=e, run=RUN_1, signer="device-turn"))
    call("TN13", "A turn signature whose (kid, nonce) the verifier has already seen.", s, e, "deny",
         "replayed", {"seen": [{"kind": "turn", "kid": kid["adam"], "nonce": turn_nonce("TN13"),
                                "run": RUN_1}]})
    call("TN14", "On the device path, a turn signature made for run-test-0001 on a call of run-test-0002: "
                 "the rebuild uses X-Run-Id.", None, env5, "deny", "bad_signature", {"run_id": RUN_2},
         turn=turn_for("TN14", stmt=None, env=env5, run=RUN_1, signer="device-turn"))

    def turn_vector(cid: str, carrier: str, signer: str) -> dict:
        case = next(k for k in calls if k["id"] == cid)
        turn = case["headers"][TURN_HEADER]
        th, tp, _ = turn.split(".")
        prompt_jti = (jti_of(case["headers"]["Prompt-Statement"]) if "Prompt-Statement" in case["headers"]
                      else nonce_of(case["headers"]["Prompt-User-Signature"]))
        binding = turn_binding(run=RUN_1, method=case["request"]["method"], path=case["request"]["path"],
                               body=case["request"]["body"].encode("utf-8"), prompt_jti=prompt_jti)
        return {"call": cid, "path": carrier, "signer": signer, "kid": kid[signer],
                "request": case["request"], "protected_header_jcs": b64u_decode(th).decode("ascii"),
                "payload_jcs": b64u_decode(tp).decode("utf-8"), "binding_jcs": binding.decode("utf-8"),
                "signing_input": f"{th}.{tp}.{b64u(binding)}", "turn_signature": turn}

    write_json(out / "v7-turn-signature.json", {
        "test_only": True,
        "vector": "V7",
        "description": "The turn signature: adam's signature of one model request, a compact JWS "
                       "header.payload.signature with the header {alg, kid} and the payload {iat, nonce}. "
                       "The signed bytes are BASE64URL(header) '.' BASE64URL(payload) '.' BASE64URL(binding), "
                       "where the binding is the RFC 8785 form of {body_sha256, method, path, prompt_jti, "
                       "run}: the verifier rebuilds it from the request, X-Run-Id and the prompt headers, "
                       "so the third segment is never on the wire. V7a is cloud adam's (workload "
                       "intermediate), V7b the device adam's (devices intermediate). Ed25519 is "
                       "deterministic: exact bytes.",
        "keys": {
            "V7a": {"leaf": "adam (V1)", "kid": kid["adam"], "seed_hex": seed("adam leaf").hex()},
            "V7b": {"leaf": "device-turn (V1)", "kid": kid["device-turn"], "owner": ALICE, "use": "turn",
                    "seed_hex": seed("device turn key").hex()},
        },
        "header": TURN_HEADER,
        "vectors": {"V7a": turn_vector("V2+V3a", "cloud", "adam"), "V7b": turn_vector("D1", "device", "device-turn")},
    })

    # ---- the unsigned paths (rows 27 and 30): path order, the injector's lease, the bearer, the continuation ----
    def san_of(leaf: str) -> dict:
        sub, kind, device = LEAF_SAN[leaf]
        return {"sub": sub, "kind": kind, "device": device}

    CNOW = NOW
    def step_signed(leaf: str, run: str, at: int) -> dict:
        return {"step": "signed", "leaf": leaf, "run": run, "at": at}

    def step_unsigned(sub: str, azp: str, device: str, run: str, at: int, expect: str, reason: str | None = None) -> dict:
        e = {"result": expect}
        if reason:
            e["reason"] = reason
        if expect == "allow" and azp in SIGNING_CLIENTS:
            e["x_signed"] = False
        return {"step": "unsigned", "token": {"sub": sub, "azp": azp, "device": device}, "run": run, "at": at, "expect": e}

    RUN_A, RUN_B = "run-test-0101", "run-test-0102"
    D_DESK, D_PHONE, D_WEB = "dev-test-ed25519", "dev-test-p256", "dev-test-web"
    cont_cases = [
        {"id": "C1", "description": "A desktop's run started signed; an hour later an unsigned call with the person's own "
         "token: same person, same desktop, the switch on. Allowed, marked x-signed false.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - 3600),
                                       step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW, "allow")]},
        {"id": "C2", "description": "Exactly 24 hours after the last signed call: still allowed.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - CONTINUATION_WINDOW),
                                       step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW, "allow")]},
        {"id": "C3", "description": "An unsigned call does not extend the window: the first (80000 s after the signed call) "
         "is allowed, the second (87000 s after it) is not.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - 80000),
                                       step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW, "allow"),
                                       step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW + 7000, "deny", "window_closed")]},
        {"id": "C4", "description": "A later signed call does extend it: signed at -160000 s and at -80000 s, an unsigned "
         "call now is 80000 s after the last signed call: allowed.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - 160000),
                                       step_signed("person-ed25519", RUN_A, CNOW - 80000),
                                       step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW, "allow")]},
        {"id": "B1", "description": "A client that does not sign (azp not in the signing clients) with its own token: allowed "
         "on the bearer path with no run record and no check, as today.",
         "idp_allows": False, "steps": [step_unsigned(ALICE, "external-client", D_DESK, RUN_B, CNOW, "allow")]},
        {"id": "CN1", "description": "An unsigned call with a fresh run id: no signed start.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - 60),
                                       step_unsigned(ALICE, "another-direct", D_DESK, RUN_B, CNOW, "deny", "no_signed_start")]},
        {"id": "CN2", "description": "A phone's token with no signature, on a run that started signed on the phone.",
         "idp_allows": True, "steps": [step_signed("person-p256", RUN_A, CNOW - 60),
                                       step_unsigned(ALICE, "another-store", D_PHONE, RUN_A, CNOW, "deny", "not_desktop")]},
        {"id": "CN3", "description": "The web's token with no signature, on a run that started signed in the browser.",
         "idp_allows": True, "steps": [step_signed("person-web", RUN_A, CNOW - 60),
                                       step_unsigned(ALICE, "another-web", D_WEB, RUN_A, CNOW, "deny", "not_desktop")]},
        {"id": "CN4", "description": "A phone's token with no signature and no signed start at all.",
         "idp_allows": True, "steps": [step_unsigned(ALICE, "another-store", D_PHONE, RUN_B, CNOW, "deny", "no_signed_start")]},
        {"id": "CN5", "description": "Another person's token on the run.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - 60),
                                       step_unsigned(BOB, "another-direct", D_DESK, RUN_A, CNOW, "deny", "not_owner")]},
        {"id": "CN6", "description": "The right person on another desktop.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - 60),
                                       step_unsigned(ALICE, "another-direct", "dev-test-other", RUN_A, CNOW, "deny", "other_device")]},
        {"id": "CN7", "description": "One second past 24 hours after the last signed call.",
         "idp_allows": True, "steps": [step_signed("person-ed25519", RUN_A, CNOW - CONTINUATION_WINDOW - 1),
                                       step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW, "deny", "window_closed")]},
        {"id": "CN8", "description": "Everything holds but the person's switch for that desktop is off.",
         "idp_allows": False, "steps": [step_signed("person-ed25519", RUN_A, CNOW - 60),
                                        step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW, "deny", "not_allowed")]},
        {"id": "CN9", "description": "Order: a phone's run and another person's token: `not_desktop` is answered before `not_owner`.",
         "idp_allows": True, "steps": [step_signed("person-p256", RUN_A, CNOW - 60),
                                       step_unsigned(BOB, "another-store", D_PHONE, RUN_A, CNOW, "deny", "not_desktop")]},
        {"id": "CN10", "description": "Order: the window closed and the switch off: `window_closed` is answered before `not_allowed`.",
         "idp_allows": False, "steps": [step_signed("person-ed25519", RUN_A, CNOW - CONTINUATION_WINDOW - 1),
                                        step_unsigned(ALICE, "another-direct", D_DESK, RUN_A, CNOW, "deny", "window_closed")]},
    ]
    path_cases = []
    def pcase(pid, desc, headers, injector, bearer, expect):
        path_cases.append({"id": pid, "description": desc, "present": headers, "injector_token": injector,
                           "bearer": bearer, "expect": expect})
    sigs = ["Prompt-Statement", "Prompt-User-Signature", TURN_HEADER]
    pcase("P1", "A statement alone.", ["Prompt-Statement"], False, False, "signed")
    pcase("P2", "An envelope alone.", ["Prompt-User-Signature"], False, False, "signed")
    pcase("P3", "A turn signature alone.", [TURN_HEADER], False, False, "signed")
    pcase("P4", "Every signature header, the injector's token and a bearer: the signed path, never a fall through.",
          sigs, True, True, "signed")
    pcase("P5", "A signature header and a bearer token: signed (stripping the signatures is not a way around them).",
          ["Prompt-User-Signature"], False, True, "signed")
    pcase("P6", "The injector's token alone.", [], True, False, "injector")
    pcase("P7", "The injector's token and a bearer token: the injector first.", [], True, True, "injector")
    pcase("P8", "A bearer token alone.", [], False, True, "bearer")
    pcase("P9", "Nothing.", [], False, False, "refused")
    injector_cases = [
        {"id": "I1", "description": "The injector with a live lease of a run that never signed.",
         "lease": {"live": True, "signed": False}, "expect": {"result": "allow"}},
        {"id": "I2", "description": "The injector with the lease of a run that started signed (row 27): a cloud run never goes unsigned.",
         "lease": {"live": True, "signed": True}, "expect": {"result": "deny", "reason": "signed_run"}},
        {"id": "I3", "description": "The injector with no live lease.",
         "lease": {"live": False, "signed": False}, "expect": {"result": "deny", "reason": "no_lease"}},
    ]
    write_json(out / "v9-paths-and-continuation.json", {
        "test_only": True,
        "vector": "V9",
        "description": "Which path a call takes (Authorino's order: signed, injector, bearer, refused), the injector's "
                       "lease (rows 27) and the continuation of a signed run without a signature (row 30). Not about "
                       "bytes: about the rules. A `path` case lists the headers and tokens a call carries. An "
                       "`injector` case is the lease the broker holds for the run. A `continuation` case is a list "
                       "of steps on one run, in order: a `signed` step is a signed call by the named leaf (the "
                       "first one of a run records the run: the person, the kind and the device from the leaf's URI "
                       "SAN, `last_signed_at`; a later one updates `last_signed_at`), an `unsigned` step is a call "
                       "with the person's token (`sub`, `azp`, `device`, the last proven by DPoP) at time `at`. "
                       "`idp_allows` is another-idp's `continuationAllowed(sub, device)`. Checks, in this order, "
                       "each with its reason: a record exists (`no_signed_start`); kind is `desktop` (`not_desktop`); "
                       "same `sub` (`not_owner`); same device (`other_device`); at most 86400 s after "
                       "`last_signed_at` (`window_closed`); `idp_allows` (`not_allowed`). A client that does not "
                       "sign is allowed with none of them. An unsigned call never changes the record.",
        "config": {"signing_clients": SIGNING_CLIENTS, "continuation_window_s": CONTINUATION_WINDOW,
                   "kinds": KINDS, "signature_headers": sigs,
                   "continuation_kind": "desktop"},
        "leaves": {leaf: san_of(leaf) for leaf in ("person-ed25519", "person-p256", "person-web")},
        "paths": path_cases,
        "injector": injector_cases,
        "continuation": cont_cases,
    })

    write_json(out / "calls.json", {
        "test_only": True,
        "description": "Each case is the headers of one model call, the request they cover (method, path, "
                       "body), what the verifier knows besides (context_defaults, overridden by the case's "
                       "context; `registry_patch` replaces a registry entry's chain) and the answer it must "
                       "give. The reason is for the log, never the response. A case with a Prompt-Statement is "
                       "the cloud path, one without is the device path; every case but TN10 carries a "
                       "Turn-Signature.",
        "context_defaults": {"now": NOW, "run_id": RUN_1, "run_person": ALICE,
                             "crl_fetched_at": CRL_LAST_UPDATE, "seen": []},
        "config": {
            "gateway_aud": GATEWAY_AUD,
            "api_aud": APP_AUD,
            "orchestrator_uri_san": ORCHESTRATOR_SAN,
            "adam_uri_san": ADAM_SAN,
            "person_san_prefix": PERSON_SAN_PREFIX,
            "person_kinds": KINDS,
            "eku_prompt": OID_PROMPT,
            "eku_turn": OID_TURN,
            "signing_clients": SIGNING_CLIENTS,
            "person_algs": ["EdDSA", "ES256"],
            "envelope_window_s": {"before": 300, "after": 60},
            "statement_iat_skew_s": 60,
            "statement_max_lifetime_s": 86400,
            "crl_max_age_s": 7200,
            "replay_keep_s": 90000,
            "device_envelope_max_lifetime_s": DEVICE_ENVELOPE_LIFETIME,
            "turn_window_s": {"before": 300, "after": 60},
            "turn_replay_keep_s": 600,
        },
        "key_registry": registry,
        "cases": calls,
    })


def header_sizes(calls: dict) -> dict:
    """The bytes of the signature header lines of the honest cases: `Name: value` and its CRLF."""
    sizes = {}
    for case in calls["cases"]:
        if case["id"] in ("V2+V3a", "V3c", "V4", "D1", "D2"):
            lines = {k: len(k) + 2 + len(v) + 2 for k, v in case["headers"].items()}
            sizes[case["id"]] = {**lines, "total": sum(lines.values())}
    return sizes


def main() -> int:
    if len(sys.argv) > 1 and sys.argv[1] == "--sizes":
        print(json.dumps(header_sizes(json.loads((HERE / "calls.json").read_text())), indent=2))
        return 0
    if len(sys.argv) > 1 and sys.argv[1] == "--check":
        with tempfile.TemporaryDirectory() as tmp:
            build(Path(tmp))
            drift = []
            for path in sorted(Path(tmp).rglob("*")):
                if path.is_dir():
                    continue
                rel = path.relative_to(tmp)
                if rel.name in ("v4-envelope-es256.json", "v6-device-envelope-es256.json", "v8-web-envelope-es256.json"):
                    continue  # ECDSA: compared by verifying, not by bytes
                mine = HERE / rel
                if not mine.exists() or not filecmp.cmp(path, mine, shallow=False):
                    drift.append(str(rel))
            stale = [str(p.relative_to(HERE)) for p in sorted(HERE.rglob("*"))
                     if p.is_file() and p.name != "generate.py" and p.name != "README.md"
                     and not (Path(tmp) / p.relative_to(HERE)).exists()]
            if drift or stale:
                print("drift: " + ", ".join(drift) + (" | not written any more: " + ", ".join(stale) if stale else ""),
                      file=sys.stderr)
                return 1
            print("ok: the committed vectors are what generate.py writes")
            return 0
    build(HERE)
    print(f"wrote the vectors under {HERE}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
