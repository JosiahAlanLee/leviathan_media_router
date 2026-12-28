#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause
"""Rootless QEMU OVMF dual-NIC socketpair + Intel HDA 48 kHz WAV harness (v0.2).

Attaches TWO isolated `virtio-net-pci` interfaces over private Unix `socketpair()`s
plus `-device intel-hda -device hda-output` WAV capture:
- Port 0 (Control Plane `192.168.77.1:9488 <-> 192.168.77.2:9489`, MAC `52:54:00:12:34:56`):
  handles `BBQ1` -> `BBC1` management health, cross-fabric Studio route ingress,
  and `TCP :9480` live runtime reconfiguration (`BPM`, `PATTERN`, `LANE` machine
  and level/pan/delay mixer sends, `ROUTE SET`/`DEL`, and `ReclaimingArenaAllocator`
  heap inspection).
- Port 1 (Synth Fabric `192.168.78.1:9489 <-> 192.168.78.2:9489`, MAC `52:54:00:12:34:57`):
  dedicated `stealth = true` real-time instrument link receiving `leviathan-efi`
  25 Hz `BBL1` heartbeats, feeding `word = 0xA5` (`stream = 3`) into `SynthRack`,
  and receiving cross-NIC relayed `BBL1` datagrams (`stream = 2 -> Invert -> stream = 102`
  plus dynamic `TCP :9480` `stream = 5 -> Xor(0x33) -> stream = 105`).
"""

from __future__ import annotations

import argparse
from contextlib import nullcontext
import itertools
import math
import os
from pathlib import Path
import re
import socket
import struct
import subprocess as sp
import time
import wave

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--smoke", action="store_true", help="Report timing failures but gate only on firmware I/O")
parser.add_argument("--accel", choices=("tcg", "kvm"), default="tcg",
                    help="Use software translation (default) or require Linux KVM with the host CPU")
parser.add_argument("--soak", action="store_true", help="Use the 30-second soak-qemu image with ongoing traffic")
desk = parser.add_mutually_exclusive_group()
desk.add_argument("--canvas", action="store_true", help="Interactive Canvas on live-qemu via PulseAudio")
desk.add_argument("--canvas-test", action="store_true", help="Drive a private rendered Canvas during the 30 s soak")
args = parser.parse_args()
if args.canvas and args.soak:
    parser.error("Use --canvas-test for a bounded soak")
args.soak = args.soak or args.canvas_test
session = nullcontext(None)
if args.canvas or args.canvas_test:
    from canvas_router import canvas_session
    session = canvas_session(args.canvas_test)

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
if not args.canvas and WAV_OUT.exists():
    WAV_OUT.unlink()

image = "leviathan-router-soak.img.gz" if args.soak else "leviathan-router-qemu.img.gz"
if args.canvas:
    image = "leviathan-router-live.img.gz"
with open(DISK_IMG, "wb") as out_img:
    sp.run(["gzip", "-dc", image], stdout=out_img, check=True)
sp.run(["cp", str(PREFIX / "share/OVMF/OVMF_VARS_4M.fd"), str(OVMF_VARS)], check=True)

ctrl_host, ctrl_guest = socket.socketpair()
synth_host, synth_guest = socket.socketpair()
ctrl_host.settimeout(5.0)
synth_host.settimeout(5.0)

CTRL_HOST_MAC = bytes.fromhex("020000000001")
CTRL_VM_MAC = bytes.fromhex("525400123456")
CTRL_HOST_IP = socket.inet_aton("192.168.77.1")
CTRL_VM_IP = socket.inet_aton("192.168.77.2")

SYNTH_HOST_MAC = bytes.fromhex("020000000002")
SYNTH_VM_MAC = bytes.fromhex("525400123457")
SYNTH_HOST_IP = socket.inet_aton("192.168.78.1")
SYNTH_VM_IP = socket.inet_aton("192.168.78.2")


def rfc1071_checksum(data: bytes) -> bytes:
    if len(data) & 1:
        data += b"\x00"
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total > 0xFFFF:
        total = (total & 0xFFFF) + (total >> 16)
    return struct.pack("!H", 0xFFFF - total)


def send_eth(sock: socket.socket, frame: bytes) -> None:
    padded = frame.ljust(60, b"\x00")
    sock.sendall(struct.pack("!I", len(padded)) + padded)


def read_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("QEMU socketpair closed early")
        buf.extend(chunk)
    return bytes(buf)


def recv_eth_frame(sock: socket.socket) -> bytes:
    (length,) = struct.unpack("!I", read_exact(sock, 4))
    assert 14 <= length <= 65536
    return read_exact(sock, length)


class LinkPeer:
    def __init__(
        self,
        name: str,
        sock: socket.socket,
        host_mac: bytes,
        vm_mac: bytes,
        host_ip: bytes,
        vm_ip: bytes,
    ) -> None:
        self.name = name
        self.sock = sock
        self.host_mac = host_mac
        self.vm_mac = vm_mac
        self.host_ip = host_ip
        self.vm_ip = vm_ip

    def send_arp_probe(self) -> None:
        req = (
            struct.pack("!HHBBH", 1, 0x0800, 6, 4, 1)
            + self.host_mac
            + self.host_ip
            + bytes(6)
            + self.vm_ip
        )
        send_eth(self.sock, b"\xff" * 6 + self.host_mac + b"\x08\x06" + req)

    def send_udp(self, src_port: int, dst_port: int, payload: bytes) -> None:
        udp_len = 8 + len(payload)
        udp_hdr = struct.pack("!HHHH", src_port, dst_port, udp_len, 0)
        pseudo = self.host_ip + self.vm_ip + struct.pack("!BBH", 0, 17, udp_len)
        csum = rfc1071_checksum(pseudo + udp_hdr + payload)
        if csum == b"\x00\x00":
            csum = b"\xff\xff"
        seg = udp_hdr[:6] + csum + payload
        self.send_ip(17, seg)

    def send_tcp(self, src_port: int, dst_port: int, seq: int, ack: int, flags: int, body: bytes = b"") -> None:
        raw = struct.pack("!HHIIBBHHH", src_port, dst_port, seq, ack, 0x50, flags, 8192, 0, 0) + body
        pseudo = self.host_ip + self.vm_ip + struct.pack("!BBH", 0, 6, len(raw))
        csum = rfc1071_checksum(pseudo + raw)
        seg = raw[:16] + csum + raw[18:]
        self.send_ip(6, seg)

    def send_ip(self, proto: int, seg: bytes) -> None:
        ip_len = 20 + len(seg)
        hdr = struct.pack("!BBHHHBBH", 0x45, 0, ip_len, 1, 0, 64, proto, 0) + self.host_ip + self.vm_ip
        pkt = hdr[:10] + rfc1071_checksum(hdr) + hdr[12:] + seg
        send_eth(self.sock, self.vm_mac + self.host_mac + b"\x08\x00" + pkt)

    def recv_next_ip(self) -> tuple[int, bytes]:
        while True:
            frame = recv_eth_frame(self.sock)
            etype = struct.unpack("!H", frame[12:14])[0]
            if etype == 0x0806:
                arp = frame[14:42]
                op = struct.unpack("!H", arp[6:8])[0]
                if op == 1 and arp[24:28] == self.host_ip:
                    rep = (
                        struct.pack("!HHBBH", 1, 0x0800, 6, 4, 2)
                        + self.host_mac
                        + self.host_ip
                        + self.vm_mac
                        + self.vm_ip
                    )
                    send_eth(self.sock, self.vm_mac + self.host_mac + b"\x08\x06" + rep)
                elif op == 2:
                    assert arp[8:18] == self.vm_mac + self.vm_ip
                    print(f"PASS ARP {self.name}", flush=True)
                continue
            if etype == 0x0800 and frame[:12] == self.host_mac + self.vm_mac:
                ip = frame[14:]
                ihl = (ip[0] & 0x0F) * 4
                tlen = struct.unpack("!H", ip[2:4])[0]
                assert ip[12:20] == self.vm_ip + self.host_ip, self.name
                if self.name == "SynthPort1":
                    assert ip[9] != 6, "unexpected TCP on synth NIC"
                    assert ip[ihl + 8:ihl + 12] != b"BBC1", "unexpected health reply on synth NIC"
                return ip[9], ip[ihl:tlen]


ctrl_link = LinkPeer("ControlPort0", ctrl_host, CTRL_HOST_MAC, CTRL_VM_MAC, CTRL_HOST_IP, CTRL_VM_IP)
synth_link = LinkPeer("SynthPort1", synth_host, SYNTH_HOST_MAC, SYNTH_VM_MAC, SYNTH_HOST_IP, SYNTH_VM_IP)


class ControlStream:
    """Single in-order stream on the test harness's lossless socketpair."""

    def __init__(self, link: LinkPeer):
        self.link = link
        self.seq = 500
        self.ack = 0
        self.send(0x02)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            proto, seg = link.recv_next_ip()
            if proto == 6 and (seg[13] & 0x12) == 0x12:
                seq, ack = struct.unpack("!II", seg[4:12])
                assert ack == self.seq
                self.ack = (seq + 1) & 0xFFFFFFFF
                return
        raise TimeoutError("No TCP :9480 SYN-ACK")

    def send(self, flags: int, data: bytes = b"") -> None:
        self.link.send_tcp(42000, 9480, self.seq, self.ack, flags, data)
        self.seq = (self.seq + len(data) + int(bool(flags & 3))) & 0xFFFFFFFF

    def request(self, commands: bytes) -> str:
        assert commands.endswith(b"\n") and len(commands) <= 1400
        remaining = sum(bool(line.strip()) for line in commands.splitlines())
        self.send(0x18, commands)
        deadline = time.monotonic() + 5
        reply = bytearray()
        start = 0
        while time.monotonic() < deadline:
            proto, seg = self.link.recv_next_ip()
            if proto != 6:
                continue
            if seg[13] & 5:
                raise ConnectionError("Router closed TCP :9480 during a command")
            data = seg[(seg[12] >> 4) * 4:]
            if not data:
                continue
            if struct.unpack("!I", seg[4:8])[0] == self.ack:
                reply.extend(data)
                self.ack = (self.ack + len(data)) & 0xFFFFFFFF
            self.send(0x10)
            while (end := reply.find(b"\n", start)) >= 0:
                if reply.startswith((b"OK ", b"ERR ", b"LEVIATHAN-EFI "), start):
                    remaining -= 1
                start = end + 1
            if remaining == 0:
                assert start == len(reply)
                return reply.decode("ascii")
        raise TimeoutError(f"Missing {remaining} complete replies on TCP :9480")

    def close(self):
        self.send(0x11)


def run_dual_fabric_exchange() -> ControlStream:
    ctrl_link.send_arp_probe()
    synth_link.send_arp_probe()

    # 1. Receive live 25 Hz BBL1 state heartbeat from SynthPort1 (192.168.78.2:9489 -> 192.168.78.1:9489)
    vm_session = None
    deadline = time.monotonic() + 14.0
    while time.monotonic() < deadline and vm_session is None:
        proto, seg = synth_link.recv_next_ip()
        if proto == 17:
            sp_port, dp_port, ulen = struct.unpack("!HHH", seg[:6])
            body = seg[8:ulen]
            if sp_port == 9489 and dp_port == 9489 and len(body) == 40 and body[:4] == b"BBL1":
                _, valid, word, stream, session, seq, _, _ = BBL1_WIRE.unpack(body)
                assert valid in (0, 1) and stream == 1 and session >= 1 and seq >= 1
                if not valid:
                    # The network may start before HDA requests the first period.
                    continue
                vm_session = session
                print(f"PASS SynthPort1 BBL1 TX session={session} seq={seq} word=0x{word:02x}", flush=True)
    assert vm_session is not None, "Missing BBL1 heartbeat on SynthPort1"

    # Probe the wrong port before the state exchange. The control peer must
    # still receive its own health reply within the 1 Hz rate limit.
    synth_link.send_udp(9489, 9489, struct.pack("<4sBBHQ24s", b"BBQ1", 0, 0, 1, vm_session, bytes(24)))
    synth_link.send_tcp(42001, 9480, 500, 0, 0x02)

    # 2. Inject remote BBL1 synthesis word (0xA5, stream=3) on SynthPort1
    synth_link.send_udp(9489, 9489, BBL1_WIRE.pack(b"BBL1", 1, 0xA5, 3, 777, 1, 4, 1000))

    # 3. Inject cross-fabric Studio route frame (word=0x0F, stream=2) on ControlPort0 (:9488 -> :9489)
    #    and verify inverted frame (word=0xF0, stream=102) emerges on SynthPort1!
    ctrl_link.send_udp(9488, 9489, BBL1_WIRE.pack(b"BBL1", 1, 0x0F, 2, 888, 1, 2, 2000))
    got_xfab = False
    while time.monotonic() < deadline and not got_xfab:
        proto, seg = synth_link.recv_next_ip()
        if proto == 17:
            _, _, ulen = struct.unpack("!HHH", seg[:6])
            body = seg[8:ulen]
            if len(body) == 40 and body[:4] == b"BBL1":
                _, valid, word, stream, _, _, _, _ = BBL1_WIRE.unpack(body)
                if stream == 102:
                    assert valid == 1 and word == 0xF0, f"expected inverted 0xF0, got {word:#x}"
                    print("PASS Cross-NIC Studio relay ControlPort0 -> Invert -> SynthPort1 (0x0F -> 0xF0)", flush=True)
                    got_xfab = True
    assert got_xfab, "Did not observe cross-fabric relayed BBL1 on SynthPort1"

    # 4. Solicit BBC1 management health on ControlPort0 via BBQ1 probe
    ctrl_link.send_udp(9488, 9489, struct.pack("<4sBBHQ24s", b"BBQ1", 0, 0, 1, vm_session, bytes(24)))
    got_bbc1 = False
    while time.monotonic() < deadline and not got_bbc1:
        proto, seg = ctrl_link.recv_next_ip()
        if proto == 17:
            _, _, ulen = struct.unpack("!HHH", seg[:6])
            body = seg[8:ulen]
            if len(body) == 64 and body[:4] == b"BBC1":
                (_, kind, flags, stream, session, _, _, received, callbacks, _, xruns, p99) = BBC1_WIRE.unpack(body)
                assert kind == 1 and stream == 1 and session == vm_session and (flags & 0x03) == 0x03
                assert received >= 1 and callbacks > 0
                print(
                    f"PASS ControlPort0 BBC1 health reply received={received} callbacks={callbacks} xruns={xruns} p99={p99}‰",
                    flush=True,
                )
                got_bbc1 = True
    assert got_bbc1, "Missing BBC1 health reply on ControlPort0"

    # 5. Open TCP :9480 on ControlPort0: reconfigure live BPM, switch Score pattern, swap SynthRack lane 2 machine & mixer sends,
    #    install a runtime XOR Studio route, verify packet forwarding across the new route, clean it up, and inspect STATUS!
    control = ControlStream(ctrl_link)
    if args.canvas:
        # Leave the live instrument on its original pattern and mixer.
        return control
    diag = control.request(b"NET_CFG STATUS\nHDA_DUMP\nBLANK TIMEOUT 45\nBLANK TIMEOUT OFF\n")
    assert "NET port=ctrl0 ip=192.168.77.2/24" in diag and "OK NET_CFG ports=2" in diag, diag
    assert "NET port=synth1 ip=192.168.78.2/24" in diag and "OK HDA_DUMP " in diag, diag
    assert "OK BLANK TIMEOUT timeout_s=45" in diag and "OK BLANK TIMEOUT timeout_s=0" in diag, diag
    print("PASS dual NET_CFG, HDA topology and blank timeout", flush=True)
    burst = control.request(b"LANES\n" * 4 + b"BPM 152\n")
    assert burst.count("OK LANES count=8") == 4 and len(burst.splitlines()) == 37
    assert burst.splitlines()[-1].startswith("OK BPM bpm=152.0 ")
    print(f"PASS TCP pipeline: {len(burst)} bytes with final BPM acknowledgement", flush=True)

    cfg_cmds = (
        b"BPM 138.5\n"
        b"PATTERN NOW 2\n"
        b"LANE 2 MACHINE acid\n"
        b"LANE 2 MIX 0.95 -0.35 0.40 0.12\n"
        b"ROUTE SET ctrl0 192.168.77.1:9488 5 synth1 192.168.78.1:9489 105 xor:0x33\n"
    )
    cfg_text = control.request(cfg_cmds)
    assert "OK BPM bpm=138.5" in cfg_text, cfg_text
    assert "OK PATTERN mode=now active=2" in cfg_text, cfg_text
    assert "OK LANE idx=2 machine=acid id=5 audible=true level=0.950 pan=-0.350 delay=0.400 fx=0.120" in cfg_text, cfg_text
    assert "OK ROUTE SET count=2/8" in cfg_text, cfg_text
    print(
        "PASS ControlPort0 TCP :9480 live reconfiguration (BPM 138.5, PATTERN 2, LANE 2 acid/mix, ROUTE SET xor:0x33)",
        flush=True,
    )

    ctrl_link.send_udp(9488, 9489, BBL1_WIRE.pack(b"BBL1", 1, 0x55, 5, 999, 1, 1, 3000))
    got_live_xor = False
    while time.monotonic() < deadline and not got_live_xor:
        proto, seg = synth_link.recv_next_ip()
        if proto == 17:
            _, _, ulen = struct.unpack("!HHH", seg[:6])
            body = seg[8:ulen]
            if len(body) == 40 and body[:4] == b"BBL1":
                _, valid, word, stream, _, _, _, _ = BBL1_WIRE.unpack(body)
                if stream == 105:
                    assert valid == 1 and word == 0x66, f"expected 0x66, got {word:#x}"
                    print("PASS Runtime-configured Studio route forwarded 0x55 ^ 0x33 -> 0x66 on SynthPort1", flush=True)
                    got_live_xor = True
    assert got_live_xor, "Did not observe runtime-configured stream 105 on SynthPort1"

    finish_cmds = b"ROUTE DEL synth1 192.168.78.1:9489 105\nSTATUS\n"
    status_text = control.request(finish_cmds).strip()

    assert "OK ROUTE DEL count=1/8" in status_text, status_text
    assert "LEVIATHAN-EFI v0.2 ports=2" in status_text, status_text
    assert "bpm=138.5" in status_text and "pat=2" in status_text and "routes=1" in status_text, status_text
    assert "xfab=2" in status_text and "heap_oom=0" in status_text, status_text
    print(f"PASS ControlPort0 TCP :9480 telemetry: {status_text.splitlines()[-1]}", flush=True)
    if args.canvas_test:
        # Keep the host and ByteBus peers on the same subnet. Wait for the
        # announcement on the wire before opening a fresh TCP stream.
        ack = control.request(b"NET_CFG ctrl0 192.168.77.3/24\n")
        assert "OK NET_CFG ports=2 ctrl0=192.168.77.3/24" in ack, ack
        new_ip = bytes((192, 168, 77, 3))
        end = time.monotonic() + 3
        while time.monotonic() < end:
            frame = recv_eth_frame(ctrl_link.sock)
            if (frame[:6] == b"\xff" * 6 and frame[12:14] == b"\x08\x06"
                    and frame[22:32] == ctrl_link.vm_mac + new_ip and frame[38:42] == new_ip):
                break
        else:
            raise TimeoutError("Missing ARP announcement after NET_CFG")
        ctrl_link.vm_ip = new_ip
        control = ControlStream(ctrl_link)
        status = control.request(b"NET\nSTATUS\n")
        assert "NET port=ctrl0 ip=192.168.77.3/24" in status and "bpm=138.5" in status, status
        print("PASS live TCP readdress, ARP announcement and Canvas reconnect target", flush=True)
    return control


def exercise_links(surface=None) -> None:
    # Keep both peers active for 28 seconds. Drain heartbeats as well as the
    # relayed packets so socket backpressure cannot stall the guest.
    start = time.monotonic()
    hz = 25 if args.canvas else 10
    for i in (itertools.count(1) if args.canvas else range(1, 281)):
        time.sleep(max(0, start + i / hz - time.monotonic()))
        word = surface.tick(i) if surface else i & 0xFF
        if word is None:
            return
        synth_link.send_udp(9489, 9489, BBL1_WIRE.pack(b"BBL1", 1, word, 3, 777, i + 1, i + 4, 1000 + i * (1_000_000 // hz)))
        ctrl_link.send_udp(9488, 9489, BBL1_WIRE.pack(b"BBL1", 1, word, 2, 888, i + 1, i + 2, 2000 + i * (1_000_000 // hz)))
        deadline = time.monotonic() + 1
        while time.monotonic() < deadline:
            proto, seg = synth_link.recv_next_ip()
            if proto == 17 and seg[8:12] == b"BBL1":
                _, valid, value, stream, *_ = BBL1_WIRE.unpack(seg[8:48])
                if stream == 102:
                    assert valid == 1 and value == (word ^ 0xFF), (i, value)
                    break
        else:
            raise TimeoutError(f"Missing relay at update {i}")
    print("PASS 280 additional cross-NIC inversions verified", flush=True)


qemu_cmd = [
    str(PREFIX / "bin/qemu-system-x86_64"),
    "-L",
    str(PREFIX / "share/qemu"),
    "-machine",
    f"q35,accel={args.accel}",
    "-cpu",
    "host" if args.accel == "kvm" else "max,vendor=AuthenticAMD",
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
    f"socket,id=ctrl0,fd={ctrl_guest.fileno()}",
    "-device",
    "virtio-net-pci,netdev=ctrl0,mac=52:54:00:12:34:56,romfile=",
    "-netdev",
    f"socket,id=synth1,fd={synth_guest.fileno()}",
    "-device",
    "virtio-net-pci,netdev=synth1,mac=52:54:00:12:34:57,romfile=",
    "-audiodev",
    ("pa,id=hda0,timer-period=4000,out.frequency=48000,out.buffer-length=12000,out.latency=20000"
     if args.canvas else f"wav,id=hda0,out.frequency=48000,path={WAV_OUT}"),
    "-device",
    "intel-hda",
    "-device",
    "hda-output,audiodev=hda0",
]

print(f"QEMU accelerator: {args.accel}", flush=True)
with session as surface, sp.Popen(
    qemu_cmd, pass_fds=(ctrl_guest.fileno(), synth_guest.fileno()),
) as proc:
    ctrl_guest.close()
    synth_guest.close()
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

        control = run_dual_fabric_exchange()
        if surface:
            surface.connect(control)
        else:
            control.close()
        if args.soak or args.canvas:
            exercise_links(surface)
        if surface:
            control.close()
        if args.canvas:
            raise SystemExit(0)
        assert proc.wait(timeout=20) == 0
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=4)
        print(SERIAL_LOG.read_text(errors="replace")[-1200:])

with wave.open(str(WAV_OUT), "rb") as wf:
    assert wf.getnchannels() == 2 and wf.getsampwidth() == 2 and wf.getframerate() == 48_000
    n_frames = wf.getnframes()
    pcm = wf.readframes(n_frames)
    samples = struct.unpack(f"<{n_frames * 2}h", pcm)
    rms = math.sqrt(sum(s * s for s in samples) / max(1, len(samples)))
    peak = max((abs(s) for s in samples), default=0)
    assert n_frames >= (1_392_000 if args.soak else 8_000) and rms > 50.0 and peak > 500
    if args.canvas_test:
        # Sample the middle of the mute interval, allowing delay tails to fade.
        def window_rms(start, stop):
            part = samples[start * 96_000:stop * 96_000]
            return math.sqrt(sum(x*x for x in part) / len(part))

        before, muted, after = (window_rms(t, t+1) for t in (2, 6, 8))
        print(f"Canvas mute test RMS: {before:.1f} / {muted:.1f} / {after:.1f}")
        assert min(before, after) > 100 and muted < 0.05 * min(before, after)
    print(f"PASS 48 kHz stereo HDA WAV capture frames={n_frames} rms={rms:.1f} peak={peak}")

# Exact matches one DMA ring apart suggest stale data. Report separately
# from the timing gate since intentionally periodic sounds can match too.
period_bytes = 64 * 4
ring_bytes = period_bytes * 16
checked = repeats = 0
for pos in range(0, len(pcm) - ring_bytes - period_bytes + 1, period_bytes):
    block = pcm[pos:pos + period_bytes]
    if any(block):
        checked += 1
        other = pos + ring_bytes
        repeats += block == pcm[other:other + period_bytes]
print(f"Nonzero periods repeated one DMA ring later: {repeats}/{checked}")

usb_log = (
    sp.check_output([str(PREFIX / "bin/mtype"), "-i", f"{DISK_IMG}@@1048576", "::/LEV0001.TXT"])
    .decode()
    .replace("\r", "")
)
assert "BBL1 RX word=0xa5" in usb_log
expected_rx = 281 if args.soak else 1
expected_xfab = 282 if args.soak else 2
assert f"bbl1_rx={expected_rx} " in usb_log and f"xfab={expected_xfab} " in usb_log, usb_log
assert "bpm=138.5 " in usb_log and "pat=2 " in usb_log, usb_log
assert "heap_oom=0 " in usb_log and "status=IO_OK" in usb_log, usb_log
frames = re.search(r"SUMMARY ports=2 frames=(\d+)", usb_log)
assert frames and int(frames.group(1)) >= (1_440_000 if args.soak else 12_000), usb_log
print("PASS LEV0001.TXT persisted dual-NIC + live TCP :9480 control summary on virtual USB")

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
