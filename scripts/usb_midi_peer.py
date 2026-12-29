# SPDX-License-Identifier: BSD-3-Clause
"""Local USB redirection peer for QEMU, one synthetic MIDIStreaming input."""
import socket
import struct
from pathlib import Path

# USB 2.0 full-speed MIDIStreaming, one embedded OUT jack feeding bulk IN.
device = bytes.fromhex('12 01 00 02 00 00 00 40 09 12 01 00 00 01 00 00 00 01')
body = bytes.fromhex(
    '09 04 00 00 01 01 03 00 00 '
    '07 24 01 00 01 24 00 '
    '06 24 02 02 01 00 '
    '09 24 03 01 02 01 01 01 00 '
    '09 05 81 02 40 00 00 00 00 '
    '05 25 01 01 02')
config = bytes([9, 2, len(body)+9, 0, 1, 1, 0, 128, 25]) + body

def serve(conn):
    data = conn.makefile('rb')
    def send(kind, payload, ident=0, fmt='<IIQ'):
        conn.sendall(struct.pack(fmt, kind, len(payload), ident) + payload)

    # usbredirproto.h. Negotiate version, packet sizes and 64-bit IDs.
    send(0, struct.pack('<64sI', b'Leviathan test', 0x72), fmt='<III')
    kind, length, _ = struct.unpack('<III', data.read(12))
    hello = data.read(length)
    assert kind == 0 and hello[64] & 0x72 == 0x72
    send(4, struct.pack('<I32s32s32s32s', 1, b'\x00', b'\x01', b'\x03', b'\0'))
    types = [255] * 32
    sizes = [0] * 32
    for index in [0, 16, 17]:
        types[index] = 2 if index == 17 else 0
        sizes[index] = 64
    send(5, bytes(types) + bytes(64) + struct.pack('<32H', *sizes))
    send(1, struct.pack('<4B3H', 1, 0, 0, 0, 0x1209, 1, 0x100))
    active = 0
    count = 0
    while True:
        header = data.read(16)
        if not header:
            break
        kind, length, ident = struct.unpack('<IIQ', header)
        payload = data.read(length)
        if kind == 100:
            ep, req, rt, _, val, index, size = struct.unpack_from('<4B3H', payload)
            desc = {1: device, 2: config}.get(val >> 8) if req == 6 else None
            result = (desc or b'')[:size]
            print('control', ep, req, rt, val, index, size, len(result),flush=True)
            send(100, struct.pack('<4B3H', ep, req, rt, 0 if desc else 4, val, index, len(result)) + result, ident)
        elif kind in (6,7):
            if kind == 6:
                active = payload[0]
            send(8, bytes([0, active]), ident)
        elif kind in (9,10):
            send(11, bytes([0,payload[0],0]), ident)
        elif kind == 101:
            ep,status,size,stream,high = struct.unpack_from('<BBHIH',payload)
            assert ep == 0x81 and stream == 0
            packet = Path('packet-%d' % count)
            result = b''
            if packet.exists():
                result = bytes.fromhex(packet.read_text())
                assert len(result) <= size
                print('sent', count, result.hex(),flush=True)
                count += 1
            send(101,struct.pack('<BBHIH',ep,0,len(result),0,0)+result,ident)
        else:
            print('other',kind,flush=True)

with socket.socket(socket.AF_UNIX) as listener:
    listener.bind('midi.sock')
    listener.listen(1)
    listener.settimeout(15)
    conn, _ = listener.accept()
    with conn:
        try:
            serve(conn)
        except (ConnectionResetError,BrokenPipeError):
            pass
