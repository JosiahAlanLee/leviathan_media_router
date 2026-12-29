#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Stock intel-hda has no configurable vendor/device. Substitute only the PCI
# identity at both read sites in an isolated, unsigned throwaway test build.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target
work=$(mktemp -d "$PWD/target/amd-sim.XXXXXX")
echo "Simulation $work"
ln -s "$PWD/../Leviathan" "$work/Leviathan"
ln -s "$PWD/../arr_net" "$work/arr_net"
mkdir "$work/test"
cp -r src scripts Cargo.toml Cargo.lock "$work/test/"
cd "$work/test"
python3 - <<'PY'
from pathlib import Path
for file,marker,reg in [('main.rs','let vendor_id = (id_dw & 0xffff) as u16;', 'id_dw'), ('snp_qemu_boot/laptop/dma.rs','let class = self.read(2, 8)?;', 'id')]:
    path = Path('src')/file
    text = path.read_text()
    assert text.count(marker) == 1
    text = text.replace(marker, f'let {reg} = if {reg} == 0x2668_8086 {{0x15e3_1022}} else {{{reg}}};\n' + marker)
    path.write_text(text.replace('BEGIN Leviathan offline USB tracker','QEMU TEST ONLY AMD-ID fixture'))
PY
bash scripts/build_uefi.sh l14-sse2 >../build.log 2>&1 || { tail -20 ../build.log; exit 1; }
bash scripts/test_hardware.sh amd-id
