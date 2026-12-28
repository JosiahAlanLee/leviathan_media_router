# Leviathan Media Router v0.2

A bootable Rust instrument that plays a tracker pattern bank and responds to control messages over Ethernet. It runs as an x86-64 UEFI application. The music is synthesized on the machine that boots it.

[Leviathan](https://github.com/JosiahAlanLee/Leviathan) supplies the tracker, synthesizers and [ByteBus LAN protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md). [Arr-net](https://github.com/JosiahAlanLee/arr_net) supplies the network stack, Ethernet framing and firmware support. This repository connects them to an Intel HD Audio output driver.

**Experimental.** The QEMU prototype exchanges control packets and produces stereo sound. On the test host, KVM passed the 30-second timing check. Software emulation repeated audio buffers and missed deadlines. An offline tracker build, which skips networking, has booted from USB on an HP 15-f033wm laptop ([#4](https://github.com/JosiahAlanLee/leviathan_media_router/pull/4)). Analog sound output and networking on real hardware remain unverified.

## What plays

Four 16-row patterns are initialized in place on the firmware heap (`0`: 1x four-on-the-floor drive at 124.0 BPM, `1`: 1x swung broken electro, `2`: 0.5x half-time dub sub, `3`: 2x double-time acid rush). On boot, a kick keeps time under an eighth-note ByteBus pulse, syncopated four-operator FM bass and an Otis Twin drone. The test peer sends `0xA5` to the ByteBus voice. The register published by the tracker stays local, so the two endpoints can influence each other without echoing every received word back.

| Link | Test peer | Firmware | Job |
| --- | --- | --- | --- |
| Control | 192.168.77.1 UDP 9488 | 192.168.77.2 UDP 9489 | Studio routes and health queries, with status and live control on TCP 9480 |
| Synth | 192.168.78.1 UDP 9489 | 192.168.78.2 UDP 9489 | Publishes stream 1 and receives stream 3 (`stealth`, zero TCP listeners, ignores `BBQ1`) |

The QEMU harness sends 0x0F on control stream 2 and expects 0xF0 on synth stream 102, then opens TCP 9480 on the control link to adjust tempo, switch patterns, hot-swap lane 2 to `acid` with updated level/pan/delay sends, and add/remove a live `xor:0x33` cross-NIC route. Ordinary IP traffic stays on its own link. The hardware profile uses the identity transform on the boot route. Single-NIC firmware combines the two roles when only one supported device is found.

Only control state travels over the network. The endpoint sends at most 25 updates per second and releases the remote word after 750 ms without a fresh packet. The [wire protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md) has no authentication. Keep it on a trusted private link. The QEMU test uses two private socket pairs with no network uplink.

## Runtime TCP 9480 control commands (control link only)

Use the control link only on a trusted network. TCP commands are unauthenticated and can change the running score and routes. The router serves one client at a time. Read replies as a stream. Each command ends with an `OK`, `ERR` or `LEVIATHAN-EFI` line. Lists can span several packets. Slow readers delay later commands while synthesis continues.

Commands are newline-framed (`\n` or `\r\n`, stream-reassembled up to 256 bytes per line, pipelining-safe):

- `STATUS` / `STAT` / `HELP` — Single-line status record (`bpm`, `pat`, `lanes_mask`, `routes`, `xfab`, HDA `AudioTiming`, and `ReclaimingArenaAllocator` `ArenaStats`) or command summary.
- `ROUTES` / `ROUTE SET <ctrl0|synth1> <src_ip:port> <s_id> <ctrl0|synth1> <dst_ip:port> <d_id> <id|inv|and:MASK|xor:MASK>` / `ROUTE DEL <ctrl0|synth1> <dst_ip:port> <d_id>` / `ROUTE CLEAR` — Inspect, upsert (with fresh egress session entropy), delete, or clear entries in the 8-slot ByteBus Studio forwarding matrix.
- `BPM <20.0..300.0>` — Phase-continuously update Score `SampleClock` BPM and `SynthRack` tempo-synced echo.
- `PATTERN [QUEUE] <0..3>` / `PATTERN NOW <0..3>` / `PATTERN CHAIN` / `CHAIN <p0,p1,...>` — Quantized bar-boundary launch, immediate row-0 jump, or 64-entry chain reprogramming.
- `PLAY` / `STOP` / `RESET` / `FILL <ON|OFF>` / `RX <ON|OFF>` — Score transport, fill gate condition, and remote `BBL1` synthesis modulation toggle.
- `LANES` / `MACHINES` / `LANE <0..7> [GET]` — Inspect all 8 lane strips, all 38 `MachineKind` slugs (`0:kick` .. `37:prism`), or a single lane.
- `LANE <0..7> MACHINE <slug_or_id>` — Hot-swap a lane across all 38 calibrated `SynthRack` engines by slug (`kick`, `fm4`, `acid`, `bbus`, `otis2`, `esq1`, `gendyn`, `prism`, `droid_neural`, ...), PascalCase name, or ID (`0..37`).
- `LANE <0..7> LEVEL <0.0..1.25>` / `PAN <-1.0..1.0>` / `DELAY <0.0..1.0>` / `FX <0.0..1.0>` / `MIX <level> <pan> <delay> [fx]` / `MUTE <ON|OFF>` / `AUDIBLE <ON|OFF>` / `PARAM <0..7> <0.0..1.0>` — Smoothly slew per-lane mixer gains/sends, update audible mute mask, or adjust macro parameters `0..7`.

## Reproduce the prototype

Start in a checkout of this v0.2 router. Clone the tested revisions of [Arr-net #5](https://github.com/JosiahAlanLee/arr_net/pull/5) and [Leviathan #373](https://github.com/JosiahAlanLee/Leviathan/pull/373) as sibling directories. If you already have working copies, use a fresh parent directory for this test.

```sh
git clone https://github.com/JosiahAlanLee/arr_net.git ../arr_net
git -C ../arr_net fetch origin refs/pull/5/head
git -C ../arr_net switch --detach d9786575f7cb9b170c3500f8a0d2ca97106fb849
git clone https://github.com/JosiahAlanLee/Leviathan.git ../Leviathan
git -C ../Leviathan fetch origin refs/pull/373/head
git -C ../Leviathan switch --detach b26c4befbd5da2e7d526f6486b375168b19fc679
```

### Check the instrument on the host

Use stable Rust with rustup. The tests run without a sound card or VM.

```sh
cargo test --locked --features host-check
cargo check --locked --features host-check
cargo check --locked --no-default-features --features hardware,host-check
```

The [audio regression test](tests/bytebus_audio.rs) starts two copies of the same pattern. They must match for half a second. After a state packet enters one copy, the PCM must diverge while the local registers continue to match.

### Boot in QEMU on Linux

Install Bash, Python 3, coreutils, gzip, zip, gdisk, dosfstools, mtools, QEMU x86 with WAV support and OVMF with the 4M firmware pair. The harness expects the Debian/Ubuntu layout under `/usr`. Set `RNET_VM_PREFIX` to a different prefix containing `bin`, `share/qemu` and `share/OVMF` if needed.

```sh
rustup target add x86_64-unknown-uefi
bash scripts/build_uefi.sh snp-qemu
python3 scripts/vm_media_router.py --smoke
```

The [harness](scripts/vm_media_router.py) boots a copy of the virtual USB disk, checks ARP, exchanges state and a health query, exercises live TCP 9480 reconfiguration, verifies non-silent 16-bit stereo audio and reads the guest log from FAT32. The guest uses UEFI boot services for networking and accesses the emulated audio controller directly. No root privileges or physical USB drive are required.

| Output under `target/uefi/test/` | Contents |
| --- | --- |
| `leviathan-out.wav` | Captured Intel HDA output, including any repeated audio |
| `router-serial.log` | Boot milestones and final counters |
| `router.img` | Virtual USB disk containing `LEV0001.TXT` |

### Check timing

The default accelerator is TCG (software emulation). Use `--accel kvm` on a Linux host with access to `/dev/kvm`. This requires hardware virtualization and fails if KVM is unavailable. Each invocation starts a fresh guest and replaces the previous capture. Omit `--smoke` to fail on any underrun or missed deadline in the final USB log.

```sh
python3 scripts/vm_media_router.py --accel kvm
bash scripts/build_uefi.sh soak-qemu
python3 scripts/vm_media_router.py --accel kvm --soak
```

The short test renders about 0.25 seconds. The longer image renders 1,440,000 frames at 48 kHz. After the initial exchange, the harness sends 280 changing words to each port at 10 Hz over 28 seconds. It verifies each inverted relay on the synth port and checks the final counts of accepted words and cross-port relays. WAV capture can be a little shorter than the render because the VM shuts down with audio still queued.

On a Ryzen 5 5600X with QEMU 6.2 and emulated Intel HDA, short TCG runs reported 23–24 underruns and 192 missed deadlines per boot. KVM recorded zero of either in the short and 30-second tests. The harness also counts nonzero 64-frame blocks repeated exactly 1,024 frames later. One TCG capture repeated 1,692 of 1,867 blocks. The first KVM soak repeated 0 of 22,427. This diagnostic is separate from the timing gate because a periodic signal can legitimately repeat.

The driver requests 64 frames every 1.33 ms and queues 16 periods, about 21.33 ms of buffer capacity. End-to-end latency remains unmeasured.

The [driver](src/hda.rs) acknowledges codec responses with controller interrupts masked. Reading time for the network loop preserves the elapsed interval used to detect a full DMA ring wrap. Early health replies and non-silent WAV data alone can miss a buffer repeating while synthesis falls behind.

### Play the guest with Symbios Canvas

![Canvas with all eight mixer lanes](docs/canvas.png)

Install `canvas` and `symbios-canvas` from the [Canvas fork](https://github.com/JosiahAlanLee/symbios-canvas) on your PATH. For live playback use a graphical Linux session, KVM, a PulseAudio or PipeWire-Pulse server and QEMU's `pa` audio module (provided here by `qemu-system-gui`). Turn down your playback level before starting. The guest starts playing at boot.

```sh
bash scripts/build_uefi.sh live-qemu
python3 scripts/vm_media_router.py --accel kvm --canvas
```

The harness starts a private Canvas session and connects two virtual NICs over isolated socket pairs. It reads back the guest mixer and machine list over TCP 9480. Pick a lane and a machine, then press **Load machine** to swap engines. Pattern changes are immediate. The mixer, transport and fill controls send TCP commands. The ByteBus slider drives stream 3 on the synth port. Watch the guest readout for underruns and late callbacks. **End session** closes this guest and its board. Changes last for this session only.

To check the controls without playing through the speakers, run a separate 30-second capture. Run one VM at a time because the harness reuses the test directory. Use a display or prefix the Python command with `xvfb-run -a`.

```sh
bash scripts/build_uefi.sh soak-qemu
python3 scripts/vm_media_router.py --accel kvm --canvas-test
```

The test drives the rendered board with simulated clicks, a drag and state changes. It verifies guest replies, checks that muting all eight lanes silences the WAV and that audio returns, and saves `target/uefi/test/canvas.png`. The strict timing check still fails on any underrun or missed deadline. Use `--smoke` for a functional check only.

## Source map

- [Firmware entry points](src/main.rs) run the QEMU and hardware loops.
- [Router](src/router.rs) connects the network stack to the shared endpoint and services TCP 9480 control commands. Eight optional relay slots support identity, inversion, AND and XOR.
- [DSP engine](src/dsp_engine.rs) owns the 4-pattern bank, 38-machine `SynthRack` mixer control, synthesis and callback timing.
- DMA mappings in Arr-net’s `rnet-efi` and [floating-point setup](src/fpu.rs) support the experimental hardware path.

The hardware profile leaves boot services and attempts direct control of up to two network adapters and one HDA device. It has only been compiled. Device compatibility, DMA isolation and audio performance remain unverified. To compile it locally without writing any physical media, run `bash scripts/build_uefi.sh hardware`.

## License

[BSD 3-Clause](LICENSE). The sibling projects retain their own licenses.
