#!/usr/bin/env python3
"""Test vectors for what a phone and the link say to each other before any
signature: the pairing offer's text, the Noise handshake, the pairing code,
how a Frame is cut into transport messages, and a sealed push. It also
holds messages from a link newer than the reader, with values the reader
does not know. docs/REMOTE.md, "Sessions", "Pairing", "Push encryption" and
"Unknown values", is the specification; this is a second implementation of it, apart from the link's
Rust (which uses the `snow` and `hpke` crates) and the app's Swift, which
both test against the file this writes.

    python3 scripts/remote_session_vectors.py           check proto/remote-session-vectors.json
    python3 scripts/remote_session_vectors.py --write   write it

Needs the `cryptography` package, for X25519, ChaCha20-Poly1305 and P-256
only: Noise and HPKE are worked out here from their specifications. Every
key is fixed, so the file comes out the same every time, and the check is
that it is what this script would write. Both sides of each handshake are
run, and the push is opened as well as sealed.
"""

import base64
import hashlib
import hmac
import json
import struct
import sys
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.x25519 import X25519PrivateKey, X25519PublicKey
from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305

out = Path(__file__).resolve().parent.parent / "proto" / "remote-session-vectors.json"

PROTOCOL_VERSION = "0.5.0"
# What the phone of the recorded sessions says in its Hello. It is a 0.2.1
# phone and stays one: a 0.3 link serves it, and the sealed bytes of every
# session here are the ones the file has had since 0.2.1.
HELLO_VERSION = "0.2.1"
NOISE_NAME = b"Noise_XX_25519_ChaChaPoly_SHA256"
PROLOGUE = b"tether-remote-v1/noise"
CODE_LABEL = b"tether-remote-v1/code"
PUSH_INFO = b"tether-remote-v1/push"
OFFER_PREFIX = "tether://pair#"
# The most plaintext in one transport message: a Noise message holds 65535
# bytes and ends with a 16-byte tag.
CHUNK = 65535 - 16

# Test keys, and nothing else: they are public by being here. The ranges
# 01..20 and 80..9f are the signing keys of remote-vectors.json.
PHONE_STATIC = bytes(range(0x20, 0x40))
PHONE_EPHEMERAL = bytes(range(0x40, 0x60))
LINK_STATIC = bytes(range(0x60, 0x80))
LINK_EPHEMERAL = bytes(range(0xA0, 0xC0))
PUSH_RECIPIENT = bytes(range(0xC0, 0xE0))
PUSH_EPHEMERAL = bytes(range(0xE0, 0x100))
P256_SECRET = bytes(range(0x01, 0x21))


def sha256(data):
    return hashlib.sha256(data).digest()


def hmac256(key, data):
    return hmac.new(key, data, hashlib.sha256).digest()


def x25519_public(private):
    return (
        X25519PrivateKey.from_private_bytes(private)
        .public_key()
        .public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    )


def x25519(private, public):
    return X25519PrivateKey.from_private_bytes(private).exchange(
        X25519PublicKey.from_public_bytes(public)
    )


# ---------- protobuf, as much of it as these messages need ----------
# Fields in number order, and a field at its default left out: what prost
# and swift-protobuf both write.


def varint(value):
    value &= (1 << 64) - 1
    data = b""
    while True:
        low = value & 0x7F
        value >>= 7
        if value:
            data += bytes([low | 0x80])
        else:
            return data + bytes([low])


def number(field, value):
    return varint(field << 3) + varint(value) if value else b""


def blob(field, value):
    return varint(field << 3 | 2) + varint(len(value)) + value if value else b""


def text(field, value):
    return blob(field, value.encode())


def message(field, value):
    """A message field that is set, which is written even when empty."""
    return varint(field << 3 | 2) + varint(len(value)) + value


def pair_offer(fields):
    return (
        text(1, fields["relay_url"])
        + text(2, fields["link_device_id"])
        + blob(3, bytes.fromhex(fields["link_static_pubkey"]))
        + text(4, fields["offer_token"])
        + text(5, fields["host_name"])
    )


def pair_request(fields):
    return (
        text(1, fields["offer_token"])
        + text(2, fields["device_id"])
        + blob(3, bytes.fromhex(fields["device_static_pubkey"]))
        + number(4, {"ECDSA_P256_SHA256": 1, "ED25519": 2}[fields["signing_alg"]])
        + blob(5, bytes.fromhex(fields["device_signing_pubkey"]))
        + blob(6, bytes.fromhex(fields["device_push_pubkey"]))
        + text(7, fields["device_name"])
        + text(8, fields["platform"])
    )


def frame(frame_id, body_field, body):
    """A Frame: `body_field` is 2 for a Request, 3 a Response, 4 a Push."""
    return number(1, frame_id) + message(body_field, body)


def packet(handshake=b"", transport=()):
    return blob(1, handshake) + b"".join(message(2, piece) for piece in transport)


# ---------- Noise, revision 34 ----------


def hkdf2(chaining_key, material):
    temp = hmac256(chaining_key, material)
    first = hmac256(temp, b"\x01")
    return first, hmac256(temp, first + b"\x02")


class Cipher:
    def __init__(self, key=None):
        self.key = key
        self.n = 0

    def nonce(self):
        return b"\x00" * 4 + struct.pack("<Q", self.n)

    def seal(self, ad, plain):
        if self.key is None:
            return plain
        sealed = ChaCha20Poly1305(self.key).encrypt(self.nonce(), plain, ad)
        self.n += 1
        return sealed

    def open(self, ad, sealed):
        if self.key is None:
            return sealed
        plain = ChaCha20Poly1305(self.key).decrypt(self.nonce(), sealed, ad)
        self.n += 1
        return plain


class Handshake:
    """One side of XX:  -> e   <- e, ee, s, es   -> s, se"""

    def __init__(self, initiator, static, ephemeral):
        self.initiator = initiator
        self.s = static
        self.e = ephemeral
        self.rs = None
        self.re = None
        # The name is exactly 32 bytes, so it is the first hash as it is.
        assert len(NOISE_NAME) == 32
        self.h = NOISE_NAME
        self.ck = NOISE_NAME
        self.cipher = Cipher()
        self.mix_hash(PROLOGUE)
        self.step = 0

    def mix_hash(self, data):
        self.h = sha256(self.h + data)

    def mix_key(self, material):
        self.ck, key = hkdf2(self.ck, material)
        self.cipher = Cipher(key)

    def seal(self, plain):
        sealed = self.cipher.seal(self.h, plain)
        self.mix_hash(sealed)
        return sealed

    def open(self, sealed):
        plain = self.cipher.open(self.h, sealed)
        self.mix_hash(sealed)
        return plain

    def dh(self, token):
        """The secret for `ee`, `es` or `se`: the first letter is the
        initiator's key, the second the responder's."""
        mine, theirs = (token[0], token[1]) if self.initiator else (token[1], token[0])
        private = self.e if mine == "e" else self.s
        public = self.re if theirs == "e" else self.rs
        self.mix_key(x25519(private, public))

    def write(self, payload):
        self.step += 1
        data = b""
        if self.step in (1, 2):
            public = x25519_public(self.e)
            self.mix_hash(public)
            data += public
        if self.step == 2:
            self.dh("ee")
        if self.step in (2, 3):
            data += self.seal(x25519_public(self.s))
            self.dh("es" if self.step == 2 else "se")
        return data + self.seal(payload)

    def read(self, data):
        self.step += 1
        if self.step in (1, 2):
            self.re, data = data[:32], data[32:]
            self.mix_hash(self.re)
        if self.step == 2:
            self.dh("ee")
        if self.step in (2, 3):
            # A static key is sealed once a key is set, which it is by now.
            size = 32 + 16
            self.rs, data = self.open(data[:size]), data[size:]
            self.dh("es" if self.step == 2 else "se")
        return self.open(data)

    def split(self):
        """The two transport ciphers, the initiator's sending one first."""
        first, second = hkdf2(self.ck, b"")
        return Cipher(first), Cipher(second)


def seal_frame(cipher, plain):
    """A Frame's bytes as transport messages. An empty Frame is still one
    message, so there is something to authenticate."""
    pieces = [plain[at : at + CHUNK] for at in range(0, len(plain), CHUNK)] or [b""]
    return [cipher.seal(b"", piece) for piece in pieces]


def pairing_code(handshake_hash):
    number_ = int.from_bytes(sha256(CODE_LABEL + handshake_hash)[:4], "big")
    return f"{number_ % 1_000_000:06}"


# ---------- HPKE, RFC 9180, base mode ----------
# DHKEM(X25519, HKDF-SHA256) 0x0020, HKDF-SHA256 0x0001, ChaCha20-Poly1305 0x0003.

KEM_SUITE = b"KEM" + struct.pack(">H", 0x0020)
HPKE_SUITE = b"HPKE" + struct.pack(">HHH", 0x0020, 0x0001, 0x0003)


def labeled_extract(suite, salt, label, material):
    return hmac256(salt, b"HPKE-v1" + suite + label + material)


def labeled_expand(suite, key, label, info, length):
    # One block of HKDF-Expand: nothing here is longer than a hash.
    assert length <= 32
    labeled = struct.pack(">H", length) + b"HPKE-v1" + suite + label + info
    return hmac256(key, labeled + b"\x01")[:length]


def hpke_key(shared_point, encapsulated, recipient_public, info):
    """The AEAD key and nonce of a context's first message."""
    extracted = labeled_extract(KEM_SUITE, b"", b"eae_prk", shared_point)
    shared = labeled_expand(
        KEM_SUITE, extracted, b"shared_secret", encapsulated + recipient_public, 32
    )
    context = (
        b"\x00"
        + labeled_extract(HPKE_SUITE, b"", b"psk_id_hash", b"")
        + labeled_extract(HPKE_SUITE, b"", b"info_hash", info)
    )
    secret = labeled_extract(HPKE_SUITE, shared, b"secret", b"")
    key = labeled_expand(HPKE_SUITE, secret, b"key", context, 32)
    nonce = labeled_expand(HPKE_SUITE, secret, b"base_nonce", context, 12)
    return key, nonce


def hpke_seal(ephemeral, recipient_public, info, aad, plain):
    encapsulated = x25519_public(ephemeral)
    key, nonce = hpke_key(x25519(ephemeral, recipient_public), encapsulated, recipient_public, info)
    return encapsulated + ChaCha20Poly1305(key).encrypt(nonce, plain, aad)


def hpke_open(recipient, info, aad, sealed):
    encapsulated, ciphertext = sealed[:32], sealed[32:]
    key, nonce = hpke_key(
        x25519(recipient, encapsulated), encapsulated, x25519_public(recipient), info
    )
    return ChaCha20Poly1305(key).decrypt(nonce, ciphertext, aad)


# ---------- the vectors ----------


def key_pair(private):
    return {"private_key": private.hex(), "public_key": x25519_public(private).hex()}


def p256_public():
    key = ec.derive_private_key(int.from_bytes(P256_SECRET, "big"), ec.SECP256R1())
    return key.public_key().public_bytes(
        serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint
    )


OFFER = {
    "relay_url": "wss://relay.example.test",
    "link_device_id": "link_000102030405060708090a0b0c0d0e0f",
    "link_static_pubkey": x25519_public(LINK_STATIC).hex(),
    "offer_token": "offer-token-1",
    "host_name": "test-laptop",
}

REQUEST = {
    "offer_token": OFFER["offer_token"],
    "device_id": "test-device",
    "device_static_pubkey": x25519_public(PHONE_STATIC).hex(),
    "signing_alg": "ECDSA_P256_SHA256",
    "device_signing_pubkey": p256_public().hex(),
    "device_push_pubkey": x25519_public(PUSH_RECIPIENT).hex(),
    "device_name": "Test Phone",
    "platform": "ios",
}


def offer_vector():
    data = pair_offer(OFFER)
    return {
        "about": (
            "The text in the QR code: the prefix, then PairOffer as protobuf in "
            "base64url without padding."
        ),
        "fields": OFFER,
        "pair_offer": data.hex(),
        "text": OFFER_PREFIX + base64.urlsafe_b64encode(data).rstrip(b"=").decode(),
    }


def code_vectors():
    hashes = [bytes(32), bytes([5]) + bytes(31), bytes(range(32)), b"\xff" * 32]
    return [{"handshake_hash": h.hex(), "code": pairing_code(h)} for h in hashes]


def large_blob_frame():
    data = bytes(i % 251 for i in range(70_000))
    blob_message = (
        text(1, "blake3:" + "ab" * 32)
        + number(2, len(data))
        + blob(4, data)
        + text(5, "application/octet-stream")
    )
    return frame(7, 3, message(9, blob_message))


def session_vector(name, about, third_payload, frames):
    """Runs both sides of a handshake and then `frames`, in order."""
    phone = Handshake(True, PHONE_STATIC, PHONE_EPHEMERAL)
    link = Handshake(False, LINK_STATIC, LINK_EPHEMERAL)
    handshake = []
    for sender, receiver, who, payload in (
        (phone, link, "phone", b""),
        (link, phone, "link", b""),
        (phone, link, "phone", third_payload),
    ):
        sent = sender.write(payload)
        assert receiver.read(sent) == payload
        handshake.append(
            {
                "from": who,
                "payload": payload.hex(),
                "message": sent.hex(),
                "packet": packet(handshake=sent).hex(),
            }
        )
    assert phone.h == link.h and phone.ck == link.ck
    assert phone.rs == x25519_public(LINK_STATIC) and link.rs == x25519_public(PHONE_STATIC)

    # Each side has one cipher for sending and one for receiving.
    phone_sends, link_sends = phone.split()
    phone_receives, link_receives = link.split()[1], link.split()[0]
    transport = []
    for who, what, plain in frames:
        sending, receiving = (
            (phone_sends, link_receives) if who == "phone" else (link_sends, phone_receives)
        )
        messages = seal_frame(sending, plain)
        assert b"".join(receiving.open(b"", m) for m in messages) == plain
        whole = packet(transport=messages)
        entry = {"from": who, "about": what, "frame_bytes": len(plain)}
        if len(plain) <= 1024:
            entry |= {
                "frame": plain.hex(),
                "messages": [m.hex() for m in messages],
                "packet": whole.hex(),
            }
        else:
            # Too long to print: lengths and hashes, and `about` says how to
            # make the Frame.
            entry |= {
                "frame_sha256": sha256(plain).hex(),
                "message_bytes": [len(m) for m in messages],
                "messages_sha256": [sha256(m).hex() for m in messages],
                "packet_sha256": sha256(whole).hex(),
            }
        transport.append(entry)
    return {
        "name": name,
        "about": about,
        "handshake": handshake,
        "handshake_hash": phone.h.hex(),
        "pairing_code": pairing_code(phone.h),
        "transport": transport,
    }


def session_vectors():
    pair_result = frame(0, 4, message(6, number(1, 1)))
    hello = frame(
        1,
        2,
        message(1, text(1, HELLO_VERSION) + text(2, REQUEST["device_id"]) + text(3, "1.0.0")),
    )
    get_blob = frame(7, 2, message(9, text(1, "blake3:" + "ab" * 32) + number(3, 70_000)))
    return [
        session_vector(
            "pairing",
            (
                "A pairing: the payload of handshake message 3 is the PairRequest, "
                "and the first Frame after it is the link's PairResult."
            ),
            pair_request(REQUEST),
            [("link", "Frame id 0, Push.pair, accepted", pair_result)],
        ),
        session_vector(
            "session",
            (
                "A session after pairing: no handshake payloads. The transport "
                "entries are in the order they were sent; each direction counts "
                "its own messages from 0."
            ),
            b"",
            [
                ("phone", "Frame id 1, Request.hello", hello),
                ("phone", "Frame id 7, Request.get_blob, limit 70000", get_blob),
                (
                    "link",
                    (
                        "Frame id 7, Response.blob: hash 'blake3:' then 'ab' 32 times, "
                        "total_bytes 70000, offset 0, data 70000 bytes where byte i is "
                        "i mod 251, content_type 'application/octet-stream'. Longer than "
                        "one transport message holds, so it is cut in two."
                    ),
                    large_blob_frame(),
                ),
                (
                    "phone",
                    "A Frame with nothing set, which is no bytes: one message, the tag alone",
                    b"",
                ),
                ("link", "Frame id 0, Push.pair, accepted: after the cut Frame", pair_result),
            ],
        ),
    ]


def push_vectors():
    recipient_public = x25519_public(PUSH_RECIPIENT)
    ask = (
        text(1, "run_1796515200000_0")
        + number(2, 15)
        + text(3, "sandbox.exec")
        + text(4, "Run cargo test")
        + text(5, "2026-12-07T00:10:00Z")
    )
    cases = [
        ("ask", "ASK", 1, number(1, 1796515200) + number(2, 4) + message(3, ask)),
        # The fourth kind: no content, sent to wake the app.
        ("wake", "WAKE", 4, number(1, 1796515260) + number(2, 5) + message(6, b"")),
    ]
    vectors = []
    for name, kind, kind_number, plain in cases:
        aad = bytes([kind_number])
        sealed = hpke_seal(PUSH_EPHEMERAL, recipient_public, PUSH_INFO, aad, plain)
        assert hpke_open(PUSH_RECIPIENT, PUSH_INFO, aad, sealed) == plain
        vectors.append(
            {
                "name": name,
                "push_kind": kind,
                "aad": aad.hex(),
                "sealed_push": plain.hex(),
                "sealed": sealed.hex(),
            }
        )
    return vectors


# What a newer link might send: a number no enum of this version has, and a
# field no message of this version has.
UNKNOWN_ENUM = 42
UNKNOWN_FIELD = 15

RUN_ID = "run_1796515200000_0"

UNKNOWN_RUN = {
    "run_id": RUN_ID,
    "project_id": "tether",
    "agent": "fixer",
    "model": "claude-opus-5-5",
    "state": UNKNOWN_ENUM,
    "state_reason": "waiting for a reviewer",
    "started_at": "2026-12-07T00:00:00Z",
    "updated_at": "2026-12-07T00:04:10Z",
    "steps": 3,
    "last_seq": 21,
    "last_step": {
        "run_id": RUN_ID,
        "step": 3,
        "kind": UNKNOWN_ENUM,
        "title": "Hand the change to a reviewer",
        "tool_calls": 1,
        "cost_usd_micros": 4200,
        "cumulative_usd_micros": 18900,
        "tokens": 1310,
        "started_at": "2026-12-07T00:04:02Z",
        "duration_ms": 8000,
        "first_seq": 16,
        "last_seq": 21,
    },
    "pending_asks": 1,
    "sandbox": "process",
}

UNKNOWN_ASK = {
    "run_id": RUN_ID,
    "subject_seq": 15,
    "step": 2,
    "prompt": "Run cargo test?",
    "tool": "exec",
    "server": "sandbox",
    "args_json": '{"command":"cargo test"}',
    "rule": "ask-before-exec",
    "raised_at": "2026-12-07T00:00:00Z",
    "expires_at": "2026-12-07T00:10:00Z",
    "on_timeout": "halt",
    "status": UNKNOWN_ENUM,
    "nonce": bytes(range(0x10, 0x20)).hex(),
}

UNKNOWN_PUSH = {
    "sent_at_unix": 1796515320,
    "counter": 6,
    "unknown_field": UNKNOWN_FIELD,
    "unknown_field_bytes": (text(1, RUN_ID) + text(2, "fixer")).hex(),
}


def step_summary(fields):
    return (
        text(1, fields["run_id"])
        + number(2, fields["step"])
        + number(3, fields["kind"])
        + text(5, fields["title"])
        + number(7, fields["tool_calls"])
        + number(9, fields["cost_usd_micros"])
        + number(10, fields["cumulative_usd_micros"])
        + number(11, fields["tokens"])
        + text(12, fields["started_at"])
        + number(13, fields["duration_ms"])
        + number(14, fields["first_seq"])
        + number(15, fields["last_seq"])
    )


def run_summary(fields):
    return (
        text(1, fields["run_id"])
        + text(2, fields["project_id"])
        + text(3, fields["agent"])
        + text(4, fields["model"])
        + number(5, fields["state"])
        + text(6, fields["state_reason"])
        + text(7, fields["started_at"])
        + text(8, fields["updated_at"])
        + number(9, fields["steps"])
        + number(10, fields["last_seq"])
        + message(11, step_summary(fields["last_step"]))
        + number(13, fields["pending_asks"])
        + text(17, fields["sandbox"])
    )


def ask(fields):
    return (
        text(1, fields["run_id"])
        + number(2, fields["subject_seq"])
        + number(3, fields["step"])
        + text(4, fields["prompt"])
        + text(5, fields["tool"])
        + text(6, fields["server"])
        + text(7, fields["args_json"])
        + text(9, fields["rule"])
        + text(10, fields["raised_at"])
        + text(11, fields["expires_at"])
        + text(12, fields["on_timeout"])
        + number(14, fields["status"])
        + blob(16, bytes.fromhex(fields["nonce"]))
    )


def unknown_push(fields):
    return (
        number(1, fields["sent_at_unix"])
        + number(2, fields["counter"])
        + message(fields["unknown_field"], bytes.fromhex(fields["unknown_field_bytes"]))
    )


# The requests remote.proto 0.3.0 added, by the field of Request.kind each
# is, with the fields of each message in the order of their numbers. To a
# link from before 0.3 every one is a Request with no kind it knows.
STEERING = {
    "steer": (23, ["run_id", "text", "device_id", "issued_at_unix", "nonce", "signature"]),
    "amend": (
        21,
        ["run_id", "field", "to", "note", "device_id", "issued_at_unix", "nonce", "signature"],
    ),
    "fork": (20, ["run_id", "step", "note", "device_id", "issued_at_unix", "nonce", "signature"]),
    "launch": (
        22,
        ["project_id", "name", "task", "device_id", "issued_at_unix", "nonce", "signature"],
    ),
    # A Fork with `rerun` and `task`, which 0.5.0 added to the message.
    "fork_rerun": (
        20,
        [
            "run_id",
            "step",
            "note",
            "device_id",
            "issued_at_unix",
            "nonce",
            "signature",
            "rerun",
            "task",
        ],
    ),
}
STEERING_VECTORS = ("steer", "amend_max_usd", "fork", "launch", "fork_rerun")


def steering_request(kind, fields):
    """A `Request` holding one steering message."""
    arm, order = STEERING[kind]
    body = b""
    for at, name in enumerate(order, start=1):
        value = fields[name]
        if name in ("nonce", "signature"):
            body += blob(at, bytes.fromhex(value))
        elif isinstance(value, int):
            body += number(at, value)
        else:
            body += text(at, value)
    return message(arm, body)


def steering_vectors():
    """One `Request` for each steering message, with the fields and the
    P-256 signature of the vector of the same name in remote-vectors.json,
    which scripts/remote_vectors.py writes and has to have written first."""
    signed = json.loads((out.parent / "remote-vectors.json").read_text())["vectors"]
    by_name = {case["name"]: case for case in signed}
    vectors = []
    for name in STEERING_VECTORS:
        case = by_name.get(name)
        if case is None:
            sys.exit(f"remote-vectors.json has no vector {name}; run remote_vectors.py --write")
        kind = case["kind"]
        fields = {**case["fields"], "signature": case["signatures"]["ECDSA_P256_SHA256"]}
        arm, _ = STEERING[kind]
        about = (
            f"A Request whose kind is field {arm}, which remote.proto 0.3.0 "
            "added. A link from before 0.3 finds no kind set and answers "
            "UNSUPPORTED, and the phone says to update tether-link; it does "
            "not retry and does not take the request to have been done. "
            "fields is the message in that field, the vector "
            f"'{name}' of remote-vectors.json with its ECDSA_P256_SHA256 "
            "signature."
        )
        if kind == "fork_rerun":
            fields["rerun"] = True
            about = (
                "A Fork with rerun set and a task, fields 8 and 9, which "
                "remote.proto 0.5.0 added to the message. It is signed as the "
                "kind 'fork_rerun', which has the task in it, and not as 'fork'. "
                "A link from 0.3 or 0.4 does not have the two fields: it reads a "
                "plain Fork, checks the signature as 'fork', finds it does not "
                "hold and answers UNAUTHORIZED, so it never makes a plain fork "
                "where a rerun was asked for. The phone can tell beforehand: "
                "such a link sets RunSummary.rerunnable on no run. fields is the "
                f"message, the vector '{name}' of remote-vectors.json with its "
                "ECDSA_P256_SHA256 signature and with rerun, which the kind "
                "stands for and the signed bytes do not repeat."
            )
        vectors.append(
            {
                "name": f"request_{kind}",
                "message": "remote.Request",
                "about": about,
                "request_field": arm,
                "fields": fields,
                "protobuf": steering_request(kind, fields).hex(),
            }
        )
    return vectors


def unknown_value_vectors():
    push = unknown_push(UNKNOWN_PUSH)
    aad = bytes([UNKNOWN_ENUM])
    sealed = hpke_seal(PUSH_EPHEMERAL, x25519_public(PUSH_RECIPIENT), PUSH_INFO, aad, push)
    assert hpke_open(PUSH_RECIPIENT, PUSH_INFO, aad, sealed) == push
    return [
        {
            "name": "run_summary",
            "message": "remote.RunSummary",
            "about": (
                f"state is {UNKNOWN_ENUM} and last_step.kind is {UNKNOWN_ENUM}, which "
                "no RunStateKind and no StepKind is. The run is shown, as "
                f"'state {UNKNOWN_ENUM}' with state_reason as its text, among the "
                "active runs; its last step is shown as TOOL with its title, cost "
                "and seqs intact."
            ),
            "fields": UNKNOWN_RUN,
            "protobuf": run_summary(UNKNOWN_RUN).hex(),
        },
        {
            "name": "ask",
            "message": "remote.Ask",
            "about": (
                f"status is {UNKNOWN_ENUM}, which no Ask.Status is. The ask is "
                "shown, read-only; no Answer and no Resume is sent for it."
            ),
            "fields": UNKNOWN_ASK,
            "protobuf": ask(UNKNOWN_ASK).hex(),
        },
        {
            "name": "sealed_push",
            "message": "remote.SealedPush",
            "about": (
                f"What the push is about is in field {UNKNOWN_FIELD}, which is not "
                "one of the kinds, so a reader of this version finds no kind set. "
                "It shows a generic notification and does not drop the push. "
                "unknown_field_bytes is that field's content, which such a reader "
                "cannot interpret. sealed is the push sealed as in 'push' above, "
                f"with aad the one byte {UNKNOWN_ENUM}, a relay.PushKind this "
                "version does not have either."
            ),
            "fields": UNKNOWN_PUSH,
            "protobuf": push.hex(),
            "aad": aad.hex(),
            "sealed": sealed.hex(),
        },
        *steering_vectors(),
    ]


def build():
    return {
        "about": (
            "Test vectors for a session between a phone and the link in "
            f"proto/remote.proto {PROTOCOL_VERSION}, written by "
            "scripts/remote_session_vectors.py. The specification is docs/REMOTE.md, "
            "'Sessions', 'Pairing', 'Push encryption' and 'Unknown values'. Every "
            "value that is bytes "
            "is lowercase hex. The signatures are in remote-vectors.json."
        ),
        "protocol_version": PROTOCOL_VERSION,
        "keys": {
            "about": (
                "Test keys only, all X25519: private_key is the 32 bytes handed to "
                "the X25519 function, which clamps them; public_key is 32 bytes. A "
                "real handshake and a real push use a new random ephemeral key each "
                "time; these are fixed so the bytes can be compared."
            ),
            "phone_static": key_pair(PHONE_STATIC),
            "phone_ephemeral": key_pair(PHONE_EPHEMERAL),
            "link_static": key_pair(LINK_STATIC),
            "link_ephemeral": key_pair(LINK_EPHEMERAL),
            "push_recipient": key_pair(PUSH_RECIPIENT),
            "push_ephemeral": key_pair(PUSH_EPHEMERAL),
        },
        "offer": offer_vector(),
        "pairing_codes": {
            "about": (
                "The six digits for a handshake hash: the first 4 bytes of "
                "SHA-256(label, then the hash) as a big-endian number, modulo "
                "1000000, with leading zeros kept."
            ),
            "label": CODE_LABEL.decode(),
            "vectors": code_vectors(),
        },
        "noise": {
            "about": (
                "The phone is the initiator. Each handshake message goes alone in "
                "Packet.handshake; 'packet' is that Packet as protobuf, which is "
                "what relay.Envelope.ciphertext holds. After message 3 a Frame's "
                "protobuf bytes are cut into pieces of at most chunk_bytes, each "
                "sealed as one Noise transport message with no associated data, "
                "all of them in one Packet.transport in order. pair_request is "
                "the pairing session's message 3 payload, by field."
            ),
            "protocol": NOISE_NAME.decode(),
            "prologue": PROLOGUE.decode(),
            "chunk_bytes": CHUNK,
            "pair_request": REQUEST,
            "sessions": session_vectors(),
        },
        "push": {
            "about": (
                "HPKE, RFC 9180, base mode, one message per context: "
                "DHKEM(X25519, HKDF-SHA256), HKDF-SHA256, ChaCha20-Poly1305. "
                "sealed is what relay.Notify.sealed holds: the 32-byte encapsulated "
                "key, which here is push_ephemeral's public key, then the "
                "ciphertext and its tag. sealed_push is the plaintext, a SealedPush "
                "as protobuf. aad is one byte, the number of the relay.PushKind. "
                "The app opens these with push_recipient's private key; a sealer "
                "that uses push_ephemeral's private key as skE reproduces sealed."
            ),
            "info": PUSH_INFO.decode(),
            "kem_id": 0x0020,
            "kdf_id": 0x0001,
            "aead_id": 0x0003,
            "vectors": push_vectors(),
        },
        "unknown_values": {
            "about": (
                "Messages as a link newer than the reader might send them, each as "
                "protobuf: an enum value this version does not define, and a field "
                "it does not have. A reader decodes every one without error, keeps "
                "the number it does not know, and shows what docs/REMOTE.md, "
                "'Unknown values', says. fields is what each message holds; a field "
                "that is not listed is not set. The entries named request_* go the "
                "other way: a Request as a phone newer than the link sends it."
            ),
            "vectors": unknown_value_vectors(),
        },
    }


if "--write" in sys.argv[1:]:
    out.write_text(json.dumps(build(), indent=2, ensure_ascii=False) + "\n")
    print(f"wrote {out}")
else:
    if not out.exists():
        sys.exit(f"{out} is missing; write it with --write")
    built = build()
    file = json.loads(out.read_text())
    for part in built:
        if file.get(part) != built[part]:
            sys.exit(f"{out.name}: '{part}' is not what the specification gives")
    if set(file) != set(built):
        sys.exit(f"{out.name}: has parts this script does not write")
    sessions = built["noise"]["sessions"]
    frames = sum(len(session["transport"]) for session in sessions)
    print(
        f"{out.name}: {len(sessions)} handshakes, {frames} frames, "
        f"{len(built['pairing_codes']['vectors'])} codes and "
        f"{len(built['push']['vectors'])} pushes hold, with "
        f"{len(built['unknown_values']['vectors'])} messages of unknown values"
    )
