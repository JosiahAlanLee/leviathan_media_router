#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
extract() {
  [[ $(sha256sum -- "$1" | cut -d' ' -f1) == "$2" ]] || { echo "Unexpected input: $1" >&2; exit 1; }
  unzip -q "$1" -d "$tmp"
}
extract "${1:?provide OOB zip then SPT zip}" 2b37002a11eac343a2fc7ccf3465aa939bdbc6009300fe9183ebe6a40c40686d
extract "${2:?provide SPT zip}" adca5debc9e9003f855d6fa751863706a8177452a3c1cc52c026bb91b27c5e77
cd "$tmp"
rustc +stable -V
for workspace in rnet_oob rnet_spt_1l; do
  manifest="$workspace/Cargo.toml"
  cargo +stable check --offline --manifest-path "$manifest" --workspace --target x86_64-unknown-uefi
  cargo +stable test --offline --manifest-path "$manifest" --workspace --lib
  cargo +stable test --offline --manifest-path "$manifest" --workspace --lib --release
done
mkdir tests
cp "$here/probes.rs" tests/
cat > Cargo.toml <<'EOF'
[package]
name = "audit"
version = "0.0.0"
edition = "2021"
[dependencies]
oob-dma = { path = "rnet_oob/crates/oob-dma" }
oob-serial-mux = { path = "rnet_oob/crates/oob-serial-mux" }
oob-watchdog = { path = "rnet_oob/crates/oob-watchdog" }
oob-hal-spt = { path = "rnet_spt_1l/crates/oob-hal-spt" }
EOF
echo 'Characterization tests assert observed behavior, including gaps.'
cargo +stable test --offline --test probes
cargo +stable test --offline --test probes --release
