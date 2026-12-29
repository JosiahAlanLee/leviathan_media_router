#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# After build_uefi.sh l14-sse2. The audio pass never captures screenshots.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/qemu_mouse.sh
gestures() {
    click 876 246
    click 452 30
    move_to 600 78; button 1; move_to 776 78; button 0
    sleep 2
    snapshot gyre
    click 180 30
    click 780 114
    sleep 2
    snapshot scope
    click 316 30
    click 884 186
    sleep 2
    snapshot ribbon
    for ((cycle=0; cycle<${VISUAL_CYCLES:-1}; cycle++)); do
        echo "sendkey 1"; sleep 1
        echo "sendkey 2"; sleep 1
        echo "sendkey 3"; sleep 1
    done
    click 868 30
    sleep .8
    snapshot back
    click 188 270
    sleep 2
}
run_mouse_test visuals yes "${1:-both}" "${2:-}"
python3 - "$pass" <<'PY'
import re, sys
from pathlib import Path
log = Path('guest.log').read_text()
counts = re.search(r'Visual frames gyre=(\d+) scope=(\d+) ribbon=(\d+)', log)
assert counts and min(map(int, counts.groups())) >= 20, log
print(counts.group(), re.search(r'max_display_us=\d+', log).group())
if sys.argv[1] == 'visual':
    def canvas(name):
        b = Path(name+'.ppm').read_bytes().split(b'\n', 3)[3]
        return b''.join(b[3*(1024*y+64):3*(1024*y+544)] for y in range(208,368))
    for i, name in enumerate(('gyre','scope','ribbon')):
        b = Path(name+'.ppm').read_bytes().split(b'\n', 3)[3]
        offset = 3*(1024*169+48+(2+16*i)*8)
        assert b[offset:offset+3].hex() == '4b6373', name
    images = [canvas(n) for n in ('gyre','scope','ribbon','back')]
    assert len(set(images)) == 4
    for data in images[:3]:
        assert len(set(zip(data[::3],data[1::3],data[2::3]))) >= 2
    assert bytes.fromhex('e8a038') in images[2] or bytes.fromhex('2f628d') in images[2]
print('PASS', sys.argv[1], 'visual deck and stereo playback')
PY
