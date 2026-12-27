# Leviathan Media Router v0.2

A bootable Rust instrument that plays a tracker pattern and responds to control messages over Ethernet. It runs as an x86-64 UEFI application. The music is synthesized on the machine that boots it.

[Leviathan](https://github.com/JosiahAlanLee/Leviathan) supplies the tracker, synthesizers and [ByteBus LAN protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md). [Arr-net](https://github.com/JosiahAlanLee/arr_net) supplies the network stack, Ethernet framing and firmware support. This repository connects them to an Intel HD Audio output driver.

**Experimental.** The QEMU prototype exchanges control packets and produces stereo sound. Software emulation has repeated audio buffers and missed deadlines. Real hardware remains untested.

## What plays

A 16-row pattern runs at 124 BPM. A kick keeps time under an eighth-note ByteBus pulse, syncopated four-operator FM bass and an Otis Twin drone. The test peer sends `0xA5` to the ByteBus voice. The register published by the tracker stays local, so the two endpoints can influence each other without echoing every received word back.

| Link | Test peer | Firmware | Job |
| --- | --- | --- | --- |
| Control | 192.168.77.1 UDP 9488 | 192.168.77.2 UDP 9489 | Studio routes and health queries, with status on TCP 9480 |
| Synth | 192.168.78.1 UDP 9489 | 192.168.78.2 UDP 9489 | Publishes stream 1 and receives stream 3 |

The QEMU harness sends 0x0F on control stream 2 and expects 0xF0 on synth stream 102. This tests an explicit ByteBus route. Ordinary IP traffic stays on its own link. The hardware profile uses the identity transform on the same route. Single-NIC firmware combines the two roles when only one supported device is found.

Only control state travels over the network. The endpoint sends at most 25 updates per second and releases the remote word after 750 ms without a fresh packet. The [wire protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md) has no authentication. Keep it on a trusted private link. The QEMU test uses two private socket pairs with no network uplink.

## Reproduce the prototype

Keep the v0.2 router, Arr-net with the multi-device changes, and [Leviathan #373](https://github.com/JosiahAlanLee/Leviathan/pull/373) in sibling directories named `leviathan_media_router`, `arr_net` and `Leviathan`. The review bundle includes both patches. Run the following in its extracted directory if starting from the upstream base revisions.

```sh
git clone https://github.com/JosiahAlanLee/arr_net.git arr_net
git -C arr_net switch --detach afd40657b83d8c2c88bcb7ab232e93c7d953ecae
git -C arr_net apply ../arr-net-v02.patch
git clone https://github.com/JosiahAlanLee/Leviathan.git Leviathan
git -C Leviathan fetch origin refs/pull/373/head
git -C Leviathan switch --detach b26c4befbd5da2e7d526f6486b375168b19fc679
git clone https://github.com/JosiahAlanLee/leviathan_media_router.git
git -C leviathan_media_router switch --detach c9124c7cfb7f9040c7c6ec17e4a81e77c95d69d1
git -C leviathan_media_router apply ../router-v02.patch
cd leviathan_media_router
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

In the v0.2 QEMU TCG tests, all three boots exchanged packets and rendered 12,288 non-silent frames. Each recorded **24 underruns and 192 missed deadlines**. The driver requests 64 frames every 1.33 ms and queues 16 periods, about 21.33 ms of buffer capacity. Those figures describe the render schedule. End-to-end latency remains unmeasured.

The [driver](src/hda.rs) acknowledges codec responses with controller interrupts masked. Reading time for the network loop preserves the elapsed interval used to detect a full DMA ring wrap. Early health replies and non-silent WAV data alone can miss a buffer repeating while synthesis falls behind.

## Source map

- [Firmware entry points](src/main.rs) run the QEMU and hardware loops.
- [Router](src/router.rs) connects the network stack to the shared endpoint. Eight optional relay slots support identity, inversion, AND and XOR. The dual-NIC demo configures one slot.
- [DSP engine](src/dsp_engine.rs) owns the demo pattern, synthesis and callback timing.
- DMA mappings in Arr-net’s `rnet-efi` and [floating-point setup](src/fpu.rs) support the experimental hardware path.

The hardware profile leaves boot services and attempts direct control of up to two network adapters and one HDA device. It has only been compiled. Device compatibility, DMA isolation and audio performance remain unverified. To compile it locally without writing any physical media, run `bash scripts/build_uefi.sh hardware`.

## License

[BSD 3-Clause](LICENSE). The sibling projects retain their own licenses.
