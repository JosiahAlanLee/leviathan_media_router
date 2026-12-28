#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause
"""Private development SPDX inventory and embedded CMS signature check."""
import datetime
import json
from pathlib import Path
import struct
import subprocess
import sys
import tomllib
import uuid

from workstation_provenance import INPUTS, NOTICES, OUT, ROOT, SPDX, digest, verify_cms


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def binding(folder):
    return "Build inputs SHA256 " + digest(folder / INPUTS)


def inventory(folder=OUT):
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

    # Only the three fingerprinted repositories may supply local packages.
    expected = {"leviathan-efi": ROOT}
    for repo, crates in (("Leviathan", ("leviathan-core", "leviathan-dsp")),
                         ("arr_net", ("rnet-core", "rnet-eth", "rnet-efi"))):
        for crate in crates:
            expected[crate] = ROOT.parent / repo / "crates" / crate
    for pkg in graph["packages"]:
        root = Path(pkg["manifest_path"]).parent
        if root != expected.pop(pkg["name"], None) or pkg["source"] is not None:
            raise SystemExit("Unreviewed workstation dependency: " + pkg["name"])
        rev = output("git", "-C", root, "rev-parse", "HEAD")
        dirty = output("git", "-C", root, "status", "--porcelain", "--untracked-files=normal")
        note = "Checkout base " + rev + (" (working tree changes)" if dirty else "")
        add(pkg["name"], pkg["version"], pkg["license"], note)
    if expected:
        raise SystemExit("Missing workstation dependencies: " + ", ".join(expected))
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
                comment="Private development inventory. OEM and verified vendor identity unassigned. " + binding(folder),
                packages=packages, relationships=edges)


def verify(image, cert, folder):
    folder = Path(folder)
    data = Path(image).read_bytes()
    pe = struct.unpack_from("<I", data, 60)[0]
    count, optional = struct.unpack_from("<H12xH", data, pe + 6)
    sections = {}
    for i in range(count):
        offset = pe + 24 + optional + 40 * i
        name, size, _, raw, start, flags = struct.unpack_from("<8sIIII12xI", data, offset)
        if name.rstrip(b"\0") in (b".sbom", b".sbomsig"):
            if (not size or size > raw or start + raw > len(data) or
                    name.rstrip(b"\0") in sections or flags & 0xe0000000 != 0x40000000):
                raise SystemExit("Invalid inventory section attributes")
            sections[name.rstrip(b"\0")] = data[start:start + size]
    body, sig = folder / SPDX, folder / (SPDX + ".p7s")
    if sections.get(b".sbom") != body.read_bytes() or sections.get(b".sbomsig") != sig.read_bytes():
        raise SystemExit("Embedded inventory differs from build evidence")
    verify_cms(body, sig, cert)
    doc = json.loads(body.read_bytes())
    if (doc["spdxVersion"] != "SPDX-2.3" or doc["name"] != "Leviathan EFI workstation-release"
            or not doc["comment"].endswith(binding(folder))):
        raise SystemExit("Wrong inventory or build inputs")
    if json.loads((folder / INPUTS).read_bytes())["noticesSha256"] != digest(folder / NOTICES):
        raise SystemExit("Wrong notices")
    print("Verified build inputs and embedded SPDX packages:", len(doc["packages"]))


if __name__ == "__main__":
    if len(sys.argv) == 1:
        print(json.dumps(inventory(), sort_keys=True, indent=2))
    else:
        verify(*sys.argv[1:])
