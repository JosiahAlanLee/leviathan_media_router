#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Run after scripts/build_uefi.sh l14-sse2. All writes go to disposable images.
set -euo pipefail
cd "$(dirname "$0")/.."
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
fw=${OVMF_DIR:-$p/share/OVMF}
work=$(mktemp -d "$PWD/target/instruments.XXXXXX")
echo "Evidence $work"
cp target/uefi/leviathan-l14-sse2.img "$work/demo.img"
export QEMU_MODULE_DIR="${QEMU_MODULE_DIR:-$p/lib/x86_64-linux-gnu/qemu}"
export LD_LIBRARY_PATH="$p/lib/x86_64-linux-gnu:${LD_LIBRARY_PATH:-}"
cd "$work"
cp "$fw/OVMF_VARS_4M.fd" vars.fd
{
 sleep 9

 echo "info mice"; sleep .3
 mouse_id=$(sed -n 's/.*Mouse #\([0-9]*\): QEMU HID Mouse.*/\1/p' monitor.log | head -1)
 test -n "$mouse_id"
 echo "mouse_set $mouse_id"
 echo "info mice"
 for i in {1..6}; do echo "mouse_move -100 -100"; sleep .12; done
 mx=0; my=0
 move_to() {
     local dx dy
     while (( mx != $1 || my != $2 )); do
         dx=$(($1-mx)); dy=$(($2-my))
         dx=$((dx>100 ? 100 : dx< -100 ? -100 : dx))
         dy=$((dy>100 ? 100 : dy< -100 ? -100 : dy))
         echo "mouse_move $dx $dy"
         mx=$((mx+dx)); my=$((my+dy))
         sleep .14
     done
 }
 button() { echo "mouse_button $1"; sleep .23; }
 click() { move_to "$1" "$2"; button "${3:-1}"; button 0; }

 # Tracker lane 2 header, select Acid Lead, then cancel.
 click 284 42
 click 228 126
 echo "screendump picker.ppm"
 click 772 438
 click 284 42
 click 228 126
 click 868 438
 # Cancel a live parameter edit on the assigned Acid Lead.
 click 284 42
 click 300 330
 click 772 438
 echo "screendump tracker.ppm"
 echo "sendkey 8"; sleep .6
 # Roll toolbar, switch target to lane 4, choose the last machine.
 click 852 270
 click 40 114
 click 588 282
 # Drag Pluck to 75%, nudge to 76%, set Decay and reset Bright.
 move_to 156 330; button 1; move_to 264 330; button 0
 click 316 330
 click 392 330
 click 628 330
 click 628 330 2
 click 900 330
 click 156 366
 click 428 366
 click 592 366
 click 864 366
 move_to 500 400
 echo "screendump harp.ppm"
 click 868 438
 click 288 270
 echo "sendkey f2"; sleep .8
 click 376 270
 echo "sendkey f2"; sleep .8
 click 288 270
 echo "sendkey f4"; sleep .5
 echo "sendkey f4"; sleep .8
 echo "screendump restored.ppm"
 click 852 270
 click 40 114
 move_to 500 400
 echo "screendump recalled.ppm"
 echo "sendkey esc"; sleep .5
 # Optional full catalog pass. Reopen after each assignment and verify its star.
 if [[ ${ALL_MACHINES:-0} == 1 ]]; then
   click 852 270
   for i in {0..37}; do
     click "$((228+400*(i/19)))" "$((66+12*(i%19)))"
     echo "sendkey ret"; sleep .35
     echo "sendkey shift-slash"; sleep .4
     echo "screendump assigned-$i.ppm"
   done
   echo "sendkey esc"; sleep .5
 fi
 echo "sendkey f3"; sleep .6
 echo "sendkey f10"; sleep .6
 echo "sendkey f10"
} | timeout -k 3 180 qemu-system-x86_64 -L "$p/share/qemu" -machine q35,accel=tcg -cpu max -m 256 -nodefaults -no-reboot -display none -monitor stdio -serial file:serial -nic none \
-drive "if=pflash,format=raw,readonly=on,file=$fw/OVMF_CODE_4M.fd" -drive if=pflash,format=raw,file=vars.fd \
-device qemu-xhci,id=xhci -drive file=demo.img,format=raw,if=none,id=stick -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 \
-device bochs-display,romfile= -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0 -audiodev none,id=hda0 \
-device intel-hda -device hda-output,audiodev=hda0 >monitor.log
for f in picker.ppm tracker.ppm harp.ppm restored.ppm recalled.ppm; do ffmpeg -v error -y -i "$f" "${f%.ppm}.png"; done
for f in SCOREA SCOREB; do
 mtype -i demo.img@@1048576 "::/$f.LVT" > "$f.lvt"
done
python3 - <<'PY'
from pathlib import Path
import os
import zlib
import struct

def score(slot):
    data = Path(slot + '.lvt').read_bytes()
    assert data[:4] == b'LVT1'
    assert zlib.crc32(data[:-4]) == int.from_bytes(data[-4:], 'little')
    start = 13 + data[12]
    ids = list(data[start:start+8*41:41])
    print(slot, ids)
    def params(lane):
        return struct.unpack_from('<8f', data, start + lane*41 + 9)
    assert abs(params(2)[0] - 0.35) < 1e-6, params(2)
    if slot == 'SCOREB':
        expected = [.76, .25, .58, 1., 0., .50, .25, .75]
        assert all(abs(x-y) < 1e-6 for x, y in zip(params(4), expected)), params(4)
        print("Verified all eight patch values including drag, nudge and reset")
    return ids, data[start+8*41:-4]

a, bank = score('SCOREA')
b, restored = score('SCOREB')
assert a == [0, 13, 5, 14, 4, 5, 0, 0]
assert b == [0, 13, 5, 14, 37, 5, 0, 0]
assert bank == restored
for shot, x, y in [('picker', 20, 10), ('harp', 70, 23), ('restored', 112, 4)]:
    rgb = Path(shot + '.ppm').read_bytes().split(b'\n', 3)[3]
    pos = ((145 + y*12)*1024 + 48 + x*8)*3
    assert rgb[pos:pos+3].hex() == '4b6373', shot
def controls(name):
    rgb = Path(name + '.ppm').read_bytes().split(b'\n', 3)[3]
    return b''.join(rgb[(y*1024+176)*3:(y*1024+976)*3] for y in range(144+26*12,144+31*12))
assert controls('harp') == controls('recalled')
if os.environ.get("ALL_MACHINES") == "1":
    for i in range(38):
        rgb = Path(f'assigned-{i}.ppm').read_bytes().split(b'\n', 3)[3]
        x, y = 48 + (17 + 50*(i//19))*8, 144 + (5 + i%19)*12
        cell = b''.join(rgb[((y+r)*1024+x)*3:((y+r)*1024+x+8)*3] for r in range(12))
        assert bytes.fromhex('4b6373') in cell and bytes.fromhex('e6edf3') in cell, i
    print("All 38 assignments verified by the selected row and assigned marker")
print("Mouse picker, lane targeting, undo/redo and score restoration passed")
PY
