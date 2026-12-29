#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Run after scripts/build_uefi.sh l14-sse2. All writes go to disposable images.
set -euo pipefail
cd "$(dirname "$0")/.."
repo=$PWD
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
fw=${OVMF_DIR:-$p/share/OVMF}
work=$(mktemp -d "$PWD/target/meter.XXXXXX")
echo "Evidence $work"
cp target/uefi/leviathan-l14-sse2.img "$work/demo.img"
export QEMU_MODULE_DIR="${QEMU_MODULE_DIR:-$p/lib/x86_64-linux-gnu/qemu}"
export LD_LIBRARY_PATH="$p/lib/x86_64-linux-gnu:${LD_LIBRARY_PATH:-}"
fixture="$work/stress.lvt"
slot=A
if [[ ${STRESS:-0} == 1 ]]; then
 LEVIATHAN_METER_FIXTURE="$fixture" cargo test --locked --offline --lib aligned_kicks
 slot=B
fi
cd "$work"
if [[ ${STRESS:-0} == 1 ]]; then
 mcopy -i demo.img@@1048576 "$fixture" ::/SCOREA.LVT
fi
cp "$fw/OVMF_VARS_4M.fd" vars.fd
{
 for ((i=0;i<480;i++)); do
   if [[ -s monitor.wav ]] && (( $(stat -c %s monitor.wav) > 48000 )); then break; fi
   sleep .25
 done
 sleep 2
 echo "screendump idle.ppm"
 echo "sendkey shift-comma 35"; sleep 1.5
 echo "sendkey shift-comma 35"; sleep 1.5
 echo "sendkey shift-dot 35"; sleep 1.5
 echo "sendkey f5 35"; sleep 7
 echo "screendump mix.ppm"
 echo "sendkey 8 35"; sleep 3
 echo "screendump roll.ppm"
 echo "sendkey spc 35"; sleep 10
 echo "screendump stop.ppm"
 echo "sendkey 8 35"; sleep 3
 echo "sendkey f2 35"; sleep 1.5
 echo "sendkey f3 35"; sleep 1.5
 echo "sendkey f10 35"; sleep 1.5
 echo "sendkey f10"
} | timeout -k 3 200 qemu-system-x86_64 -L "$p/share/qemu" -machine q35,accel=tcg -icount shift=0,sleep=on -cpu max -m 256 -nodefaults -no-reboot -display none -monitor stdio -serial file:serial -nic none \
-drive "if=pflash,format=raw,readonly=on,file=$fw/OVMF_CODE_4M.fd" -drive if=pflash,format=raw,file=vars.fd \
-device qemu-xhci,id=xhci -drive file=demo.img,format=raw,if=none,id=stick -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 \
-device bochs-display,romfile= -device usb-kbd,bus=xhci.0 -audiodev wav,id=hda0,path=monitor.wav,out.frequency=48000 \
-device intel-hda -device hda-output,audiodev=hda0 >monitor.log
mtype -i demo.img@@1048576 ::/LEV0001.TXT >guest.log
tail -14 guest.log
mtype -i demo.img@@1048576 "::/SCORE$slot.LVT" >saved.lvt
python3 "$repo/scripts/check_tracker_meter.py" "${STRESS:-0}"
for f in *.ppm; do ffmpeg -v error -y -i "$f" "${f%.ppm}.png"; done
