#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Run after scripts/build_uefi.sh l14-sse2. All writes go to disposable images.
set -euo pipefail
cd "$(dirname "$0")/.."
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
fw=${OVMF_DIR:-$p/share/OVMF}
work=$(mktemp -d "$PWD/target/browser.XXXXXX")
echo "Evidence $work"
cp target/uefi/leviathan-l14-sse2.img "$work/demo.img"
export QEMU_MODULE_DIR="${QEMU_MODULE_DIR:-$p/lib/x86_64-linux-gnu/qemu}"
export LD_LIBRARY_PATH="$p/lib/x86_64-linux-gnu:${LD_LIBRARY_PATH:-}"
cd "$work"
cp "$fw/OVMF_VARS_4M.fd" vars.fd
{
 sleep 9
 echo "sendkey f2"; sleep .8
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

 click 764 270
 click 768 30
 echo "screendump saved.ppm"
 click 780 438
 echo "sendkey z"; sleep .5
 echo "sendkey 8"; sleep .5
 click 764 270
 click 768 30
 click 60 78
 click 228 90
 echo "screendump files.ppm"
 click 864 438
 echo "screendump confirm.ppm"
 click 864 438
 sleep .5
 echo "screendump restored.ppm"
 echo "sendkey f2"; sleep .8
 echo "sendkey f3"; sleep .6
 echo "sendkey f10"; sleep .6
 echo "sendkey f10"
} | timeout -k 3 65 qemu-system-x86_64 -L "$p/share/qemu" -machine q35,accel=tcg -cpu max -m 256 -nodefaults -no-reboot -display none -monitor stdio -serial file:serial -nic none \
-drive "if=pflash,format=raw,readonly=on,file=$fw/OVMF_CODE_4M.fd" -drive if=pflash,format=raw,file=vars.fd \
-device qemu-xhci,id=xhci -drive file=demo.img,format=raw,if=none,id=stick -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 \
-device bochs-display,romfile= -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0 -audiodev none,id=hda0 \
-device intel-hda -device hda-output,audiodev=hda0 >monitor.log
for f in *.ppm; do ffmpeg -v error -y -i "$f" "${f%.ppm}.png"; done
for f in SCOREA SCOREB SONG00 SONG01; do
 mtype -i demo.img@@1048576 "::/$f.LVT" > "$f.lvt"
done
cmp SCOREA.lvt SONG00.lvt
! cmp -s SONG00.lvt SONG01.lvt || exit 1
cmp -i 8 -n "$(($(stat -c %s SONG00.lvt)-12))" SONG00.lvt SCOREB.lvt
echo "Mouse snapshot and restore passed"
