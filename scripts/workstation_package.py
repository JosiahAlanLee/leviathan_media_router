# SPDX-License-Identifier: BSD-3-Clause
"""Fail-closed checks for the workstation linker layout and final containers."""
import gzip
import hashlib
from pathlib import Path
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile

BOOT = "EFI/BOOT/BOOTX64.EFI"
TAG = b"LEVIATHAN-LIVE-1"
# This is our linker contract. Review new sections before accepting them.
PERMISSIONS = {b".text": 6, b".data": 12, b".rdata": 4, b".eh_fram": 4,
               b".sbom": 4, b".sbomsig": 4, b".reloc": 4}


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def inspect_pe(data, signed=None):
    require(len(data) >= 64 and data[:2] == b"MZ", "Missing DOS header")
    pe = struct.unpack_from("<I", data, 60)[0]
    opt = pe + 24
    require(pe >= 64 and opt + 240 <= len(data) and data[pe:pe+6] == b"PE\0\0\x64\x86",
            "Expected x64 PE")
    count, size = struct.unpack_from("<H12xH", data, pe + 6)
    magic = struct.unpack_from("<H", data, opt)[0]
    subsystem, flags = struct.unpack_from("<HH", data, opt + 68)
    require(size == 240 and magic == 0x20b and subsystem == 10 and
            struct.unpack_from("<I", data, opt + 108)[0] == 16, "Expected PE32+ EFI application")
    require(flags & 0x100, "Missing NX_COMPAT")
    alignment, file_align = struct.unpack_from("<II", data, opt + 32)
    require(alignment == 4096 and 512 <= file_align <= alignment and
            file_align & (file_align - 1) == 0, "Invalid PE alignment")
    end, headers = struct.unpack_from("<II", data, opt + 56)
    require(count == len(PERMISSIONS) and opt + size + count * 40 <= headers <= len(data)
            and headers % file_align == end % alignment == 0, "Invalid PE extent")
    entry = struct.unpack_from("<I", data, opt + 16)[0]
    cert, length = struct.unpack_from("<II", data, opt + 144)
    if signed is not None:
        require(bool(cert) == signed, "Wrong EFI signing state")
    if cert:
        require(cert % 8 == 0 and length >= 8 and cert + length == len(data),
                "Invalid certificate extent")
    else:
        require(length == 0, "Invalid empty certificate table")
    sections = {}
    virtual_end, raw_end = headers, headers
    for i in range(count):
        name, span, rva, raw, start, attrs = struct.unpack_from(
            "<8sIIII12xI", data, opt + size + 40 * i)
        name = name.rstrip(b"\0")
        require(name in PERMISSIONS and name not in sections, "Unexpected or duplicate section")
        require((attrs >> 28) & 14 == PERMISSIONS[name], f"Invalid R/W/X for {name!r}")
        require(span and rva % alignment == 0 and rva >= virtual_end, "Invalid section RVA")
        virtual_end = rva + max(span, raw)
        require(virtual_end <= end, "Section beyond image")
        if raw:
            require(start == raw_end and raw % file_align == 0 and span <= raw
                    and start + raw <= len(data), "Invalid section file range")
            raw_end += raw
        else:
            require(name == b".data" and start == 0, "Unexpected empty section")
        if name == b".text":
            require(rva <= entry < rva + span, "Entry point outside code")
        sections[name] = data[start:start + min(span, raw)]
    require(raw_end == (cert or len(data)), "Unaccounted PE file bytes")
    require((virtual_end + alignment - 1) // alignment * alignment == end, "Wrong image size")
    return sections


def check_pair(unsigned, signed):
    inspect_pe(unsigned, False)
    inspect_pe(signed, True)
    # Authenticode updates the checksum and certificate directory and appends the table.
    opt = struct.unpack_from("<I", signed, 60)[0] + 24
    cert = struct.unpack_from("<I", signed, opt + 144)[0]
    normalized = bytearray(signed[:cert])
    for offset, size in ((64, 4), (144, 8)):
        pos = opt + offset
        normalized[pos:pos+size] = unsigned[pos:pos+size]
    require(normalized == unsigned, "Signed EFI differs from reviewed application")


def check_usb(efi, archive, disk):
    expected = {BOOT: efi, "RNET.TAG": TAG}
    with zipfile.ZipFile(archive) as z:
        require(sorted(z.namelist()) == sorted(expected), "Unexpected USB ZIP contents")
        for name, content in expected.items():
            info = z.getinfo(name)
            require(info.file_size == len(content) and not stat.S_ISLNK(info.external_attr >> 16)
                    and z.read(info) == content, "USB ZIP payload mismatch")
            raw = subprocess.check_output(["mtype", "-i", str(disk) + "@@1048576", "::/" + name])
            require(raw == content, "FAT payload mismatch")


def check_build(base, executable):
    data = executable.read_bytes()
    inspect_pe(data, False)
    disk = Path(str(base) + ".img")
    check_usb(data, Path(str(base) + "-usb.zip"), disk)
    with gzip.open(str(disk) + ".gz") as compressed, disk.open("rb") as plain:
        require(hashlib.file_digest(compressed, "sha256").digest() ==
                hashlib.file_digest(plain, "sha256").digest(), "Compressed disk mismatch")
    print("Verified unsigned PE, USB ZIP, disk and gzip")


def make_cab(work, data):
    inspect_pe(data, False)
    with tempfile.TemporaryDirectory(dir=work) as tmp:
        stage = Path(tmp)
        (stage / "BOOTX64.EFI").write_bytes(data)
        subprocess.run(["gcab", "-c", "review.cab", "BOOTX64.EFI"], cwd=stage, check=True)
        cab = stage / "review.cab"
        require(subprocess.check_output(["gcab", "-t", cab]).splitlines() == [b"BOOTX64.EFI"],
                "Expected one flat CAB member")
        require(subprocess.check_output(["cabextract", "-p", cab]) == data, "CAB payload mismatch")
        with (work / "rehearsal-only.cab").open("xb") as out:
            payload = cab.read_bytes()
            out.write(payload)
        print("Verified unsigned rehearsal CAB SHA256", hashlib.sha256(payload).hexdigest())


def runtime(log, monitor, strict):
    import re
    registers = monitor.read_text(errors="replace")
    text = log.read_text()
    for line in text.splitlines():
        if line.startswith("MEM "):
            print(line)
    def bit(name, number):
        values = re.findall(r"\b" + name + r"=([0-9a-fA-F]+)", registers)
        return len(values) == 1 and bool(int(values[0], 16) & (1 << number))

    ranges = re.findall(r"^([0-9a-fA-F]{16})-([0-9a-fA-F]{16}) ", registers, re.M)
    page_zero = bool(ranges) and min(int(a, 16) for a, _ in ranges) == 4096
    wp, nxe = bit("CR0", 16), bit("EFER", 11)
    print(f"QEMU write_protect={wp} nxe={nxe} page_zero_unmapped={page_zero}")
    expected = "MEM code_rx=true data_nx=true heap_nx=true stack_nx=true zero_rp=true"
    passed = wp and nxe and page_zero and text.splitlines().count(expected) == 1
    if strict:
        require(passed, "Incomplete runtime memory protection evidence")
    print("Runtime memory evidence:", "PASS" if passed else "INCOMPLETE")
    return passed


if __name__ == "__main__":
    if sys.argv[1] == "runtime":
        require(sys.argv[4] in ("0", "1"), "Expected WS_REQUIRE_MEMORY=0 or 1")
        runtime(Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4] == "1")
    else:
        check_build(*map(Path, sys.argv[1:]))

