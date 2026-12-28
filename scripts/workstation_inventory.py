#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause
"""Private development SPDX inventory and embedded CMS signature check."""
import datetime
import json
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import tomllib
import uuid


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def inventory():
    graph = json.loads(output("cargo", "metadata", "--format-version=1", "--locked",
                              "--no-default-features", "--features=workstation-release"))
    rust = output("rustc", "-V")
    packages = []
    edges = []

    def add(name, version, license, comment):
        ident = "SPDXRef-" + name.replace("_", "-")
        packages.append(dict(name=name, SPDXID=ident, versionInfo=version,
                             downloadLocation="NOASSERTION", filesAnalyzed=False,
                             copyrightText="NOASSERTION", licenseConcluded="NOASSERTION",
                             licenseDeclared=license or "NOASSERTION", comment=comment))
        return ident

    for pkg in graph["packages"]:
        root = Path(pkg["manifest_path"]).parent
        rev = output("git", "-C", root, "rev-parse", "HEAD")
        dirty = output("git", "-C", root, "status", "--porcelain", "--untracked-files=normal")
        note = "Checkout base " + rev + (" (working tree changes)" if dirty else "")
        add(pkg["name"], pkg["version"], pkg["license"], note)
    library = Path(output("rustc", "--print", "sysroot")) / "lib/rustlib/src/rust/library"
    for crate in ("core", "alloc", "compiler-builtins/compiler-builtins"):
        pkg = tomllib.loads((library / crate / "Cargo.toml").read_text())["package"]
        add(pkg["name"], pkg["version"], pkg.get("license"), rust)
    for pkg in packages:
        root = pkg["name"] == "leviathan-efi"
        if root:
            pkg["packageFileName"] = "BOOTX64.EFI"
        edges.append(dict(spdxElementId="SPDXRef-DOCUMENT" if root else "SPDXRef-leviathan-efi",
                          relationshipType="DESCRIBES" if root else "DEPENDS_ON",
                          relatedSpdxElement=pkg["SPDXID"]))
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    return dict(spdxVersion="SPDX-2.3", dataLicense="CC0-1.0", SPDXID="SPDXRef-DOCUMENT",
                name="Leviathan EFI workstation-release",
                documentNamespace=f"https://github.com/JosiahAlanLee/leviathan_media_router/spdx/{uuid.uuid4()}",
                creationInfo=dict(created=now, creators=["Tool: leviathan-workstation-inventory-1"]),
                comment="Private development inventory. OEM and verified vendor identity unassigned.",
                packages=packages, relationships=edges)


def verify(image, cert):
    data = Path(image).read_bytes()
    pe = struct.unpack_from("<I", data, 60)[0]
    count, optional = struct.unpack_from("<H12xH", data, pe + 6)
    sections = {}
    for i in range(count):
        offset = pe + 24 + optional + 40 * i
        name, size, _, raw, start, flags = struct.unpack_from("<8sIIII12xI", data, offset)
        if name.rstrip(b"\0") in (b".sbom", b".sbomsig"):
            if size > raw or flags & 0xa0000000:
                raise SystemExit("Invalid inventory section attributes")
            sections[name.rstrip(b"\0")] = data[start:start + size]
    with tempfile.TemporaryDirectory() as tmp:
        body, sig = Path(tmp) / "body", Path(tmp) / "signature"
        body.write_bytes(sections[b".sbom"])
        sig.write_bytes(sections[b".sbomsig"])
        subprocess.run(["openssl", "cms", "-verify", "-binary", "-inform", "DER",
                        "-in", sig, "-content", body, "-nointern", "-certfile", cert,
                        "-CAfile", cert, "-purpose", "any", "-out", "/dev/null"], check=True)
        doc = json.loads(body.read_bytes())
        if doc["spdxVersion"] != "SPDX-2.3" or doc["name"] != "Leviathan EFI workstation-release":
            raise SystemExit("Wrong inventory")
        print("Embedded SPDX packages:", len(doc["packages"]))


if __name__ == "__main__":
    if len(sys.argv) == 1:
        print(json.dumps(inventory(), sort_keys=True, indent=2))
    else:
        verify(*sys.argv[1:])
