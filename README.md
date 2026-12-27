# Leviathan Media Router

A bootable Rust instrument that plays a tracker pattern and responds to control messages over Ethernet. It runs as an x86-64 UEFI application. The music is synthesized on the machine that boots it.

[Leviathan](https://github.com/JosiahAlanLee/Leviathan) supplies the tracker, synthesizers and [ByteBus LAN protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md). [Arr-net](https://github.com/JosiahAlanLee/arr_net) supplies the network stack, Ethernet framing and firmware support. This repository connects them to an Intel HD Audio output driver.

**Experimental.** The QEMU prototype exchanges control packets and produces stereo sound. Software emulation has repeated audio buffers and missed deadlines. Real hardware remains untested.

## What plays

A 16-row pattern runs at 124 BPM. A kick keeps time under an eighth-note ByteBus pulse, syncopated four-operator FM bass and an Otis Twin drone. The test peer sends `0xA5` to the ByteBus voice. The register published by the tracker stays local, so the two endpoints can influence each other without echoing every received word back.

```text
Private test peer                         UEFI instrument
192.168.77.1:9488                         192.168.77.2:9489
                       stream 3 ───────►  Arr-net → ByteBus → SynthRack → Intel HDA
                       stream 1 ◄───────  local register                48 kHz stereo
                   health query ───────►
                   timing reply ◄───────
```

Only control state travels over the network. The endpoint sends at most 25 updates per second and releases the remote word after 750 ms without a fresh packet. The [wire protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md) has no authentication. Keep it on a trusted private link. The QEMU test uses a private socket pair with no network uplink.

## Reproduce the prototype

Cargo expects three sibling checkouts with the names below. Run these commands in a fresh directory. They pin the tested upstream code, including [Leviathan PR #373](https://github.com/JosiahAlanLee/Leviathan/pull/373). [Arr-net PR #4](https://github.com/JosiahAlanLee/arr_net/pull/4) adds a documentation link and can merge independently.

```sh
git clone https://github.com/JosiahAlanLee/arr_net.git arr_net
git -C arr_net switch --detach 79e01678783c4679edf4071de810c3c80c03d75e
git clone https://github.com/JosiahAlanLee/Leviathan.git Leviathan
git -C Leviathan fetch origin refs/pull/373/head
git -C Leviathan switch --detach b26c4befbd5da2e7d526f6486b375168b19fc679
git clone https://github.com/JosiahAlanLee/leviathan_media_router.git
cd leviathan_media_router
# While the implementation is under review, select its branch.
test -f Cargo.toml || git switch codex/uefi-bytebus-router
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

The [harness](scripts/vm_media_router.py) boots a copy of the virtual USB disk, checks ARP, exchanges state and a health query, verifies non-silent 16-bit stereo audio and reads the guest log from FAT32. The guest uses UEFI boot services for networking and accesses the emulated audio controller directly. No root privileges or physical USB drive are required.

| Output under `target/uefi/test/` | Contents |
| --- | --- |
| `leviathan-out.wav` | Captured Intel HDA output, including any repeated audio |
| `router-serial.log` | Boot milestones and final counters |
| `router.img` | Virtual USB disk containing `LEV0001.TXT` |

### Check timing separately

```sh
python3 scripts/vm_media_router.py
```

This boots a fresh VM and exits unsuccessfully if the final log records any underruns or missed render deadlines. The explicit `--smoke` option still reports those failures but checks only I/O for its exit status. Each invocation replaces the previous capture.

In the initial QEMU TCG runs, both boots exchanged packets and rendered 12,288 non-silent frames. Each recorded **24 underruns and 192 missed deadlines**. The driver requests 64 frames every 1.33 ms and queues 16 periods, about 21.33 ms of buffer capacity. Those figures describe the render schedule. End-to-end latency remains unmeasured.

The [driver](src/hda.rs) acknowledges codec responses with controller interrupts masked. Reading time for the network loop preserves the elapsed interval used to detect a full DMA ring wrap. Early health replies and non-silent WAV data alone can miss a buffer repeating while synthesis falls behind.

## Source map

- [Firmware entry points](src/main.rs) run the QEMU and hardware loops.
- [Router](src/router.rs) connects the network stack to the shared endpoint. Eight optional relay slots support identity, inversion, AND and XOR. The demo leaves those slots empty.
- [DSP engine](src/dsp_engine.rs) owns the demo pattern, synthesis and callback timing.
- [DMA mappings](src/iommu_multi.rs) and [floating-point setup](src/fpu.rs) support the experimental hardware path.

The hardware profile leaves boot services and attempts direct control of a network adapter and HDA device. It has only been compiled. Device compatibility, DMA isolation and audio performance remain unverified. To compile it locally without writing any physical media, run `bash scripts/build_uefi.sh hardware`.

## License

[BSD 3-Clause](LICENSE). The sibling projects retain their own licenses.
