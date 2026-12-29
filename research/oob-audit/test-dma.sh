#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Host tests only. No hardware access, firmware execution or signing.
set -euo pipefail
cd "$(dirname "$0")/../.."
net="$(cd "${1:-../arr_net-oob}" && pwd)"
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export CARGO_TARGET_DIR="$tmp/target"
ln -s "$net" "$tmp/arr_net"
ln -s "$(cd ../Leviathan && pwd)" "$tmp/Leviathan"
mkdir "$tmp/efi"
cp -R Cargo.toml Cargo.lock src tests "$tmp/efi/"
cp research/oob-audit/dma_ownership.rs "$tmp/efi/tests/"
cargo +stable test --locked --offline --manifest-path "$net/Cargo.toml" -p rnet-efi --quiet
cargo +stable test --locked --offline --manifest-path "$net/Cargo.toml" -p rnet-efi --test auxiliary --release --quiet
cd "$tmp/efi"
for profile in hardware workstation-release; do
  echo "Checking $profile"
  cargo +stable test --locked --offline --no-default-features --features "host-check,$profile" --quiet
  cargo +stable check --locked --offline --no-default-features --features "$profile" --lib --target x86_64-unknown-uefi --quiet
done
cargo +stable check --locked --offline --no-default-features --features hardware --bin leviathan-efi --target x86_64-unknown-uefi --quiet
