#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause
"""Local development identity guard and public-key-only custody rehearsal."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import struct
import subprocess
import sys
import tempfile

from workstation_inventory import inventory, verify
from workstation_provenance import INPUTS, NOTICES, ROOT, SPDX, digest, output, snapshot, verify_cms

DEV = "CN=Leviathan EFI Development"
ROLES = ("inventory", "security", "release")
IMAGE = "unsigned.efi"
REVIEW = "review.json"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def certificate(path, development=False):
    require(not path.is_symlink() and path.is_file(), f"Missing or linked certificate: {path}")
    require(re.fullmatch(rb"-----BEGIN CERTIFICATE-----[A-Za-z0-9+/=\r\n]+-----END CERTIFICATE-----\s*",
                         path.read_bytes()), "Expected one PEM certificate only")
    x509 = ["openssl", "x509", "-in", path, "-noout"]
    subject = output(*x509, "-subject", "-nameopt", "RFC2253")
    require((subject == "subject=" + DEV) == development, "Wrong certificate role")
    subprocess.run([*x509, "-checkend", "0"], stdout=subprocess.DEVNULL, check=True)
    return output(*x509, "-pubkey")


def development_key(directory):
    require(directory.is_absolute() and not directory.resolve().is_relative_to(ROOT),
            "Use an absolute development key directory outside the checkout")
    for path in (directory, directory / "db.key", directory / "db.pem"):
        info = path.lstat()
        expected = stat.S_ISDIR(info.st_mode) if path == directory else (
            stat.S_ISREG(info.st_mode) and info.st_nlink == 1)
        require(expected and info.st_uid == os.getuid() and not info.st_mode & 0o077,
                f"Unsafe owner, permissions or link: {path}")
    pub = certificate(directory / "db.pem", development=True)
    require(pub == output("openssl", "pkey", "-in", directory / "db.key",
                          "-passin", "pass:", "-pubout"), "Development key mismatch")


def unsigned_application(data):
    require(len(data) >= 64 and data[:2] == b"MZ", "Missing DOS header")
    pe = struct.unpack_from("<I", data, 60)[0]
    opt = pe + 24
    require(pe >= 64 and opt + 152 <= len(data) and data[pe:pe+6] == b"PE\0\0\x64\x86"
            and struct.unpack_from("<H", data, pe + 20)[0] >= 152
            and struct.unpack_from("<H", data, opt)[0] == 0x20b
            and struct.unpack_from("<H", data, opt + 68)[0] == 10
            and struct.unpack_from("<I", data, opt + 108)[0] >= 5,
            "Expected x64 PE32+ EFI application")
    require(data[opt+144:opt+152] == bytes(8), "EFI certificate table must be empty")


def encode(record):
    return (json.dumps(record, sort_keys=True, indent=2) + "\n").encode()


def write_new(path, data):
    with path.open("xb") as stream:
        stream.write(data)


def rehearsal(action, trust, work, args):
    require(action in ("request", "assemble", "handoff"), "Unknown custody operation")
    require(trust.is_dir() and not trust.is_relative_to(work) and not work.is_relative_to(trust)
            and not trust.is_relative_to(ROOT), "Keep trust separate from sources and evidence")
    certs = {role: trust / (role + ".pem") for role in ROLES}
    require(len({certificate(cert) for cert in certs.values()}) == len(ROLES),
            "Roles require distinct public keys")
    os.environ["WS_REQUIRE_CLEAN"] = "1"
    inputs = snapshot(args)
    if action == "request":
        work.mkdir(mode=0o700)
        for name, content in inputs.items():
            write_new(work / name, content)
        write_new(work / SPDX, encode(inventory(work)))
        print("Request detached inventory approval for SHA256", digest(work / SPDX))
        return

    for name, content in inputs.items():
        require((work / name).read_bytes() == content, "Changed build inputs: " + name)
    doc = json.loads((work / SPDX).read_bytes())
    expected = inventory(work)
    # Only the creation timestamp and namespace are generated afresh.
    expected["creationInfo"]["created"] = doc["creationInfo"]["created"]
    expected["documentNamespace"] = doc["documentNamespace"]
    require(encode(expected) == (work / SPDX).read_bytes(), "Inventory differs from request")
    image = work / IMAGE
    if action == "assemble":
        verify_cms(work / SPDX, work / (SPDX + ".p7s"), certs["inventory"])
        with tempfile.TemporaryDirectory(dir=ROOT / "target") as tmp:
            env = dict(os.environ, CARGO_TARGET_DIR=tmp, WS_SBOM=str(work / SPDX),
                       WS_SIGNATURE=str(work / (SPDX + ".p7s")))
            subprocess.run(["cargo", *args], env=env, check=True)
            require(inputs == snapshot(args), "Sources changed during compilation")
            built = Path(tmp) / "x86_64-uefi-sse2/workstation-release/leviathan-efi.efi"
            write_new(image, built.read_bytes())

    data = image.read_bytes()
    unsigned_application(data)
    verify(image, certs["inventory"], work)
    record = dict(purpose="Leviathan custody rehearsal only", schema=1,
                  sources=json.loads(inputs[INPUTS])["sources"],
                  certificates={r: digest(p) for r, p in certs.items()},
                  sha256={name: digest(work / name) for name in (INPUTS, NOTICES, SPDX, SPDX + ".p7s")})
    record["sha256"][IMAGE] = hashlib.sha256(data).hexdigest()
    if action == "assemble":
        write_new(work / REVIEW, encode(record))
        print("Request security and release approval for SHA256", digest(work / REVIEW))
        return

    # Verify both approvals over the same reconstructed bytes, then export
    # only the image bytes already hashed above. Never copy an input directory.
    require((work / REVIEW).read_bytes() == encode(record), "Review record mismatch")
    with tempfile.TemporaryDirectory() as tmp:
        body = Path(tmp) / REVIEW
        write_new(body, encode(record))
        for role in ("security", "release"):
            verify_cms(body, work / (role + ".p7s"), certs[role])
    dest = work / "rehearsal-only"
    dest.mkdir(mode=0o700)
    write_new(dest / "BOOTX64.EFI", data)
    print("Rehearsal only. Unsigned EFI SHA256", record["sha256"][IMAGE])


if __name__ == "__main__":
    os.umask(0o077)
    if sys.argv[1] == "check-dev":
        development_key(Path(sys.argv[2]))
    else:
        rehearsal(sys.argv[1], Path(sys.argv[2]).resolve(), Path(sys.argv[3]).resolve(), sys.argv[4:])
