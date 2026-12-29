#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Requires KVM. Run after scripts/build_uefi.sh l14-sse2. All writes go to disposable images.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/qemu_mouse.sh

gestures() {
    # Drag lane 0 across a strip boundary, undo the whole gesture and redo.
    click 676 270
    move_to 68 396; button 1; move_to 220 316; button 0
    click 128 18
    snapshot "undo"
    click 196 18
    click 44 18
    # Adjust pan and both sends during playback. Mute lane 3.
    click 156 78
    click 316 114
    click 404 150
    click 404 414
    move_to 610 434
    sleep .5
    snapshot "live"
    click 44 18
    sleep 2
    click 264 18
    sleep .6
    snapshot "saved"
    # Change the mix, return to the editor and restore from disk.
    click 404 414
    click 404 150 2
    click 880 18
    echo "sendkey f4"; sleep .5
    echo "sendkey f4"; sleep .8
    echo "sendkey 8"; sleep .6
    click 676 270
    snapshot "recall"
    click 264 18
    sleep .7
    click 880 18
    snapshot "roll"
}

run_mouse_test mixer yes "${1:-both}" "${2:-}"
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
    print(name, strips, b[10])
    assert strips[0][0] == 500 and strips[1][1] == -500
    assert strips[2][2] == 750 and strips[3][3] == 500
    assert b[10] == 0xf7
    return b[8:-4]

assert score("SCOREA") == score("SCOREB")
if sys.argv[1] == 'audio':
    print("PASS stereo playback and score recall")
    sys.exit(0)

def pixel(shot, x, y):
    data = Path(shot+'.ppm').read_bytes().split(b'\n', 3)[3]
    i = ((145 + y*12)*1024 + 48 + x*8)*3
    return data[i:i+3].hex()

# A single undo must restore 78% (row 22). Redo returns to 50% (row 26).
assert pixel('undo', 8, 22) == 'efcd97'
for shot in ('live', 'recall'):
    assert pixel(shot, 8, 26) == 'accfe1'
    assert pixel(shot, 44, 34) == 'efcd97'
assert pixel('live', 7, 2) == pixel('live', 42, 2) == 'abd3b4'
assert pixel('roll', 112, 4) == '4b6373'
print("PASS live stereo mix, mute, sends, USB save and recall from piano roll")
PY
