#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/qemu_mouse.sh
gestures() {
    echo "sendkey 8"; sleep .6
    click 60 438
    click 444 342
    click 428 306
    move_to 656 458
    snapshot curve
    click 140 318
    click 516 306
    move_to 356 426; button 1
    sleep .7
    move_to 356 354; sleep .7
    snapshot live
    button 0
    click 192 270
    sleep 2
    click 292 270
    snapshot undo
    click 376 270
    echo "sendkey f2"; sleep 1
    click 596 306
    echo "sendkey f4"; sleep .5
    echo "sendkey f4"; sleep 1
    snapshot recall
    echo "sendkey f2"; sleep 1
    echo "sendkey 8"; sleep .5
}
run_mouse_test automation yes "${1:-both}" "${2:-}"
for slot in SCOREA SCOREB; do
    mtype -i demo.img@@1048576 "::/$slot.LVT" > "$slot.lvt"
done
python3 - "$pass" <<'PY'
import sys
import zlib
from pathlib import Path

def score(name):
    b = Path(name + '.lvt').read_bytes()
    assert b[:4] == b'LVT1' and zlib.crc32(b[:-4]) == int.from_bytes(b[-4:], 'little')
    a = b[-46:-4]
    print(name, list(a))
    assert a[:7] == b'AU01\0\0\2' and a[7] < 15 and 85 < a[15] <= 100
    assert a[23:26] == b'\1\0\1'
    points = [v for v in a[26:] if v != 255]
    assert len(points) >= 5 and max(points)-min(points) >= 50
    return b[8:-4]

assert score("SCOREA") == score("SCOREB")
if sys.argv[1] == "visual":
    def pixel(name, col, row):
        image = Path(name + ".ppm").read_bytes().split(b"\n", 3)[3]
        index = ((149 + row*12)*1024 + 48 + col*8)*3
        return image[index:index+3].hex()

    assert pixel("curve", 50, 25) == "accfe1"
    assert pixel("live", 60, 25) == "efcd97"
    assert pixel("undo", 6, 35) != "efcd97"
    assert pixel("recall", 6, 35) == "efcd97"
print("PASS smooth curve, live recording, stereo playback and score recall")
PY
