#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Build bootable GPT/FAT32 UEFI image (`leviathan-router.img.gz` + `leviathan-usb.zip`)
# matching JosiahAlanLee/arr_net/scripts/uefi/build.sh conventions.
set -euo pipefail

cd "$(dirname "$0")/.."
export PATH="${RNET_VM_PREFIX:-/usr}/bin:$PATH:/usr/sbin"
export CARGO_TARGET_DIR="$PWD/target"
export RUSTFLAGS="--remap-path-prefix=$HOME=/build"

target="x86_64-unknown-uefi"
mode="${1:-snp-qemu}"
profile=efi

case "$mode" in
  snp-qemu)
    name="leviathan-router-qemu"
    tag_text="ARRNET-DIAG-1"
    features=()
    ;;
  soak-qemu)
    name="leviathan-router-soak"
    tag_text="ARRNET-DIAG-1"
    features=(--features soak-qemu)
    ;;
  live-qemu)
    name="leviathan-router-live"
    tag_text="LEVIATHAN-LIVE-1"
    features=()
    ;;
  l14|l14-sse2)
    name="leviathan-$mode"
    tag_text="LEVIATHAN-LIVE-1"
    features=(--features l14)
    ;;
  workstation-release|workstation-review)
    name=leviathan-workstation-release
    tag_text="LEVIATHAN-LIVE-1"
    profile=workstation-release
    features=(--no-default-features --features workstation-release)
    keys="${XDG_DATA_HOME:-$HOME/.local/share}/leviathan-efi/dev-signing"
    mkdir -p target/uefi
    export WS_SBOM="$PWD/target/uefi/workstation.spdx.json"
    export WS_SIGNATURE="$WS_SBOM.p7s"
    export RUSTFLAGS="$RUSTFLAGS -C link-arg=/include:WORKSTATION_SBOM -C link-arg=/include:WORKSTATION_SIGNATURE"
    ;;
  hardware)
    name="leviathan-router-hw"
    tag_text="LEVIATHAN-LIVE-1"
    features=(--no-default-features --features hardware)
    ;;
  *)
    echo "Usage: $0 [snp-qemu|soak-qemu|live-qemu|l14|l14-sse2|workstation-release|workstation-review|hardware]" >&2
    exit 2
    ;;
esac

if [[ "$mode" == l14-sse2 || "$profile" == workstation-release ]]; then
  # Rebuild core, alloc, compiler-builtins and the entire application with
  # one ABI. Enabling SSE on the stock softfloat sysroot mixes float ABIs.
  # Requires rust-src and a toolchain supporting Cargo's build-std.
  mkdir -p target/uefi
  target=x86_64-uefi-sse2
  spec="target/uefi/$target.json"
  rustc -Z unstable-options --print target-spec-json --target x86_64-unknown-uefi |
    python3 -c 'import json,sys
t=json.load(sys.stdin)
if t.pop("rustc-abi",None)!="softfloat": sys.exit("Review upstream UEFI target ABI")
t["features"]="-mmx,+sse,+sse2"
json.dump(t,sys.stdout,indent=2)' > "$spec"
  build=(build --locked -Zbuild-std=core,alloc -Zjson-target-spec --profile "$profile" --target "$spec" --bin leviathan-efi "${features[@]}")
  if [[ "$mode" == workstation-review ]]; then
    [[ $# == 4 && ( $2 == request || $2 == assemble || $2 == handoff ) ]] || {
      echo "Usage: $0 workstation-review request|assemble|handoff TRUST_DIR WORK_DIR" >&2
      exit 2
    }
    unset CARGO_ENCODED_RUSTFLAGS
    exec python3 scripts/release_custody.py "$2" "$3" "$4" "${build[@]}"
  fi
  if [[ "$mode" == workstation-release ]]; then
    python3 scripts/release_custody.py check-dev "$keys"
    # Do not reuse local dependency objects from a previous checkout.
    unset CARGO_ENCODED_RUSTFLAGS
    scratch=$(mktemp -d "$CARGO_TARGET_DIR/workstation.XXXXXX")
    trap 'rm -rf -- "$scratch"' EXIT
    export CARGO_TARGET_DIR="$scratch"
    python3 scripts/workstation_provenance.py capture "${build[@]}"
    python3 scripts/workstation_inventory.py > "$WS_SBOM"
    openssl cms -sign -binary -md sha256 -in "$WS_SBOM" -outform DER -out "$WS_SIGNATURE" \
      -signer "$keys/db.pem" -inkey "$keys/db.key" -nosmimecap -nocerts
    cargo "${build[@]}"
    python3 scripts/workstation_provenance.py check "${build[@]}"
    mkdir -p "target/$target/$profile"
    cp "$scratch/$target/$profile/leviathan-efi.efi" "target/$target/$profile/"
    rm -rf -- "$scratch"
    trap - EXIT
  else
    cargo "${build[@]}"
  fi
else
  cargo build --profile efi --target "$target" --bin leviathan-efi "${features[@]}"
fi

mkdir -p target/uefi
cd target/uefi
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT

stage="$tmp/files"
mkdir -p "$stage/EFI/BOOT"
cp "../$target/$profile/leviathan-efi.efi" "$stage/EFI/BOOT/BOOTX64.EFI"
if [[ "$mode" == workstation-release ]]; then
  python3 ../../scripts/workstation_inventory.py "$stage/EFI/BOOT/BOOTX64.EFI" "$keys/db.pem" .
fi
printf '%s' "$tag_text" > "$stage/RNET.TAG"

img="$tmp/$name.img"
truncate -s 96M "$img"
sgdisk -n 1:2048:194559 -t 1:EF00 -c 1:LEVIATHAN "$img" >/dev/null
mkfs.fat -F32 -h 2048 -n LEVIATHAN -C "$tmp/esp.fat" 96256
mmd -i "$tmp/esp.fat" ::/EFI ::/EFI/BOOT
mcopy -i "$tmp/esp.fat" "$stage/EFI/BOOT/BOOTX64.EFI" ::/EFI/BOOT/
mcopy -i "$tmp/esp.fat" "$stage/RNET.TAG" ::/
dd if="$tmp/esp.fat" of="$img" bs=1M seek=1 conv=notrunc,sparse status=none
sgdisk -v "$img" >/dev/null
mdir -i "$img@@1048576" ::/EFI/BOOT

mv "$img" "$name.img"
gzip -n -9 -c "$name.img" > "$name.img.gz"
(cd "$stage" && zip -Xq "$tmp/$name-usb.zip" EFI/BOOT/BOOTX64.EFI RNET.TAG)
mv "$tmp/$name-usb.zip" .

if [[ "$mode" == workstation-release ]]; then
  python3 ../../scripts/workstation_package.py "$name" "$stage/EFI/BOOT/BOOTX64.EFI"
fi
echo "Built target/uefi/$name.img.gz and target/uefi/$name-usb.zip"
