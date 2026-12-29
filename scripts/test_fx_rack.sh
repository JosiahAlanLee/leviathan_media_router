#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Requires KVM. Run after scripts/build_uefi.sh l14-sse2. All writes go to disposable images.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/qemu_mouse.sh

gestures() {
    click 676 270
    click 356 18
    # One EQ drag, one undo and one redo.
    move_to 132 282; button 1; move_to 292 282; button 0
    click 128 18
    snapshot "undo"
    click 196 18
    click 44 18
    click 188 102
    click 244 174
    click 708 102
    click 724 138
    click 660 282
    click 660 318
    click 644 390
    move_to 610 434
    sleep .6
    snapshot "live"
    click 44 18
    sleep 2
    click 264 18
    sleep .6
    snapshot "saved"
    # Bypass delay, reset drive mix, leave both panels, reload and save again.
    click 420 78
    click 644 390 2
    click 880 18
    click 880 18
    echo "sendkey f4"; sleep .5
    echo "sendkey f4"; sleep .8
    click 676 270
    click 356 18
    snapshot "recall"
    click 264 18
    sleep .7
    click 880 18
    click 880 18
}

run_mouse_test fx yes "${1:-both}" "${2:-}"
for slot in SCOREA SCOREB; do
 mtype -i demo.img@@1048576 "::/$slot.LVT" > "$slot.lvt"
done
python3 - "$pass" <<'PY'
import struct, sys, zlib
from pathlib import Path

def score(name):
    b = Path(name + '.lvt').read_bytes()
    assert b[:4] == b'LVT1' and zlib.crc32(b[:-4]) == int.from_bytes(b[-4:], 'little')
    strips = [struct.unpack_from('<4h', b, 14 + b[12] + lane*41) for lane in range(8)]
    fx = struct.unpack('<4sB13h', b[-35:-4])
    print(name, strips[0], fx)
    assert strips[0][2:] == (500,500)
    assert fx == (b'FX01',15,1,0,24,32,40,4,0,0,0,1,12,45,26)
    return b[8:-4]

assert score("SCOREA") == score("SCOREB")
if sys.argv[1] == 'audio':
    print("PASS stereo playback and score recall")
    sys.exit(0)

def pixel(shot, x, y):
    data = Path(shot+'.ppm').read_bytes().split(b'\n', 3)[3]
    i = ((145 + y*12)*1024 + 48 + x*8)*3
    return data[i:i+3].hex()

assert pixel('undo', 30, 23) == 'efcd97'
for shot in ('live','recall'):
    assert pixel(shot, 36, 23) == 'accfe1'
    assert pixel(shot, 80, 32) == 'efcd97'
print("PASS stereo rack, EQ undo/redo, both sends, USB score recall")
PY
