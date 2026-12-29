#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Persistent KVM workstation. Never attach a physical disk or NIC.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
prefix="${RNET_VM_PREFIX:-/usr}"
state="${XDG_DATA_HOME:-$HOME/.local/share}/leviathan-efi"
mkdir -p "$state"
disk="${1:-$state/workstation.img}"
if [[ ! -e "$disk" ]]; then
    if [[ $# -gt 0 ]]; then echo "Expected a prebuilt workstation image at $disk" >&2; exit 1; fi
    tmp=$(mktemp "$state/blank.XXXXXX")
    trap 'rm -f "$tmp"' EXIT
    gzip -dc target/uefi/leviathan-router-live.img.gz > "$tmp"
    ln "$tmp" "$disk"
    rm -f "$tmp"
fi
[[ -f "$disk" && ! -L "$disk" && "$disk" != *,* ]] || { echo "Expected a regular image file" >&2; exit 1; }
vars=$(mktemp)
trap 'rm -f "$vars"' EXIT
cp "$prefix/share/OVMF/OVMF_VARS_4M.fd" "$vars"
"$prefix/bin/qemu-system-x86_64" -L "$prefix/share/qemu" \
    -machine q35,accel=kvm -cpu host -m 256 -nodefaults -no-reboot \
    -display sdl -name "Leviathan EFI   /   F3 tracker" -monitor none -serial stdio \
    -drive "if=pflash,format=raw,readonly=on,file=$prefix/share/OVMF/OVMF_CODE_4M.fd" \
    -drive "if=pflash,format=raw,file=$vars" \
    -device qemu-xhci,id=xhci -drive "file=$disk,format=raw,if=none,id=stick" \
    -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 \
    -device bochs-display,romfile= -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0 \
    -audiodev pa,id=hda0,timer-period=4000,out.frequency=48000,out.buffer-length=12000,out.latency=20000 \
    -device intel-hda -device hda-output,audiodev=hda0
