#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause
"""Rootless QEMU OVMF + socketpair + Intel HDA 48 kHz WAV verification harness.

Modeled on JosiahAlanLee/arr_net/scripts/uefi/vm-stack.py:
- No sudo, TAP device, host UDP ports, or network uplink required.
- Connects OVMF UEFI SimpleNetworkProtocol (`virtio-net-pci`) over a private
  Unix `socketpair()` (`192.168.77.1:9488` <-> `192.168.77.2:9489`).
- Attaches `-device intel-hda -device hda-output` backed by QEMU's headless WAV
  writer (`target/uefi/test/leviathan-out.wav`).
- Verifies:
  1. RFC 826 ARP resolution (`192.168.77.2 -> 52:54:00:12:34:56`).
  2. Live outbound 40-byte `BBL1` state datagram from `leviathan-efi` (`stream=1`).
  3. Live inbound 40-byte `BBL1` state injection (`word=0xA5`, `stream=3`) modulating
     `SynthRack` Lane 1 (`ByteBusR2r`).
  4. Solicited 40-byte `BBQ1` health probe -> 64-byte `BBC1` management reply
     reporting `kind=1`, `receive_selected=True`, `remote_valid=True`,
     `received >= 1`, `callbacks > 0`, and valid remote state. Timing is checked at exit.
  5. Captured 48,000 Hz 16-bit stereo WAV output with non-zero synthesized RMS
     energy plus persisted `LEV0001.TXT` boot log on the virtual FAT32 USB stick.
"""

from __future__ import annotations

import argparse
import re
import math
import os
from pathlib import Path
import socket
import struct
import subprocess as sp
import time
import wave

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--smoke", action="store_true", help="Report timing failures but gate only on firmware I/O")
args = parser.parse_args()

if not __debug__:
    raise RuntimeError("Run without -O so wire and WAV assertions execute")

BBL1_WIRE = struct.Struct("<4sBBHQQQQ")
BBC1_WIRE = struct.Struct("<4sBBHQQQQQQII")

CRATE_ROOT = Path(__file__).resolve().parents[1]
WORK_DIR = CRATE_ROOT / "target" / "uefi"
WORK_DIR.mkdir(parents=True, exist_ok=True)
os.chdir(WORK_DIR)

PREFIX = Path(os.environ.get("RNET_VM_PREFIX", "/usr"))
TEST_DIR = Path("test")
TEST_DIR.mkdir(exist_ok=True)

SERIAL_LOG = TEST_DIR / "router-serial.log"
WAV_OUT = TEST_DIR / "leviathan-out.wav"
DISK_IMG = TEST_DIR / "router.img"
OVMF_VARS = TEST_DIR / "router-vars.fd"

SERIAL_LOG.write_bytes(b"")
if WAV_OUT.exists():
    WAV_OUT.unlink()

with open(DISK_IMG, "wb") as out_img:
    sp.run(["gzip", "-dc", "leviathan-router-qemu.img.gz"], stdout=out_img, check=True)
sp.run(["cp", str(PREFIX / "share/OVMF/OVMF_VARS_4M.fd"), str(OVMF_VARS)], check=True)

host_sock, guest_sock = socket.socketpair()
host_sock.settimeout(5.0)

HOST_MAC = bytes.fromhex("020000000001")
VM_MAC = bytes.fromhex("525400123456")
HOST_IP = socket.inet_aton("192.168.77.1")
VM_IP = socket.inet_aton("192.168.77.2")
HOST_PORT = 9488
VM_PORT = 9489


def rfc1071_checksum(data: bytes) -> bytes:
    if len(data) & 1:
        data += b"\x00"
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total > 0xFFFF:
        total = (total & 0xFFFF) + (total >> 16)
    return struct.pack("!H", 0xFFFF - total)


def send_eth(frame: bytes) -> None:
    padded = frame.ljust(60, b"\x00")
    host_sock.sendall(struct.pack("!I", len(padded)) + padded)


def read_exact(n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = host_sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("QEMU socketpair closed early")
        buf.extend(chunk)
    return bytes(buf)


def recv_eth_frame() -> bytes:
    (length,) = struct.unpack("!I", read_exact(4))
    assert 14 <= length <= 65536
    return read_exact(length)


def send_udp(src_port: int, dst_port: int, payload: bytes) -> None:
    udp_len = 8 + len(payload)
    udp_hdr = struct.pack("!HHHH", src_port, dst_port, udp_len, 0)
    pseudo = HOST_IP + VM_IP + struct.pack("!BBH", 0, 17, udp_len)
    udp_csum = rfc1071_checksum(pseudo + udp_hdr + payload)
    if udp_csum == b"\x00\x00":
        udp_csum = b"\xff\xff"
    udp_seg = udp_hdr[:6] + udp_csum + payload

    ip_len = 20 + len(udp_seg)
    ip_hdr = struct.pack("!BBHHHBBH", 0x45, 0, ip_len, 1, 0, 64, 17, 0) + HOST_IP + VM_IP
    ip_csum = rfc1071_checksum(ip_hdr)
    ip_pkt = ip_hdr[:10] + ip_csum + ip_hdr[12:] + udp_seg
    send_eth(VM_MAC + HOST_MAC + b"\x08\x00" + ip_pkt)


def answer_arp_or_extract_udp(frame: bytes) -> bytes | None:
    ethertype = struct.unpack("!H", frame[12:14])[0]
    if ethertype == 0x0806:
        arp = frame[14:42]
        op = struct.unpack("!H", arp[6:8])[0]
        target_ip = arp[24:28]
        if op == 1 and target_ip == HOST_IP:
            reply = (
                struct.pack("!HHBBH", 1, 0x0800, 6, 4, 2)
                + HOST_MAC
                + HOST_IP
                + VM_MAC
                + VM_IP
            )
            send_eth(VM_MAC + HOST_MAC + b"\x08\x06" + reply)
        return None
    if ethertype == 0x0800 and frame[:12] == HOST_MAC + VM_MAC:
        ip = frame[14:]
        ihl = (ip[0] & 0x0F) * 4
        total_len = struct.unpack("!H", ip[2:4])[0]
        if ip[9] != 17:
            return None
        udp = ip[ihl:total_len]
        src_p, dst_p, ulen = struct.unpack("!HHH", udp[:6])
        if src_p == VM_PORT and dst_p == HOST_PORT:
            return udp[8:ulen]
    return None


def run_protocol_exchange() -> None:
    # 1. Explicit ARP probe
    arp_req = (
        struct.pack("!HHBBH", 1, 0x0800, 6, 4, 1)
        + HOST_MAC
        + HOST_IP
        + bytes(6)
        + VM_IP
    )
    send_eth(b"\xff" * 6 + HOST_MAC + b"\x08\x06" + arp_req)

    vm_session = None
    got_bbc1 = False
    deadline = time.monotonic() + 12.0

    while time.monotonic() < deadline:
        frame = recv_eth_frame()
        if frame[12:14] == b"\x08\x06" and frame[20:22] == b"\x00\x02":
            assert frame[22:32] == VM_MAC + VM_IP
            print("PASS ARP 192.168.77.2 -> 52:54:00:12:34:56", flush=True)
            continue

        payload = answer_arp_or_extract_udp(frame)
        if payload is None:
            continue

        if len(payload) == 40 and payload[:4] == b"BBL1" and vm_session is None:
            magic, valid, word, stream, session, seq, pubs, micros = BBL1_WIRE.unpack(payload)
            assert magic == b"BBL1" and valid == 1 and stream == 1 and session >= 1 and seq >= 1
            vm_session = session
            print(
                f"PASS BBL1 TX from VM session={session} seq={seq} word=0x{word:02x} pubs={pubs} us={micros}",
                flush=True,
            )
            # Inject remote BBL1 state (word=0xA5 on RX stream 3) + solicited BBQ1 probe!
            inbound_bbl1 = BBL1_WIRE.pack(b"BBL1", 1, 0xA5, 3, 777, 1, 4, 1000)
            bbq1_probe = struct.pack("<4sBBHQ24s", b"BBQ1", 0, 0, 1, vm_session, bytes(24))
            send_udp(HOST_PORT, VM_PORT, inbound_bbl1)
            send_udp(HOST_PORT, VM_PORT, bbq1_probe)

        elif len(payload) == 64 and payload[:4] == b"BBC1":
            (
                magic,
                kind,
                flags,
                stream,
                session,
                hseq,
                micros,
                received,
                callbacks,
                misses,
                xruns,
                load_p99,
            ) = BBC1_WIRE.unpack(payload)
            assert magic == b"BBC1" and kind == 1 and stream == 1 and session == vm_session
            assert (flags & 0x03) == 0x03, f"expected receive_selected|remote_valid, got {flags:#x}"
            assert received >= 1 and callbacks > 0
            print(
                f"PASS BBC1 health reply seq={hseq} received={received} callbacks={callbacks} misses={misses} xruns={xruns} p99={load_p99}‰",
                flush=True,
            )
            got_bbc1 = True
            break

    assert vm_session is not None, "Never received BBL1 state packet from VM"
    assert got_bbc1, "Never received BBC1 health reply from VM"


qemu_cmd = [
    str(PREFIX / "bin/qemu-system-x86_64"),
    "-L",
    str(PREFIX / "share/qemu"),
    "-machine",
    "q35,accel=tcg",
    "-cpu",
    "max,vendor=AuthenticAMD",
    "-m",
    "256",
    "-nodefaults",
    "-no-reboot",
    "-display",
    "none",
    "-monitor",
    "none",
    "-serial",
    f"file:{SERIAL_LOG}",
    "-drive",
    f"if=pflash,format=raw,readonly=on,file={PREFIX}/share/OVMF/OVMF_CODE_4M.fd",
    "-drive",
    f"if=pflash,format=raw,file={OVMF_VARS}",
    "-device",
    "qemu-xhci,id=xhci",
    "-drive",
    f"file={DISK_IMG},format=raw,if=none,id=stick",
    "-device",
    "usb-storage,bus=xhci.0,drive=stick,bootindex=1",
    "-netdev",
    f"socket,id=wire,fd={guest_sock.fileno()}",
    "-device",
    "virtio-net-pci,netdev=wire,mac=52:54:00:12:34:56,romfile=",
    "-audiodev",
    f"wav,id=hda0,out.frequency=48000,path={WAV_OUT}",
    "-device",
    "intel-hda",
    "-device",
    "hda-output,audiodev=hda0",
]

with sp.Popen(qemu_cmd, pass_fds=(guest_sock.fileno(),)) as proc:
    guest_sock.close()
    try:
        for _ in range(1000):
            log_bytes = SERIAL_LOG.read_bytes()
            if b"[LEV-EFI] NET READY" in log_bytes:
                break
            if proc.poll() is not None or b"[LEV-EFI] FAIL" in log_bytes:
                raise RuntimeError("UEFI boot failure:\n" + log_bytes.decode(errors="replace"))
            time.sleep(0.02)
        else:
            raise TimeoutError("Timed out waiting for [LEV-EFI] NET READY")

        run_protocol_exchange()
        assert proc.wait(timeout=20) == 0
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=4)
        print(SERIAL_LOG.read_text(errors="replace")[-1200:])

with wave.open(str(WAV_OUT), "rb") as wf:
    assert wf.getnchannels() == 2, f"expected stereo WAV, got {wf.getnchannels()}"
    assert wf.getsampwidth() == 2, f"expected 16-bit WAV, got {wf.getsampwidth() * 8}-bit"
    assert wf.getframerate() == 48_000, f"expected 48 kHz WAV, got {wf.getframerate()}"
    n_frames = wf.getnframes()
    pcm_raw = wf.readframes(n_frames)
    samples = struct.unpack(f"<{n_frames * 2}h", pcm_raw)
    rms = math.sqrt(sum(s * s for s in samples) / max(1, len(samples)))
    peak = max((abs(s) for s in samples), default=0)
    assert n_frames >= 8_000 and rms > 50.0 and peak > 500, (
        f"Unexpected silent/short WAV: frames={n_frames}, rms={rms:.1f}, peak={peak}"
    )
    print(f"PASS 48 kHz stereo HDA WAV capture frames={n_frames} rms={rms:.1f} peak={peak}")

usb_log = (
    sp.check_output([str(PREFIX / "bin/mtype"), "-i", f"{DISK_IMG}@@1048576", "::/LEV0001.TXT"])
    .decode()
    .replace("\r", "")
)
assert "status=IO_OK" in usb_log and "[LEV-EFI] BBL1 RX word=0xa5" in usb_log
print("PASS LEV0001.TXT persisted on virtual FAT32 USB volume")

# The first health reply can arrive only a few callbacks into the run.
# Use cumulative counters persisted after the final poll.
summary = re.search(r"\[LEV-EFI\] SUMMARY .*?xruns=(\d+) misses=(\d+)", usb_log)
assert summary, "Missing final timing counters"
xruns, misses = map(int, summary.groups())
print(f"Final timing: xruns={xruns} deadline_misses={misses}")
if xruns or misses:
    print("FAIL real-time timing")
    if not args.smoke:
        raise SystemExit(1)
if args.smoke:
    print("PASS firmware I/O smoke test only")
