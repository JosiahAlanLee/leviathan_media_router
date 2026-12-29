#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Run after scripts/build_uefi.sh l14-sse2. All writes go to disposable images.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/qemu_mouse.sh

gestures() {
    click 764 270
    click 768 30
    snapshot "saved"
    click 780 438
    echo "sendkey z"; sleep .5
    echo "sendkey 8"; sleep .5
    click 764 270
    click 768 30
    click 60 78
    click 228 90
    snapshot "files"
    click 864 438
    snapshot "confirm"
    click 864 438
    sleep .5
    snapshot "restored"
    echo "sendkey f2"; sleep .8
}

run_mouse_test browser no "${1:-visual}" "${2:-}"
for f in SCOREA SCOREB SONG00 SONG01; do
 mtype -i demo.img@@1048576 "::/$f.LVT" > "$f.lvt"
done
cmp SCOREA.lvt SONG00.lvt
! cmp -s SONG00.lvt SONG01.lvt || exit 1
cmp -i 8 -n "$(($(stat -c %s SONG00.lvt)-12))" SONG00.lvt SCOREB.lvt
echo "Mouse snapshot and restore passed"
