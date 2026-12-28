#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Private development signing only. Never access host firmware variables.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
export PATH="${RNET_VM_PREFIX:-/usr}/bin:$PATH"
keys="${XDG_DATA_HOME:-$HOME/.local/share}/leviathan-efi/dev-signing"
src=target/uefi/leviathan-l14-sse2.img
out=target/uefi/private
profile=efi
case "${2:-l14-sse2}" in
  l14-sse2) ;;
  workstation-release)
    profile=workstation-release
    src=target/uefi/leviathan-workstation-release.img
    out=target/uefi/private-workstation-release ;;
  *) echo "Unknown profile" >&2; exit 2 ;;
esac
case "${1:-}" in
  init)
    [[ "$keys" == /* && "$(realpath -m "$keys")" != "$PWD/"* ]] || {
      echo "Keep the development identity outside the checkout" >&2
      exit 1
    }
    mkdir -p "$(dirname "$keys")"
    mkdir -m 700 "$keys" || { echo "Refusing to replace existing identity" >&2; exit 1; }
    openssl req -new -x509 -newkey rsa:2048 -nodes -sha256 -days 1095 \
      -subj '/CN=Leviathan EFI Development/' -addext basicConstraints=critical,CA:FALSE \
      -addext keyUsage=critical,digitalSignature -addext extendedKeyUsage=codeSigning \
      -keyout "$keys/db.key" -out "$keys/db.pem"
    openssl x509 -in "$keys/db.pem" -noout -fingerprint -sha256
    exit ;;
  sign) ;;
  *) echo "Usage: $0 init | sign [l14-sse2|workstation-release]" >&2; exit 2 ;;
esac
[[ -f "$src" && -f "$keys/db.key" ]] || { echo "Build the selected profile and initialize keys first." >&2; exit 1; }
python3 scripts/release_custody.py check-dev "$keys"
mkdir -p "$out"
tmp=$(mktemp -d "$out/.stage.XXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
cp "$keys/db.pem" "$tmp/"
cp "$src" "$tmp/signed.img"
(
  cd "$tmp"
  mkdir -p EFI/BOOT
  disk=signed.img@@1048576
  mcopy -i "$disk" ::/EFI/BOOT/BOOTX64.EFI unsigned.efi
  mcopy -i "$disk" ::/RNET.TAG RNET.TAG
  cmp unsigned.efi ../../../x86_64-uefi-sse2/"$profile"/leviathan-efi.efi
  sbsign --key "$keys/db.key" --cert db.pem --output EFI/BOOT/BOOTX64.EFI unsigned.efi
  sbverify --cert db.pem EFI/BOOT/BOOTX64.EFI
  if [[ "$profile" == workstation-release ]]; then
    cp ../../workstation.{inputs.json,notices.txt,spdx.json,spdx.json.p7s} .
    python3 ../../../../scripts/workstation_inventory.py EFI/BOOT/BOOTX64.EFI db.pem .
  fi
  mcopy -o -i "$disk" EFI/BOOT/BOOTX64.EFI ::/EFI/BOOT/BOOTX64.EFI
  mtype -i "$disk" ::/EFI/BOOT/BOOTX64.EFI | cmp - EFI/BOOT/BOOTX64.EFI
  zip -Xq leviathan-private-usb.zip EFI/BOOT/BOOTX64.EFI RNET.TAG
  mv EFI/BOOT/BOOTX64.EFI BOOTX64.EFI
  if [[ "$profile" == workstation-release ]]; then
    provenance=../../../../scripts/workstation_provenance.py
    python3 "$provenance" checksums > SHA256SUMS
    openssl cms -sign -binary -md sha256 -in SHA256SUMS -outform DER -out SHA256SUMS.p7s \
      -signer db.pem -inkey "$keys/db.key" -nosmimecap -nocerts
    python3 "$provenance" verify . "$keys/db.pem"
  else
    sha256sum db.pem unsigned.efi BOOTX64.EFI signed.img leviathan-private-usb.zip > SHA256SUMS
  fi
)
if [[ "$profile" == workstation-release ]]; then
  mv "$tmp"/workstation.* "$tmp/SHA256SUMS.p7s" "$out/"
fi
mv "$tmp"/*.{pem,efi,EFI,img,zip} "$tmp/SHA256SUMS" "$out/"
cat "$out/SHA256SUMS"
