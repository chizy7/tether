#!/usr/bin/env python3
"""Test vectors for the signatures of proto/remote.proto: what a phone signs
when it answers an ask, halts a run or resumes one. docs/REMOTE.md, "Signed
bytes", is the specification; this is a second implementation of it, apart
from the link's Rust and the app's Swift, which both test against the file
this writes.

    python3 scripts/remote_vectors.py           check proto/remote-vectors.json
    python3 scripts/remote_vectors.py --write   write it

Needs the `cryptography` package. The check recomputes every vector's bytes
and hash from its fields and verifies every signature with the public keys
in the file, so it holds for a file written by any implementation.
"""

import hashlib
import json
import struct
import sys
from pathlib import Path

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, ed25519
from cryptography.hazmat.primitives.asymmetric.utils import (
    Prehashed,
    decode_dss_signature,
    encode_dss_signature,
)

out = Path(__file__).resolve().parent.parent / "proto" / "remote-vectors.json"

PREFIX = b"tether-remote-v1/"
P256 = "ECDSA_P256_SHA256"
ED25519 = "ED25519"
# The order of the P-256 group, to keep `s` in its lower half.
P256_ORDER = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551

# Test keys, and nothing else: they are public by being here.
P256_SECRET = bytes(range(0x01, 0x21))
ED25519_SEED = bytes(range(0x80, 0xA0))


def string(value):
    data = value.encode()
    return struct.pack(">I", len(data)) + data


def byte_field(value):
    return struct.pack(">I", len(value)) + value


def boolean(value):
    return b"\x01" if value else b"\x00"


def u64(value):
    return struct.pack(">Q", value)


def i64(value):
    return struct.pack(">q", value)


def signed_bytes(kind, fields):
    """`SignedBytes(kind, fields)` of docs/REMOTE.md."""
    head = PREFIX + kind.encode() + b"\x00"
    nonce = bytes.fromhex(fields["nonce"])
    if kind == "answer":
        return (
            head
            + string(fields["run_id"])
            + u64(fields["subject_seq"])
            + boolean(fields["allow"])
            + string(fields["note"])
            + string(fields["device_id"])
            + byte_field(nonce)
        )
    if kind == "halt":
        return (
            head
            + string(fields["run_id"])
            + string(fields["reason"])
            + string(fields["device_id"])
            + i64(fields["issued_at_unix"])
            + byte_field(nonce)
        )
    if kind == "resume":
        inner = fields["answer_signature"]
        tail = b"\x00" if inner is None else b"\x01" + byte_field(bytes.fromhex(inner))
        return (
            head
            + string(fields["run_id"])
            + string(fields["device_id"])
            + i64(fields["issued_at_unix"])
            + byte_field(nonce)
            + tail
        )
    sys.exit(f"unknown kind {kind!r}")


def p256_key():
    return ec.derive_private_key(int.from_bytes(P256_SECRET, "big"), ec.SECP256R1())


def ed25519_key():
    return ed25519.Ed25519PrivateKey.from_private_bytes(ED25519_SEED)


def keys():
    p256_public = (
        p256_key()
        .public_key()
        .public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)
    )
    ed25519_public = (
        ed25519_key()
        .public_key()
        .public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    )
    return {
        P256: {"private_key": P256_SECRET.hex(), "public_key": p256_public.hex()},
        ED25519: {"private_key": ED25519_SEED.hex(), "public_key": ed25519_public.hex()},
    }


def sign(digest):
    """Both signatures over the SHA-256 of the signed bytes."""
    # RFC 6979, so the file comes out the same every time it is written.
    der = p256_key().sign(digest, ec.ECDSA(Prehashed(hashes.SHA256()), deterministic_signing=True))
    r, s = decode_dss_signature(der)
    if s > P256_ORDER // 2:
        s = P256_ORDER - s
    return {
        P256: encode_dss_signature(r, s).hex(),
        ED25519: ed25519_key().sign(digest).hex(),
    }


def verify(public, digest, signatures):
    p256_public = ec.EllipticCurvePublicKey.from_encoded_point(
        ec.SECP256R1(), bytes.fromhex(public[P256]["public_key"])
    )
    p256_public.verify(
        bytes.fromhex(signatures[P256]), digest, ec.ECDSA(Prehashed(hashes.SHA256()))
    )
    ed25519_public = ed25519.Ed25519PublicKey.from_public_bytes(
        bytes.fromhex(public[ED25519]["public_key"])
    )
    ed25519_public.verify(bytes.fromhex(signatures[ED25519]), digest)


def vector(name, kind, fields):
    data = signed_bytes(kind, fields)
    digest = hashlib.sha256(data).digest()
    return {
        "name": name,
        "kind": kind,
        "fields": fields,
        "signed_bytes": data.hex(),
        "sha256": digest.hex(),
        "signatures": sign(digest),
    }


def build():
    run = "run_1796515200000_0"
    device = "test-device"
    answer_allow = vector(
        "answer_allow",
        "answer",
        {
            "run_id": run,
            "subject_seq": 15,
            "allow": True,
            "note": "",
            "device_id": device,
            "nonce": bytes(range(0x00, 0x10)).hex(),
        },
    )
    vectors = [
        answer_allow,
        # A seq past 32 bits, and a note that is longer in bytes than in
        # characters.
        vector(
            "answer_deny_with_note",
            "answer",
            {
                "run_id": run,
                "subject_seq": 2**32 + 15,
                "allow": False,
                "note": "Not on main. Déjà vu ✓",
                "device_id": device,
                "nonce": bytes(range(0x10, 0x20)).hex(),
            },
        ),
        vector(
            "halt",
            "halt",
            {
                "run_id": run,
                "reason": "wrong branch",
                "device_id": device,
                "issued_at_unix": 1796515200,
                "nonce": bytes(range(0x20, 0x30)).hex(),
            },
        ),
        # The link refuses this time; the bytes are still defined.
        vector(
            "halt_negative_time_empty_reason",
            "halt",
            {
                "run_id": run,
                "reason": "",
                "device_id": device,
                "issued_at_unix": -1,
                "nonce": bytes(range(0x30, 0x40)).hex(),
            },
        ),
        vector(
            "resume",
            "resume",
            {
                "run_id": run,
                "device_id": device,
                "issued_at_unix": 1796515260,
                "nonce": bytes(range(0x40, 0x50)).hex(),
                "answer_signature": None,
            },
        ),
    ]
    # Resume with an inline Answer: the inner signature is `answer_allow`'s,
    # once for each algorithm, since the two differ in length.
    for alg, nonce in ((P256, 0x50), (ED25519, 0x60)):
        vectors.append(
            vector(
                f"resume_with_answer_{alg.lower()}",
                "resume",
                {
                    "run_id": run,
                    "device_id": device,
                    "issued_at_unix": 1796515260,
                    "nonce": bytes(range(nonce, nonce + 0x10)).hex(),
                    "answer_signature": answer_allow["signatures"][alg],
                },
            )
        )
    return {
        "about": (
            "Test vectors for SignedBytes in proto/remote.proto 0.2.0, written by "
            "scripts/remote_vectors.py. The specification is docs/REMOTE.md, "
            "'Signed bytes'. Every value that is bytes is lowercase hex."
        ),
        "protocol_version": "0.2.0",
        "prefix": PREFIX.decode(),
        "encoding": {
            "string": "4-byte big-endian length, then UTF-8",
            "bytes": "4-byte big-endian length, then the bytes",
            "bool": "one byte, 00 or 01",
            "uint64": "8 bytes big-endian",
            "int64": "8 bytes big-endian, two's complement",
        },
        "field_order": {
            "answer": ["run_id", "subject_seq", "allow", "note", "device_id", "nonce"],
            "halt": ["run_id", "reason", "device_id", "issued_at_unix", "nonce"],
            "resume": [
                "run_id",
                "device_id",
                "issued_at_unix",
                "nonce",
                "answer_signature: one byte 01 then the bytes field when set, else one byte 00",
            ],
        },
        "keys": {
            "about": (
                "Test keys only. ECDSA_P256_SHA256: private_key is the 32-byte "
                "scalar, public_key is SEC1 uncompressed. ED25519: private_key is "
                "the 32-byte seed, public_key is 32 bytes."
            ),
            **keys(),
        },
        "signatures": {
            "about": (
                "Each signature is over the 32 bytes of sha256. "
                "ECDSA_P256_SHA256: ECDSA with that hash as the digest, which is "
                "ECDSA-with-SHA-256 over signed_bytes; DER-encoded, made with RFC "
                "6979 nonces and s in the lower half. A signer that uses random "
                "nonces, as the Secure Enclave does, will not reproduce these "
                "bytes: check that the given signature verifies and that your own "
                "does. ED25519: the 64-byte signature of the 32-byte hash as the "
                "message; reproducible."
            ),
        },
        "vectors": vectors,
    }


def check():
    if not out.exists():
        sys.exit(f"{out} is missing; write it with --write")
    file = json.loads(out.read_text())
    public = {alg: file["keys"][alg] for alg in (P256, ED25519)}
    for case in file["vectors"]:
        name = case["name"]
        data = signed_bytes(case["kind"], case["fields"])
        if data.hex() != case["signed_bytes"]:
            sys.exit(f"{name}: signed_bytes is not what its fields encode to")
        digest = hashlib.sha256(data).digest()
        if digest.hex() != case["sha256"]:
            sys.exit(f"{name}: sha256 is not the hash of signed_bytes")
        try:
            verify(public, digest, case["signatures"])
        except InvalidSignature:
            sys.exit(f"{name}: a signature does not verify")
    kinds = {case["kind"] for case in file["vectors"]}
    if kinds != {"answer", "halt", "resume"}:
        sys.exit(f"vectors cover {sorted(kinds)}, not answer, halt and resume")
    print(f"{out.name}: {len(file['vectors'])} vectors, bytes, hashes and signatures hold")


if "--write" in sys.argv[1:]:
    out.write_text(json.dumps(build(), indent=2, ensure_ascii=False) + "\n")
    print(f"wrote {out}")
else:
    check()
