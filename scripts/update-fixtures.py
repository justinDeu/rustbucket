#!/usr/bin/env python3
"""Write the signed release directory the updater's tests read.

The tests of `rustbucket update` verify real minisign signatures, so they
need a key, a manifest signed with it and an artifact. Nothing in the
workspace signs (only the CI job does, with minisign), so this script makes
them once: a fixed test key, an Ed25519 signer from RFC 8032 and BLAKE2b from
the standard library. Run it again only when the fixture must change:

    python3 scripts/update-fixtures.py crates/rustbucket/src/update/testdata

The key is a test key. Nothing trusts it but the tests.
"""

import base64
import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile

# --- Ed25519, RFC 8032 section 6 -------------------------------------------

P = 2**255 - 19
L = 2**252 + 27742317777372353535851937790883648493
D = -121665 * pow(121666, P - 2, P) % P
I = pow(2, (P - 1) // 4, P)


def inv(x):
    return pow(x, P - 2, P)


def recover_x(y, sign):
    x2 = (y * y - 1) * inv(D * y * y + 1)
    x = pow(x2, (P + 3) // 8, P)
    if (x * x - x2) % P != 0:
        x = x * I % P
    if x % 2 != sign:
        x = P - x
    return x


GY = 4 * inv(5) % P
G = (recover_x(GY, 0), GY, 1, recover_x(GY, 0) * GY % P)


def add(a, b):
    A = (a[1] - a[0]) * (b[1] - b[0]) % P
    B = (a[1] + a[0]) * (b[1] + b[0]) % P
    C = 2 * a[3] * b[3] * D % P
    Dd = 2 * a[2] * b[2] % P
    E, F, Gg, H = B - A, Dd - C, Dd + C, B + A
    return (E * F % P, Gg * H % P, F * Gg % P, E * H % P)


def mul(s, point):
    q = (0, 1, 1, 0)
    while s > 0:
        if s & 1:
            q = add(q, point)
        point = add(point, point)
        s >>= 1
    return q


def encode(point):
    zi = inv(point[2])
    x, y = point[0] * zi % P, point[1] * zi % P
    return int.to_bytes(y | ((x & 1) << 255), 32, "little")


def sha512_int(data):
    return int.from_bytes(hashlib.sha512(data).digest(), "little")


def secret_expand(seed):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return a, h[32:]


def public_key(seed):
    a, _ = secret_expand(seed)
    return encode(mul(a, G))


def sign(seed, message):
    a, prefix = secret_expand(seed)
    A = encode(mul(a, G))
    r = sha512_int(prefix + message) % L
    R = encode(mul(r, G))
    h = sha512_int(R + A + message) % L
    s = (r + h * a) % L
    return R + int.to_bytes(s, 32, "little")


# --- minisign --------------------------------------------------------------

SEED = bytes(range(1, 33))
KEY_ID = bytes.fromhex("5242545354455354")  # "RBTSTEST"


def minisign_public(seed):
    blob = b"Ed" + KEY_ID + public_key(seed)
    return "untrusted comment: rustbucket update test key\n" + base64.b64encode(blob).decode() + "\n"


def minisign_sign(seed, data, trusted):
    prehashed = hashlib.blake2b(data, digest_size=64).digest()
    signature = sign(seed, prehashed)
    global_signature = sign(seed, signature + trusted.encode())
    return (
        "untrusted comment: signature from the rustbucket update test key\n"
        + base64.b64encode(b"ED" + KEY_ID + signature).decode()
        + "\n"
        + f"trusted comment: {trusted}\n"
        + base64.b64encode(global_signature).decode()
        + "\n"
    )


# --- the release directory -------------------------------------------------

PROTOCOL = 4
SEQUENCE = 2
COMMIT = "abcdef12"
VERSION = f"0.1.0-main.{SEQUENCE}+{COMMIT}"
TRIPLES = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
BINARY = f'#!/bin/sh\necho "rustbucket {VERSION}"\n'.encode()


def archive():
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        info = tarfile.TarInfo("rustbucket")
        info.size = len(BINARY)
        info.mode = 0o755
        info.mtime = 0
        info.uid = info.gid = 0
        info.uname = info.gname = ""
        tar.addfile(info, io.BytesIO(BINARY))
    raw = out.getvalue()
    return subprocess.run(
        ["zstd", "-q", "-19", "--no-check", "-c"], input=raw, stdout=subprocess.PIPE, check=True
    ).stdout


def main(root):
    channel = os.path.join(root, "main")
    os.makedirs(os.path.join(channel, str(SEQUENCE)), exist_ok=True)
    packed = archive()
    artifacts = {}
    for triple in TRIPLES:
        name = f"{SEQUENCE}/rustbucket-{triple}.tar.zst"
        with open(os.path.join(channel, name), "wb") as f:
            f.write(packed)
        artifacts[triple] = {
            "path": name,
            "sha256": hashlib.sha256(packed).hexdigest(),
            "size": len(packed),
            "binary_sha256": hashlib.sha256(BINARY).hexdigest(),
        }
    manifest = {
        "channel": "main",
        "sequence": SEQUENCE,
        "commit": COMMIT,
        "version": VERSION,
        "protocol": PROTOCOL,
        "published_at": "2026-11-25T12:00:00Z",
        "changes": ["Second build", "First build"],
        "artifacts": artifacts,
        "history": [{"sequence": SEQUENCE, "commit": COMMIT, "version": VERSION}],
    }
    data = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode()
    signature = minisign_sign(SEED, data, f"channel=main sequence={SEQUENCE}")
    # The channel's newest, and the copy the sequence keeps for `--to`.
    for directory in [channel, os.path.join(channel, str(SEQUENCE))]:
        with open(os.path.join(directory, "manifest.json"), "wb") as f:
            f.write(data)
        with open(os.path.join(directory, "manifest.json.sig"), "w") as f:
            f.write(signature)
    with open(os.path.join(root, "key.pub"), "w") as f:
        f.write(minisign_public(SEED))


if __name__ == "__main__":
    main(sys.argv[1])
