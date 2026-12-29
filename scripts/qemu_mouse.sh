#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Shared by the mouse-driven workstation regressions. Source from the repo root.
repo=$PWD
p=${RNET_VM_PREFIX:-/usr}
export PATH="$p/bin:$PATH"
export QEMU_MODULE_DIR="${QEMU_MODULE_DIR:-$p/lib/x86_64-linux-gnu/qemu}"
export LD_LIBRARY_PATH="$p/lib/x86_64-linux-gnu:${LD_LIBRARY_PATH:-}"
unset PYTHONOPTIMIZE

# The foreground input sequence is identical for timing and visual checks.
snapshot() {
    if [[ $pass == visual ]]; then echo "screendump $1.ppm"; fi
}

mouse_input() {
    sleep 9
    if [[ -n $secure_run ]]; then
        # Collect the memory map at idle, before any audio timing starts.
        echo "info registers"
        echo "info mem"
        if [[ $playback == yes ]]; then echo "sendkey apostrophe"; sleep .4; fi
    fi
    if [[ $scenario == browser ]]; then echo "sendkey f2"; sleep .8; fi
    echo "info mice"; sleep .3
    mouse_id=$(sed -n 's/.*Mouse #\([0-9]*\): QEMU HID Mouse.*/\1/p' monitor.log | head -1)
    test -n "$mouse_id"
    echo "mouse_set $mouse_id"
    echo "info mice"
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
    gestures
    echo "sendkey f3"; sleep .6
    echo "sendkey f10"; sleep .6
    if [[ -z $secure_run ]]; then echo "sendkey f10"; fi
}

run_mouse_test() {
    pass=$3
    local scenario=$1 playback=$2 secure_run=${4:-} work
    local fw=${OVMF_DIR:-$p/share/OVMF}
    local code="$fw/OVMF_CODE_4M.fd" vars="$fw/OVMF_VARS_4M.fd"
    local image="$repo/target/uefi/leviathan-l14-sse2.img"
    local machine=(-machine q35,accel=tcg -cpu max)
    local audio=none,id=hda0
    if [[ $pass == both && $playback == yes && -z $secure_run ]]; then
        bash "$repo/scripts/${BASH_SOURCE[1]##*/}" visual
        bash "$repo/scripts/${BASH_SOURCE[1]##*/}" audio
        exit 0
    fi
    if [[ $pass != visual && ! ( $pass == audio && $playback == yes ) ]]; then
        echo "Unsupported pass '$pass' for $scenario" >&2
        exit 2
    fi
    if [[ $playback == yes ]]; then
        machine=(-machine q35,accel=kvm -cpu host)
        audio=wav,id=hda0,path=monitor.wav,out.frequency=48000
    fi
    if [[ -n $secure_run ]]; then
        machine=(-machine q35,accel=kvm,smm=on -global driver=cfi.pflash01,property=secure,value=on -cpu host)
        code=${SECURE_CODE:?Use test_secure_boot.sh}
        vars="$secure_run/enrolled.fd"
        image="$secure_run/../signed.img"
        work="$secure_run/$pass/$scenario"
        mkdir "$work"
    else
        work=$(mktemp -d "$repo/target/$scenario.$pass.XXXXXX")
    fi
    echo "Evidence $work"
    cd "$work"
    cp "$image" demo.img
    cp "$vars" vars.fd
    if [[ -n $secure_run ]]; then
        echo "${SIGNED_SHA256:?}  demo.img" | sha256sum -c -
    fi
    mouse_input | tee commands.log | timeout -k 3 180 qemu-system-x86_64 -L "$p/share/qemu" \
        "${machine[@]}" -m 256 -nodefaults -no-reboot -display none -monitor stdio -serial file:serial -nic none \
        -drive "if=pflash,format=raw,readonly=on,file=$code" -drive if=pflash,format=raw,file=vars.fd \
        -device qemu-xhci,id=xhci -drive file=demo.img,format=raw,if=none,id=stick \
        -device usb-storage,bus=xhci.0,drive=stick,bootindex=1 -device bochs-display,romfile= \
        -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0 -audiodev "$audio" \
        -device intel-hda -device hda-output,audiodev=hda0 >monitor.log

    mtype -i demo.img@@1048576 ::/LEV0001.TXT > guest.log
    if [[ -n $secure_run ]]; then
        grep -aiE 'starting Boot[[:xdigit:]]+ .*USB' serial
        grep 'PROFILE workstation-release tracker-only' guest.log
        grep 'HDA teardown idle=true master_off=true flushed=true released=true restored=true closed=true' guest.log
        python3 "$repo/scripts/workstation_package.py" runtime guest.log monitor.log "${WS_REQUIRE_MEMORY:-0}"
    fi
    grep 'USB power off' guest.log
    if grep -q 'HDA cutout' guest.log || ! grep -q 'USB power off .* xruns=0 ' guest.log; then
        echo "Audio cutout or xrun in $scenario" >&2
        exit 1
    fi
    if [[ $pass == visual ]]; then
        while read -r command file; do
            if [[ $command == screendump ]]; then
                ffmpeg -nostdin -v error -y -i "$file" "${file%.ppm}.png"
            fi
        done < commands.log
    else
        if grep -q 'screendump' commands.log || compgen -G '*.ppm' >/dev/null; then
            echo "Unexpected screenshot in timing pass" >&2
            exit 1
        fi
        grep -E 'music_blocks=[1-9]' guest.log
        if ! grep -q 'USB power off .* xruns=0 misses=Some(0)' guest.log; then
            echo "Missed audio deadline in $scenario" >&2
            exit 1
        fi
    fi
    if [[ $playback == yes ]]; then
        python3 - <<'PY'
import wave
from array import array

with wave.open('monitor.wav') as w:
    assert w.getparams()[:3] == (2, 2, 48000)
    samples = array('h', w.readframes(w.getnframes()))
    assert all(any(samples[ch::2]) for ch in range(2))
PY
    fi
}
