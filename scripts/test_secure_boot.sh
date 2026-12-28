#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Exercise OVMF Secure Boot on throwaway copies. No host drives, NIC or audio.
set -euo pipefail
umask 077
cd "$(dirname "$0")/../target/uefi/private"
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
fw=${OVMF_DIR:-$p/share/OVMF}
sha256sum -c SHA256SUMS
sbverify --cert db.pem BOOTX64.EFI
run=$(mktemp -d "$PWD/test.XXXXXX")
echo "Evidence: $run"
cd "$run"
guid=$(cat /proc/sys/kernel/random/uuid)
for role in PK KEK; do
    openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 7 \
      -subj "/CN=Disposable OVMF $role/" -keyout /dev/null -out "$role.pem" 2> "$role.log"
done
virt-fw-vars -i "$fw/OVMF_VARS_4M.fd" --set-pk "$guid" PK.pem \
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
for mode in signed unsigned modified; do
    cp ../signed.img "$mode.img"
    cp enrolled.fd "$mode.fd"
    disk="$mode.img@@1048576"
    if [[ $mode != signed ]]; then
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
      echo "screendump $mode.ppm"
      sleep .5
      if [[ $mode == signed ]]; then
          echo "sendkey f5"; sleep 3
          for key in spc f3 f10 f10; do echo "sendkey $key"; sleep .5; done
      else
          echo quit
      fi
    } | timeout 25 qemu-system-x86_64 -L "$p/share/qemu" \
      -machine q35,accel=kvm,smm=on -global driver=cfi.pflash01,property=secure,value=on \
      -cpu host -m 256 -nodefaults -no-reboot -display none -monitor stdio \
      -serial "file:$mode.serial" -nic none \
      -drive "if=pflash,format=raw,readonly=on,file=$fw/OVMF_CODE_4M.secboot.fd" \
      -drive "if=pflash,format=raw,file=$mode.fd" \
      -device qemu-xhci,id=xhci -drive "file=$mode.img,format=raw,if=none,id=stick" \
      -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 -device bochs-display,romfile= \
      -device usb-kbd,bus=xhci.0 -audiodev none,id=hda0 -device intel-hda \
      -device hda-output,audiodev=hda0 > "$mode.monitor"
    mdir -i "$disk" ::/ > "$mode.dir"
    if [[ $mode == signed ]]; then
        mtype -i "$disk" ::/LEV0001.TXT > signed.log
        grep -aiE 'starting Boot[[:xdigit:]]+ .*USB' signed.serial
        grep 'USB TRACKER READY audio=true' signed.log
        grep -E 'music_blocks=[1-9]' signed.log
        grep 'USB power off' signed.log
    else
        if grep -q 'LEV0001' "$mode.dir"; then echo "Unexpected $mode boot"; exit 1; fi
        grep -aiE 'failed to (load|start) Boot[[:xdigit:]]+ .*USB.*: (Access Denied|Security Violation)' "$mode.serial"
    fi
    echo "PASS $mode"
done
