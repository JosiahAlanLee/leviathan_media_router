# Private Secure Boot development

The offline x86-64 tracker can be signed with a local development certificate and tested with QEMU/KVM. The test enrolls the public certificate only in disposable OVMF variable stores. It never edits the host firmware, a physical disk or the original image. Stock computers have no reason to trust this certificate.

## Build and sign

Use the offline SSE2 prerequisites in the README plus OpenSSL, sbsigntool, mtools and zip. Use a trusted checkout and review the build before signing. Run the initialization command only once per developer.

```sh
bash scripts/sign_efi.sh init
RUSTC_BOOTSTRAP=1 bash scripts/build_uefi.sh l14-sse2
bash scripts/sign_efi.sh sign
```

The key directory is `${XDG_DATA_HOME:-$HOME/.local/share}/leviathan-efi/dev-signing`. Initialization refuses to replace an existing directory. The three-year RSA development key is unencrypted for local automation and restricted by filesystem permissions. Keep it outside source control, build artifacts and shared folders. Anyone with the private key can sign software trusted by these test VMs. Use a separate protected identity for production.

The signer checks the source image against the compiled EFI file and verifies the signed copy. Outputs in `target/uefi/private/` include a signed image, USB ZIP, standalone EFI, public certificate and checksums. The ZIP contains only the signed boot file and volume marker. Rebuild and sign again when the code changes.

## Verify in KVM

Install virt-firmware (Ubuntu package python3-virt-firmware), QEMU x86, 4 MiB OVMF with Secure Boot, Python 3 and the tools above. Set RNET_VM_PREFIX for a nonstandard QEMU installation and OVMF_DIR for a separate firmware directory. Run from the repository root.

```sh
bash scripts/test_secure_boot.sh
```

Each run creates a test directory under the private build outputs. The script provisions temporary platform and exchange certificates, discards their private keys and puts only the tracker signing certificate in the image trust database. The baseline test boots three copies using Q35 with SMM, protected flash and separate copies of the same enrolled variables.

- The signed image must start from USB, initialize audio, render music and shut down through the UI.
- The original unsigned executable and a copy changed after signing must both fail signature verification and receive a USB-specific firmware denial without creating a tracker log.

Inspect enrollment.txt, the serial traces and signed.log in the printed evidence directory. The VMs use emulated HDA with no host audio output. No physical hardware compatibility or public trust is implied.

The workstation-release suite adds manual cutout, overload, missing-codec and unsupported-controller cases. See [offline HDA ownership and DMA shutdown](offline-dma.md).

The development key checks require Python 3.11+, OpenSSL 3, an owner-only directory and owner-only regular files with one link. Keep both db.key and db.pem in the private directory restricted. The [release custody rehearsal](release-custody.md) uses separate public certificates and external approvals.

See [final packaging and strict runtime verification](final-packaging.md) for the memory protection tests and firmware prerequisites.

## Separate visual and audio regressions

Run the following after building and privately signing `workstation-release`. Use KVM, ffmpeg and the memory-protected OVMF pair described in [final packaging](final-packaging.md). The combined command runs the guests sequentially to avoid competing for CPU time.

```sh
WS_REQUIRE_MEMORY=1 bash scripts/test_secure_boot.sh workstation-release both
```

Use `visual` or `audio` instead of `both` to run a single pass. Omitting the pass keeps the original Secure Boot suite, including fault injection and recording. Each split invocation verifies the signed package, enrolls the development certificate in disposable firmware, and checks that OVMF refuses both unsigned and modified images. Each guest starts with fresh copies of the enrolled variables and the same hash-checked disk.

- **Visual** captures mixer, FX rack, file browser and instrument screens. It checks control positions, edits and score recall. QEMU screen capture can delay the virtual audio clock reads, so this pass reports deadline misses without using them as a timing verdict. Xruns and unexpected audio cutouts still fail.
- **Audio** replays the mixer and FX gestures without any screenshot commands. It requires non-silent 48 kHz stereo output in both channels, score recall, zero missed deadlines, zero xruns and no cutout. The guest raises its monitor gain for the WAV capture. No host speaker output is used.
- **Both** also compares the two mixer and FX input sequences after excluding screenshots, and compares both saved score slots byte for byte between passes.

The printed evidence directory contains logs, command traces, captures and disposable disks. Check `audio/{mixer,fx}/guest.log` for mean and peak callback durations in microseconds. The 64-frame budget is 1,333 µs. These virtual-machine results do not measure physical output latency.

For the unsigned l14-sse2 development image, `test_graphical_mixer.sh` and `test_fx_rack.sh` accept `visual`, `audio` or `both` (default).
