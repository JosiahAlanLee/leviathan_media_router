#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Build l14-sse2 first. QEMU/KVM only. No physical drives, USB or host speakers.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
repo=$PWD
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
export QEMU_MODULE_DIR="${QEMU_MODULE_DIR:-$p/lib/x86_64-linux-gnu/qemu}"
export LD_LIBRARY_PATH="$p/lib/x86_64-linux-gnu:${LD_LIBRARY_PATH:-}"
fw=${OVMF_DIR:-$p/share/OVMF}
mode=${1:-midi}
work=$(mktemp -d "$PWD/target/hw.XXXXXX")
echo "Evidence $work"
cp target/uefi/leviathan-l14-sse2.img "$work/demo.img"
cd "$work"
cp "$fw/OVMF_VARS_4M.fd" vars.fd
usb=()
case $mode in
 midi)
    python3 "$repo/scripts/usb_midi_peer.py" >peer.log 2>&1 &
    peer=$!
    for _ in {1..40}; do if [[ -S midi.sock ]]; then break; fi; sleep .05; done
    test -S midi.sock
    usb=(-chardev socket,id=peer,path=midi.sock -device usb-redir,chardev=peer,bus=xhci.0)
    ;;
 amd-id|intel) ;;
 *) exit 2 ;;
esac
event() {
    echo "$2" > incoming
    mv incoming "packet-$1"
    sleep .55
}
key() { echo "sendkey $1"; sleep .42; }
{
 sleep 9
 if [[ $mode == midi ]]; then
    key f12; key f12
    key right; key right
    # Live audition on lane 2 while stopped, then two velocity-sensitive steps.
    event 0 "09 90 3c 64"
    event 1 "08 80 3c 00"
    key shift-2
    event 2 "09 90 40 67"
    event 3 "09 90 40 00"
    event 4 "09 93 46 5d"
    event 5 "0b b3 7b 00"
    sleep 1
    key f2
    key a; key f
    key f2
 else
    key apostrophe
    key f5; sleep 3; key spc; sleep 1
 fi
 key f3; key f10; echo "sendkey f10"
} | timeout -k 3 36 qemu-system-x86_64 -L "$p/share/qemu" -machine q35,accel=kvm -cpu host -m 256 -nodefaults -no-reboot -display none -monitor stdio -serial file:serial -nic none \
-drive "if=pflash,format=raw,readonly=on,file=$fw/OVMF_CODE_4M.fd" -drive if=pflash,format=raw,file=vars.fd \
-device qemu-xhci,id=xhci -drive file=demo.img,format=raw,if=none,id=stick -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 \
-device bochs-display,romfile= -device usb-kbd,bus=xhci.0 "${usb[@]}" -audiodev wav,id=hda0,path=monitor.wav,out.frequency=48000 \
-device intel-hda -device hda-output,audiodev=hda0 >monitor.log
mtype -i demo.img@@1048576 ::/LEV0001.TXT >guest.log
tail -14 guest.log
grep -q 'HDA teardown idle=true master_off=true flushed=true released=true restored=true closed=true' guest.log
grep -q 'USB power off .* xruns=0 misses=Some(0)' guest.log
if [[ $mode == amd-id ]]; then
 grep 'Multimedia 1022:15e3 class=040300' guest.log
 grep 'AMD HDA analog codec=0x1af40012 external_pins=1' guest.log
elif [[ $mode == midi ]]; then
 wait "$peer"
 grep 'USB MIDI active' guest.log
 grep -E 'USB MIDI released=true .*events=6 .*errors=0' guest.log
 for f in SCOREA SCOREB; do mtype -i demo.img@@1048576 "::/$f.LVT" > "$f.lvt"; done
 python3 - <<'PY'
import zlib
from pathlib import Path
def read(slot):
    b = Path(slot+'.lvt').read_bytes()
    assert b[:4]==b'LVT1' and zlib.crc32(b[:-4])==int.from_bytes(b[-4:], 'little')
    start=13+b[12]+8*41+4
    notes=[(r,l,b[i]&127,b[i+1]) for r in range(16) for l in range(8)
           for i in [start+r*106+l*13] if b[i]&128]
    print(slot,notes)
    assert notes==[(0,2,64,103),(1,2,70,93)]
    return b[8:-4]
assert read('SCOREA')==read('SCOREB')
PY
fi
python3 - <<'PY'
from array import array
import wave
with wave.open('monitor.wav') as w:
    assert w.getparams()[:3]==(2,2,48000)
    pcm=array('h', w.readframes(w.getnframes()))
    peaks=[max(map(abs,pcm[i::2])) for i in range(2)]
    print("Stereo peaks",peaks)
    assert min(peaks)>0
PY
echo "PASS $mode"
