# Leviathan and arr_net hardware checker 0.1

## Before buying

Ask for the PCI hardware IDs of the **audio controller** and **wired Ethernet** on the exact unit. A codec name such as Realtek Audio or the CPU generation alone is insufficient. A photo of hardware IDs or an existing PCI inventory is enough. There is no need to send a serial number, disk information, account details or a complete system report.

Suggested seller message

> Could you send the PCI vendor and device IDs for the audio controller and wired Ethernet on this exact laptop? A cropped photo is fine. Can you also confirm it boots from USB and plays sound through speakers and headphones? Please leave the firmware settings unchanged.

For this build the workstation matches Intel 8086:0f04 and 8086:2668 in class 0403, and 8086:51c8 and 8086:51ca in class 0401 or 0403. The native Ethernet driver matches Intel 8086 devices 15f2, 15f3, 15f7, 15f8, 3100, 125b, 125c and 125d, and Realtek 10ec devices 8125, 8126, 8127 and 3000. Look for class 0200. Ethernet is optional for the standalone tracker.

On Linux x86-64 the bundled lookup runs as `./fitcheck-linux-x86_64 8086:51c8 10ec:8125`. From the source directory you can screen IDs on a desktop without booting the laptop.

```sh
cargo +stable run --locked --offline -- 8086:51c8 8086:15b7 10ec:8125
```

## On a machine you own or have permission to test

The packaged EFI/BOOT/BOOTX64.EFI is an **unsigned** x86-64 UEFI application. A firmware signature refusal leaves compatibility unknown. Keep existing trust settings intact. The software does not enroll keys or change boot policy.

Use a dedicated, empty FAT-formatted USB with the supplied EFI directory at its root. Never replace an existing boot file. Preparing that medium is a separate write operation. This package includes no USB installer. Select the removable boot entry once or launch the application from an authorized UEFI shell. Photograph the text report. Q, Escape or about two minutes returns control to the caller. Firmware can then continue its usual boot sequence, including booting an internal OS. If that is undesirable, use an isolated machine without internal storage or a controlled shell session.

## Reading the report

- **CANDIDATE** means the observed IDs and basic firmware prerequisites match. Verify actual sound, input and boot trust separately. An Ethernet mismatch does not block standalone music work.
- **NO MATCH** applies to this build and the functions exposed by firmware. It does not diagnose broken hardware.
- **CHECK or UNKNOWN** means more evidence is needed. Avoid relying on the model name alone. A partial scan suppresses positive verdicts.
- The router uses broader audio classification. A common unit is an indication from arr_net's ACPI parsers. In particular IVRS matching uses PCI segment and cannot guarantee isolation. xHCI presence cannot confirm USB handoff, HID, MIDI or audio.
- The checker summarizes the highest-priority audio candidate, one workstation match, up to two supported NICs, one unmatched Ethernet function and one xHCI controller. The console GOP check uses the current mode. It does not switch video modes.

## Read-only boundary

Adapted from the supplied ThinkPad probe. Firmware calls read SecureBoot and SetupMode, the console graphics mode, the memory map, ACPI reclaim memory and PCI I/O protocol configuration IDs and class codes. The app uses UEFI text output and keyboard input. There are no application disk operations, device configuration writes, raw port accesses, BAR reads, DMA mappings, firmware variable changes, network connections, or controller ownership changes. The firmware itself runs normally. Display output and volatile firmware state are outside any guarantee of zero electrical writes.

The checker trusts the firmware ABI. It caps PCI enumeration at 256 handles, the memory map at 32 KiB, XSDT entries at 256 and individual ACPI tables at 1 MiB. Only complete ranges within one ACPI reclaim descriptor are read. Missing or rejected table data remains unknown. No diagnostic file is saved by the EFI application.

## Reproduction

Source lives in research/compat-check in leviathan_media_router. Use sibling arr_net at d978657 and Leviathan at b26c4be. The checker shares their actual Rust audio, NIC and ACPI policies. The desktop and EFI binaries have separate entry points.

```sh
cargo +stable test --locked --offline --tests
cargo +stable build --locked --offline --target x86_64-unknown-uefi --release
python3 qemu.py
```

Requires the UEFI Rust target, QEMU with TCG, OVMF 4M firmware, Python 3 and mtools. Set RNET_VM_PREFIX for a nonstandard installation or OVMF_DIR for the firmware. The harness generates a disposable FAT image, presents it read-only and compares its SHA-256 before and after. Each guest gets a temporary firmware variable store. No host disks or network peers are attached.

Tested with QEMU 6.2 and Secure Boot off. Intel DMAR with 8086:2668 produced a workstation candidate. AMD IVRS with 8086:293e and a third guest without audio both produced no workstation match. All three reported xHCI. The emulated NICs had no native driver match. Positive NIC and router cases used synthetic host fixtures. No physical machine, audio playback, active DMA or Secure Boot acceptance was tested.
