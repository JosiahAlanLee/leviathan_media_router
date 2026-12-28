# SPDX-License-Identifier: BSD-3-Clause
"""Workstation build inputs and private release evidence. Python 3.11+."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

from workstation_package import check_pair, check_usb

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target/uefi"
INPUTS = "workstation.inputs.json"
NOTICES = "workstation.notices.txt"
SPDX = "workstation.spdx.json"
ARTIFACTS = ("db.pem", "unsigned.efi", "BOOTX64.EFI", "signed.img",
             "leviathan-private-usb.zip", INPUTS, NOTICES, SPDX, SPDX + ".p7s")


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def tree(root, paths):
    # Hash relative paths and content, including edits absent from the Git index.
    h = hashlib.sha256()
    for path in sorted(paths):
        if path.is_symlink() or not path.is_file():
            raise SystemExit(f"Expected regular source file: {path}")
        h.update(bytes(path.relative_to(root)) + b"\0" + bytes.fromhex(digest(path)))
    return h.hexdigest()


def checkout(root, pin=None):
    def git(*args):
        return output("git", "-C", root, *args)

    revision = git("rev-parse", "HEAD")
    if pin and revision != pin:
        raise SystemExit(f"Unexpected revision for {root.name}: {revision}")
    dirty = bool(git("status", "--porcelain", "--untracked-files=all"))
    if dirty and os.getenv("WS_REQUIRE_CLEAN") == "1":
        raise SystemExit(f"Dirty checkout: {root.name}")
    names = subprocess.check_output(["git", "-C", root, "ls-files", "-z", "--cached",
                                     "--others", "--exclude-standard"]).split(b"\0")
    files = [root / os.fsdecode(name) for name in names if name]
    return dict(commit=revision, gitTree=git("rev-parse", "HEAD^{tree}"), dirty=dirty,
                workingTreeSha256=tree(root, files))


def snapshot(args):
    pins = json.loads((ROOT / "scripts/workstation_pins.json").read_text())
    roots = {"leviathan-efi": ROOT, "Leviathan": ROOT.parent / "Leviathan",
             "arr_net": ROOT.parent / "arr_net"}
    repos = {k: checkout(v, None if v == ROOT else pins[k]) for k, v in roots.items()}
    sysroot = Path(output("rustc", "--print", "sysroot"))
    library = sysroot / "lib/rustlib/src/rust/library"
    notices = [("Leviathan EFI", ROOT / "LICENSE"),
               ("Leviathan", roots["Leviathan"] / "LICENSE"),
               ("uPD933", roots["Leviathan"] / "crates/leviathan-dsp/src/UPD933-LICENSE.txt"),
               ("arr_net", roots["arr_net"] / "LICENSE-MIT"),
               ("arr_net", roots["arr_net"] / "LICENSE-APACHE"),
               ("compiler-builtins", library / "compiler-builtins/LICENSE.txt")]
    for name in ("MIT", "Apache-2.0", "LLVM-exception"):
        notices.append(("Rust", sysroot / f"share/doc/rust/licenses/{name}.txt"))
    text = "\n".join(f"--- {name} / {p.name} ---\n{p.read_text()}\n" for name, p in notices)
    spec = OUT / "x86_64-uefi-sse2.json"
    record = dict(schema=1, requireClean=os.getenv("WS_REQUIRE_CLEAN") == "1", sources=repos, cargoLockSha256=digest(ROOT / "Cargo.lock"),
                  rustc=output("rustc", "-vV"), cargo=output("cargo", "-Vv"),
                  rustLibrarySha256=tree(library, (p for p in library.rglob("*") if p.is_file())),
                  targetSpec=json.loads(spec.read_bytes()), targetSha256=digest(spec),
                  cargoArgs=args, rustflags=os.environ["RUSTFLAGS"].replace(str(Path.home()), "$HOME"),
                  bootstrap=os.getenv("RUSTC_BOOTSTRAP", ""),
                  noticesSha256=hashlib.sha256(text.encode()).hexdigest())
    return {INPUTS: (json.dumps(record, sort_keys=True, indent=2) + "\n").encode(),
            NOTICES: text.encode()}


def checksums(folder):
    return "".join(f"{digest(folder / name)}  {name}\n" for name in ARTIFACTS).encode()


def verify_cms(body, sig, cert):
    subprocess.run(["openssl", "cms", "-verify", "-binary", "-inform", "DER",
                    "-in", sig, "-content", body, "-nointern", "-certfile", cert,
                    "-CAfile", cert, "-no-CApath", "-no-CAstore", "-partial_chain",
                    "-purpose", "any", "-out", os.devnull], check=True)


def verify_bundle(folder, cert):
    # Use the separately trusted certificate, never the one supplied by the bundle.
    sums = folder / "SHA256SUMS"
    verify_cms(sums, folder / "SHA256SUMS.p7s", cert)
    if sums.read_bytes() != checksums(folder) or digest(cert) != digest(folder / "db.pem"):
        raise SystemExit("Workstation artifact or certificate mismatch")
    signed = (folder / "BOOTX64.EFI").read_bytes()
    check_pair((folder / "unsigned.efi").read_bytes(), signed)
    check_usb(signed, folder / "leviathan-private-usb.zip", folder / "signed.img")
    print("Verified signed PE, reviewed application, ZIP and FAT payloads")
    subprocess.run(["sbverify", "--cert", cert, folder / "BOOTX64.EFI"], check=True)
    subprocess.run([sys.executable, ROOT / "scripts/workstation_inventory.py",
                    folder / "BOOTX64.EFI", cert, folder], check=True)


if __name__ == "__main__":
    action, *args = sys.argv[1:]
    if action in ("capture", "check"):
        for name, content in snapshot(args).items():
            if action == "capture":
                (OUT / name).write_bytes(content)
            elif (OUT / name).read_bytes() != content:
                raise SystemExit("Build inputs changed during compilation: " + name)
    elif action == "checksums":
        sys.stdout.buffer.write(checksums(Path.cwd()))
    elif action == "verify":
        verify_bundle(*map(Path, args))
    else:
        raise SystemExit("Expected capture, check, checksums or verify")
