#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/qemu_mouse.sh
gestures() {
    click 148 6
    click 304 78
    snapshot selected
    click 100 78
    click 60 30
    sleep .5
    snapshot session
    click 276 354
    snapshot lane
    click 212 6
    click 276 6
    snapshot roll
    click 332 6
    snapshot synth
    click 388 6
    snapshot mixer
    click 436 6
    snapshot fx
    click 492 6
    sleep 2
    snapshot visuals
    click 548 6
    snapshot guarded
    click 604 6
    snapshot system
    click 748 6
    sleep 2
    click 548 6
    sleep .6
    snapshot files
    click 212 6
    sleep .6
    snapshot tracker
}
run_mouse_test navigation yes "${1:-both}" "${2:-}"
grep -E 'Visual frames gyre=[1-9]' guest.log
if [[ $pass == visual ]]; then
python3 - <<'PY'
from pathlib import Path

def pixel(name,x,y):
    data=Path(name+".ppm").read_bytes().split(b'\n',3)[3]
    offset=3*((145+y*12)*1024+48+x*8)
    return data[offset:offset+3].hex()

for name,x in zip(('session','tracker','roll','synth','mixer','fx','visuals','files','system','guarded'),(14,23,32,38,45,52,56,65,72,56)):
    assert pixel(name,x,0)=='accfe1',(name,pixel(name,x,0))
assert pixel('lane',32,0)=='accfe1'
assert pixel('selected',30,6)=='4b6373'
assert pixel('session',2,6)=='4b6373'
print("PASS all nine destinations, selection and playback file guard")
PY
fi
