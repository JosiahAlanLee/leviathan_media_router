#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Requires KVM. Run after scripts/build_uefi.sh l14-sse2. All writes go to disposable images.
set -euo pipefail
cd "$(dirname "$0")/.."
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
fw=${OVMF_DIR:-$p/share/OVMF}
work=$(mktemp -d "$PWD/target/mixdesk.XXXXXX")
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

 # Drag lane 0 across a strip boundary, undo the whole gesture and redo.
 click 676 270
 move_to 68 396; button 1; move_to 220 316; button 0
 click 128 18
 echo "screendump undo.ppm"
 click 196 18
 click 44 18
 # Adjust pan and both sends during playback. Mute lane 3.
 click 156 78
 click 316 114
 click 404 150
 click 404 414
 move_to 610 434
 sleep .5
 echo "screendump live.ppm"
 click 44 18
 sleep 2
 click 264 18
 sleep .6
 echo "screendump saved.ppm"
 # Change the mix, return to the editor and restore from disk.
 click 404 414
 click 404 150 2
 click 880 18
 echo "sendkey f4"; sleep .5
 echo "sendkey f4"; sleep .8
 echo "sendkey 8"; sleep .6
 click 676 270
 echo "screendump recall.ppm"
 click 264 18
 sleep .7
 click 880 18
 echo "screendump roll.ppm"
 echo "sendkey f3"; sleep .6
 echo "sendkey f10"; sleep .6
 echo "sendkey f10"
} | timeout -k 3 90 qemu-system-x86_64 -L "$p/share/qemu" -machine q35,accel=kvm -cpu host -m 256 -nodefaults -no-reboot -display none -monitor stdio -serial file:serial -nic none \
-drive "if=pflash,format=raw,readonly=on,file=$fw/OVMF_CODE_4M.fd" -drive if=pflash,format=raw,file=vars.fd \
-device qemu-xhci,id=xhci -drive file=demo.img,format=raw,if=none,id=stick -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 \
-device bochs-display,romfile= -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0 -audiodev wav,id=hda0,path=monitor.wav,out.frequency=48000 \
-device intel-hda -device hda-output,audiodev=hda0 >monitor.log
for f in *.ppm; do ffmpeg -v error -y -i "$f" "${f%.ppm}.png"; done
mtype -i demo.img@@1048576 ::/LEV0001.TXT > guest.log
for slot in SCOREA SCOREB; do
 mtype -i demo.img@@1048576 "::/$slot.LVT" > "$slot.lvt"
done
python3 - <<'PY'
import struct, wave, zlib
from pathlib import Path
from array import array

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
log = Path("guest.log").read_text()
assert 'xruns=0 misses=Some(0)' in log and 'HDA cutout' not in log
with wave.open('monitor.wav') as w:
    assert w.getparams()[:3] == (2, 2, 48000)
    samples = array('h', w.readframes(w.getnframes()))
    assert all(any(samples[ch::2]) for ch in range(2))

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
