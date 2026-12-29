#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Exercise OVMF Secure Boot on throwaway copies. No host drives, NIC or audio.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
repo=$PWD
profile=${1:-l14-sse2}
suite=${2:-standard}
case "$profile/$suite" in
  */standard|workstation-release/visual|workstation-release/audio|workstation-release/both) ;;
  *) echo "Expected workstation-release [standard|visual|audio|both]" >&2; exit 2 ;;
esac
case "$profile" in
  l14-sse2) cd target/uefi/private ;;
  workstation-release) cd target/uefi/private-workstation-release ;;
  *) echo "Unknown profile" >&2; exit 2 ;;
esac
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
fw=${OVMF_DIR:-$p/share/OVMF}
code="$fw/OVMF_CODE_4M.secboot.fd"
vars="$fw/OVMF_VARS_4M.fd"
if [[ ! -f "$code" && ! -f "$vars" ]]; then
    code="$fw/OVMF_CODE.secboot.fd"
    vars="$fw/OVMF_VARS.fd"
fi
sha256sum "$code" "$vars"
if [[ "$profile" == workstation-release ]]; then
    trusted="${XDG_DATA_HOME:-$HOME/.local/share}/leviathan-efi/dev-signing/db.pem"
    python3 "$repo/scripts/workstation_provenance.py" verify . "$trusted"
    if grep -aqE 'Shell/Files|F3 shell|SHELL: STATUS|HDA_PIN_MUX|NET_CFG|HDA_DUMP|K/L check|AUTORUN.CFG' BOOTX64.EFI; then
        echo "Unexpected development command marker" >&2
        exit 1
    fi
else
    sha256sum -c SHA256SUMS
    sbverify --cert db.pem BOOTX64.EFI
fi
run=$(mktemp -d "$PWD/test.XXXXXX")
echo "Evidence: $run"
cd "$run"
guid=$(cat /proc/sys/kernel/random/uuid)
for role in PK KEK; do
    openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 7 \
      -subj "/CN=Disposable OVMF $role/" -keyout /dev/null -out "$role.pem" 2> "$role.log"
done
virt-fw-vars -i "$vars" --set-pk "$guid" PK.pem \
  --add-kek "$guid" KEK.pem --add-db "$guid" ../db.pem --sb -o enrolled.fd
virt-fw-vars -i enrolled.fd -p -v > enrollment.txt
# Change a log message in a disposable test fixture, leaving the PE structure intact.
python3 - <<'PY'
from pathlib import Path
data = Path('../BOOTX64.EFI').read_bytes()
marker = b'USB TRACKER READY'
if data.count(marker) != 1:
    raise SystemExit('Expected one tracker readiness marker')
Path('modified.efi').write_bytes(data.replace(marker, b'USB TRACKER READX'))
PY
modes=(signed unsigned modified)
if [[ "$profile" == workstation-release ]]; then modes+=(mouse roll blocks unsupported cutout nocodec stall); fi
# Each split run independently proves that firmware rejects invalid images.
if [[ $suite != standard ]]; then modes=(unsigned modified); fi
for mode in "${modes[@]}"; do
    controller=intel-hda
    if [[ $mode == unsupported ]]; then controller=ich9-intel-hda; fi
    pointer=()
    if [[ $mode == mouse ]]; then pointer=(-device usb-mouse,bus=xhci.0); fi
    codec=(-device hda-output,audiodev=hda0)
    if [[ $mode == nocodec ]]; then codec=(); fi
    cp ../signed.img "$mode.img"
    cp enrolled.fd "$mode.fd"
    disk="$mode.img@@1048576"
    if [[ $mode == unsigned || $mode == modified ]]; then
        file=modified.efi
        if [[ $mode == unsigned ]]; then file=../unsigned.efi; fi
        if sbverify --cert ../db.pem "$file" > "$mode.verify" 2>&1; then
            echo "Unexpected valid signature for $mode"; exit 1
        fi
        mcopy -o -i "$disk" "$file" ::/EFI/BOOT/BOOTX64.EFI
        mtype -i "$disk" ::/EFI/BOOT/BOOTX64.EFI | cmp - "$file"
    fi
    {
      sleep 8
      if [[ $mode == signed && "$profile" == workstation-release ]]; then
          echo "info registers"
          echo "info mem"
      fi
      if [[ $suite == standard ]]; then echo "screendump $mode.ppm"; fi
      sleep .5
      if [[ $mode == mouse ]]; then
          # Relative USB reports, one logical pixel per OVMF mouse count.
          echo "info mice"; sleep .3
          mouse_id=$(sed -n 's/.*Mouse #\([0-9]*\): QEMU HID Mouse.*/\1/p' "$mode.monitor" | head -1)
          test -n "$mouse_id"
          echo "mouse_set $mouse_id"
          echo "info mice"
          for key in f12 f12; do echo "sendkey $key"; sleep .3; done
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
          click 172 78
          for key in z up bracket_right equal; do echo "sendkey $key"; sleep .24; done
          button 1; move_to 284 90; button 0
          echo "screendump grid-drag.ppm"
          for key in f9 right right down down f10 esc; do echo "sendkey $key"; sleep .24; done
          click 172 78
          click 64 270
          move_to 168 162; button 1; move_to 264 102; button 0
          click 360 138
          click 360 138 2
          click 288 270
          echo "sendkey f2"; sleep .6
          click 376 270
          click 176 270
          move_to 272 100
          sleep 1
          echo "screendump mouse-roll.ppm"
          click 176 270
          sleep 1
          for key in f2 f3 f10; do echo "sendkey $key"; sleep .6; done
      elif [[ $mode == roll ]]; then
          # Start in the grid, overwrite the locked note in the roll, then undo in the grid.
          for key in f12 f12 z home tab minus minus minus bracket_right equal 8 up up 4 8 a f2; do
              echo "sendkey $key"; sleep .35
          done
          # Redo in the roll, add a second lane, then play and switch views live.
          for key in 8 f home right right up 4 right up up 4 pgdn home z right x pgup home f5; do
              echo "sendkey $key"; sleep .27
          done
          sleep 1
          echo "screendump piano.ppm"
          for key in 8 8 spc; do echo "sendkey $key"; sleep .6; done
          sleep 1
          for key in f2 f3 f10; do echo "sendkey $key"; sleep .6; done
      elif [[ $mode == blocks ]]; then
          # Make a phrase with a lock and a rest, then select it backwards.
          for key in f12 f12 z x c home bracket_right equal right v down b up 1 left up up f9 \
              right right down down down down f10 equal slash; do
              echo "sendkey $key"; sleep .24
          done
          echo "screendump block.ppm"
          # Cut the transposed copy, move to pattern 1 and reverse both pitch changes.
          for key in f2 backspace pgdn f10 minus comma a f f2 f3 f10; do
              echo "sendkey $key"; sleep .4
          done
      elif [[ $mode == unsupported || $mode == cutout || $mode == nocodec || $mode == stall ]]; then
          if [[ $mode == cutout || $mode == stall ]]; then
              echo "sendkey apostrophe"; sleep .5
              echo "sendkey f5"; sleep 1
              if [[ $mode == stall ]]; then
                  # Suspend only this test's QEMU process so WALCLK advances
                  # while the guest misses several full rings.
                  pid=$(cat "$mode.pid")
                  kill -STOP "$pid"
                  sleep .16
                  kill -CONT "$pid"
              else
                  echo "sendkey backslash"
              fi
              sleep .6
          fi
          echo "sendkey f3"; sleep .6
          echo "sendkey f10"; sleep .5
      elif [[ $mode == signed ]]; then
          if [[ "$profile" == workstation-release ]]; then
              # Save the undone edit, then redo, clear the bank and undo the clear.
              for key in f3 esc z a f2 f f12 f12 a f2 f4 f4 f5; do
                  echo "sendkey $key"; sleep .4
                  if [[ $key == f2 && ! -e undo.ppm ]]; then echo "screendump undo.ppm"; fi
              done
              sleep 2
              echo "sendkey spc"; sleep .6
              echo "sendkey p"; sleep 11
              echo "screendump take.ppm"; sleep .5
              echo "sendkey f3"; sleep .6
              echo "sendkey f10"; sleep .5
          else
              echo "sendkey f5"; sleep 3
              for key in spc f3 f10 f10; do echo "sendkey $key"; sleep .5; done
          fi
      else
          echo quit
      fi
    } | timeout -k 3 45 qemu-system-x86_64 -pidfile "$mode.pid" -L "$p/share/qemu" \
      -machine q35,accel=kvm,smm=on -global driver=cfi.pflash01,property=secure,value=on \
      -cpu host -m 256 -nodefaults -no-reboot -display none -monitor stdio \
      -serial "file:$mode.serial" -nic none \
      -drive "if=pflash,format=raw,readonly=on,file=$code" \
      -drive "if=pflash,format=raw,file=$mode.fd" \
      -device qemu-xhci,id=xhci -drive "file=$mode.img,format=raw,if=none,id=stick" \
      -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 -device bochs-display,romfile= \
      -device usb-kbd,bus=xhci.0 "${pointer[@]}" -audiodev none,id=hda0 -device "$controller" \
      "${codec[@]}" > "$mode.monitor"
    mdir -i "$disk" ::/ > "$mode.dir"
    if [[ $mode == signed || $mode == mouse || $mode == roll || $mode == blocks || $mode == cutout || $mode == nocodec || $mode == stall ]]; then
        mtype -i "$disk" ::/LEV0001.TXT > "$mode.log"
        grep 'HDA owned BAR0 verified' "$mode.log"
        grep 'HDA teardown idle=true master_off=true flushed=true released=true restored=true closed=true' "$mode.log"
        test "$(grep -c 'HDA teardown' "$mode.log")" = 1
        grep 'USB power off' "$mode.log"
    fi
    if [[ $mode == unsupported ]]; then
        mtype -i "$disk" ::/LEV0001.TXT > unsupported.log
        grep 'Multimedia 8086:293e' unsupported.log
        grep 'USB TRACKER READY audio=false' unsupported.log
        grep 'USB power off' unsupported.log
        if grep -Eq 'HDA owned|HDA teardown|HDA starting codec probe|HDA stop' unsupported.log; then
            echo "Unexpected hardware access" >&2
            exit 1
        fi
    elif [[ $mode == mouse ]]; then
        grep -aE '^\* Mouse #[0-9]+: QEMU HID Mouse' mouse.monitor
        if grep -q 'USB boot mouse active' mouse.log; then
            grep 'USB mouse released=true' mouse.log
        fi
        grep -E 'music_blocks=[1-9]' mouse.log
        for slot in A B; do
            mcopy -i "$disk" "::/SCORE$slot.LVT" "mouse$slot.lvt"
        done
        python3 - <<'PY'
from pathlib import Path
import zlib

for seq, slot in enumerate("AB", 1):
    data = Path(f"mouse{slot}.lvt").read_bytes()
    if (data[:4] != b"LVT1" or int.from_bytes(data[4:8],"little") != seq
            or zlib.crc32(data[:-4]) != int.from_bytes(data[-4:],"little")):
        raise SystemExit("Invalid mouse test score")
    start = 13 + data[12] + 8*41 + 4
    active = {}
    for row in range(16):
        for lane in range(8):
            i = start + row*106 + lane*13
            if data[i] & 128:
                active[lane,row] = (data[i] & 127, data[i+4])
    expected = {(3,4):(60,2), (1,4):(65,2)}
    if slot == "A":
        expected[1,6] = (62,0)
    if active != expected:
        raise SystemExit(f"Mouse edits in {slot}: {active}, expected {expected}")
print("Verified USB mouse grid selection, block copy, roll drag, note placement and erase")
PY
    elif [[ $mode == roll ]]; then
        for slot in A B; do
            mcopy -i "$disk" "::/SCORE$slot.LVT" "roll$slot.lvt"
        done
        grep -E 'music_blocks=[1-9]' roll.log
        python3 - <<'PY'
from pathlib import Path
import zlib

def lane(slot, generation, index):
    data = Path(f"roll{slot}.lvt").read_bytes()
    if (data[:4] != b"LVT1" or int.from_bytes(data[4:8],"little") != generation
            or zlib.crc32(data[:-4]) != int.from_bytes(data[-4:],"little")):
        raise SystemExit("Invalid piano roll save")
    base = 13 + data[12] + 8 * 41 + 2 + 2 + index * 13
    return [data[i:i+13] for i in range(base, base + 16*106, 106)]

before, after = lane("A", 1, 0), lane("B", 2, 0)
def notes(cells):
    return {i: n[0] & 127 for i, n in enumerate(cells) if n[0] & 128}
if (notes(before) != {0:60} or notes(after) != {0:62, 2:63, 4:65}
        or notes(lane("B", 2, 1)) != {0:60, 2:62}
        or before[0][4] != 2 or before[0][1:] != after[0][1:]):
    raise SystemExit("Piano roll notes, history or sound lock mismatch")
print("Verified cross-view undo/redo, two piano roll lanes and preserved sound lock")
PY
    elif [[ $mode == blocks ]]; then
        for slot in A B; do
            mcopy -i "$disk" "::/SCORE$slot.LVT" "block$slot.lvt"
        done
        python3 - <<'PY'
from pathlib import Path
import zlib

def read(slot, generation):
    data = Path(f"block{slot}.lvt").read_bytes()
    assert data[:4] == b"LVT1" and int.from_bytes(data[4:8], "little") == generation
    assert zlib.crc32(data[:-4]) == int.from_bytes(data[-4:], "little")
    return data

def block(data, pattern, lane, row):
    start = 13 + data[12] + 8 * (1 + 8 + 8 * 4)
    stride = 2 + 8 * 13
    result = []
    for r in range(row, row + 3):
        pos = start + pattern * (2 + 16 * stride) + 2 + r * stride + 2 + lane * 13
        result.extend((data[pos:pos+13], data[pos+13:pos+26]))
    return result

a, b = read("A", 1), read("B", 2)
original = block(a, 0, 0, 0)
assert [n[0] & 127 if n[0] & 128 else None for n in original] == [60,65,62,None,64,67]
assert original[0][4] == 2
moved = block(a, 0, 2, 4)
for old, new in zip(original, moved):
    assert new[0] == old[0] + (13 if old[0] & 128 else 0)
    assert new[1:] == old[1:]
assert block(b, 0, 0, 0) == original
assert block(b, 0, 2, 4) == [original[3]] * 6
assert block(b, 1, 0, 0) == original
print("Verified 2x3 block copy, cut, cross-pattern paste, locks, rests and +/-13 semitones")
PY
    elif [[ $mode == cutout ]]; then
        grep 'Manual monitor cutout' cutout.log
        grep -E 'monitor_peak=[1-9]' cutout.log
    elif [[ $mode == stall ]]; then
        grep 'HDA cutout overload=true' stall.log
        grep -E 'monitor_peak=[1-9]' stall.log
        # A stall inside poll_and_fill can trip the ring deadline before
        # the next xrun sample. Require one of the two overload signals.
        if ! grep 'HDA xrun at_us=' stall.log; then
            awk -F 'batch_us=' '/HDA cutout overload=true/ && $2+0 >= 31*1333 { ok=1 } END { exit !ok }' stall.log
        fi
    elif [[ $mode == nocodec ]]; then
        grep 'HDA init failed NoCodecPresent' nocodec.log
        grep 'USB TRACKER READY audio=false' nocodec.log
    elif [[ $mode == signed ]]; then
        grep -aiE 'starting Boot[[:xdigit:]]+ .*USB' signed.serial
        grep 'USB TRACKER READY audio=true' signed.log
        grep -E 'music_blocks=[1-9]' signed.log
        if [[ "$profile" == workstation-release ]]; then
            grep 'PROFILE workstation-release tracker-only' signed.log
            python3 "$repo/scripts/workstation_package.py" runtime signed.log signed.monitor "${WS_REQUIRE_MEMORY:-0}"
            grep 'monitor_peak=0' signed.log
            mcopy -i "$disk" ::/SCOREA.LVT .
            mcopy -i "$disk" ::/SCOREB.LVT .
            mcopy -i "$disk" ::/TAKE00.WAV .
            python3 - <<'PY'
from pathlib import Path
import wave
import zlib
def score(name, seq):
    data = Path(name).read_bytes()
    if data[:4] != b"LVT1" or int.from_bytes(data[4:8], "little") != seq:
        raise SystemExit("Wrong tracker score generation")
    if zlib.crc32(data[:-4]) != int.from_bytes(data[-4:], "little"):
        raise SystemExit("Tracker score checksum failure")
    return data[8:-4]

before, after = score("SCOREA.LVT", 1), score("SCOREB.LVT", 2)
# LVT1 payload: tempo, mask, fill, order length and IDs, eight lane
# patches (machine, mixer, parameters), pattern timing and row automation.
cell = 5 + before[4] + 8 * (1 + 8 + 8 * 4) + 2 + 2
if before[cell] == after[cell] or after[cell] != (128 | 60) or (
        before[:cell] != after[:cell] or before[cell+1:] != after[cell+1:]):
    raise SystemExit("Undo/redo did not preserve the expected score")
print("Verified undo, redo and bank restoration in both LVT1 slots")
with wave.open("TAKE00.WAV") as wav:
    if wav.getparams()[:3] != (2, 2, 48000) or not any(wav.readframes(wav.getnframes())):
        raise SystemExit("Expected non-silent stereo PCM")
    print("Recorded frames:", wav.getnframes())
PY
        fi
    else
        if grep -q 'LEV0001' "$mode.dir"; then echo "Unexpected $mode boot"; exit 1; fi
        grep -aiE 'failed to (load|start) Boot[[:xdigit:]]+ .*USB.*: (Access Denied|Security Violation)' "$mode.serial"
    fi
    echo "PASS $mode"
done

if [[ $suite != standard ]]; then
    export SECURE_CODE="$code"
    SIGNED_SHA256=$(awk '$2=="signed.img"{print $1}' ../SHA256SUMS)
    export SIGNED_SHA256
    echo "Signed disk $SIGNED_SHA256"
    passes=("$suite")
    if [[ $suite == both ]]; then passes=(visual audio); fi
    for pass in "${passes[@]}"; do
        mkdir "$run/$pass"
        tests=(graphical_mixer fx_rack)
        if [[ $pass == visual ]]; then tests+=(tracker_browser tracker_instruments); fi
        for test in "${tests[@]}"; do
            bash "$repo/scripts/test_$test.sh" "$pass" "$run" 2>&1 | tee "$run/$pass/$test.log"
            echo "PASS $pass $test"
        done
    done
    if [[ $suite == both ]]; then
        for scenario in mixer fx; do
            for file in SCOREA.lvt SCOREB.lvt; do
                cmp "visual/$scenario/$file" "audio/$scenario/$file"
            done
            grep -v '^screendump ' "visual/$scenario/commands.log" | cmp - "audio/$scenario/commands.log"
            echo "PASS identical inputs and saved scores for $scenario"
        done
    fi
fi
