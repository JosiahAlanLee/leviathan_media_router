# Offline HDA ownership and DMA shutdown

This applies to the offline laptop builds, including `workstation-release`. The network router and post-ExitBootServices hardware profile use different lifecycles. The implementation depends on working boot services, a conforming PCI I/O protocol and accessible HD Audio registers.

## Acquisition

1. The laptop probe filters Intel and AMD IDs and classes in [laptop_audio_supported](../src/hda.rs). The USB app requests PCI I/O with BY_DRIVER on the selected handle. It does not request EXCLUSIVE or evict a driver. No claim means silent editing.
2. The [PCI lease](../src/snp_qemu_boot/laptop/dma.rs) rechecks the ID and class and compares BAR0 against the firmware memory descriptor. Direct accesses require a matching page-aligned base, no host translation and at least 16 KiB. PCI bus mastering must read back disabled before register setup. The controller must enter reset before acquisition continues.
3. The lease keeps the host pointer, page count and mapping token together. It requires a complete 16 KiB common buffer with page-aligned addresses and a device range below 4 GiB. Firmware may translate the DMA address. The mapping by itself makes no claim about IOMMU isolation.
4. The app enables bus mastering only after the preceding checks and verifies the PCI command register before codec probing. Failed setup uses the same terminal cleanup as an active controller.

## Experimental AMD analog audio

The workstation accepts AMD `1022:15e3` class `040300` only ([Linux HDA reference](https://codebrowser.dev/linux/linux/sound/hda/controllers/intel.c.html#2617)). It excludes the [MSI subsystem 1462:ee59](https://codebrowser.dev/linux/linux/sound/hda/controllers/intel.c.html#2078), separate ACP and display functions, and keeps the Bay Trail PCI workaround Intel-only. It rechecks the PCI identity after claiming the handle. Audio starts at 0% monitor gain even on the development build.

The initial AMD path permits a Realtek codec or the QEMU output codec. It requires an external line-out or headphone pin with a discovered connection to an analog stereo DAC. No speaker, HDMI, unknown codec or speculative first-input fallback is enabled. Unsupported topologies retain silent editing. The existing SILENT.TXT opt-out skips controller setup altogether.

This is a compatibility candidate. A matching controller ID alone cannot verify board routing, codec quirks or DMA timing. Stock QEMU models Intel HDA. Even with an AMD PCI identity fixture its controller behavior remains emulated. Record controller, codec and teardown logs and check analog output on authorized hardware before claiming support for a specific machine.

## Terminal cleanup

The [poll loop](../src/snp_qemu_boot/laptop.rs) consumes the audio session on shutdown, manual monitor cutout, overload, no progress, USB pause failure or failed jack control. A reversible USB pause stops the output stream only. Its timeout has an iteration bound independent of WALCLK. Failed pauses cannot resume playback.

For an active controller, capture the output cursor and request stop. On the supported HP codec, attempt and verify the hardware mute before disabling command DMA. Mute verification is logged separately. The common shutdown path masks interrupts, stops every stream, disables the CORB and RIRB engines and position reports, asserts controller reset, and checks reset and idle twice. The polling loops request at most 6.2 ms of stall time per reset attempt. Firmware call latency and MMIO completion are outside that bound.

PCI bus mastering is disabled and read back even if the controller stop fails. The firmware flush must succeed for an armed mapping. Only a verified stop, bus-master disable and flush permit unmapping. Only successful unmapping permits returning mapped pages. If these checks fail, the application retains the affected resources until reset and does not use audio again. A failed free likewise prevents closing the claim. This protects against premature page reuse. A malfunctioning device can still fail to stop.

For a clean exit, restore any changed Bay Trail No Snoop setting and undo memory decoding enabled by the app, then close PCI I/O. Bus mastering stays off and the controller stays in reset. The log reports individual results. A true flag for an inapplicable operation means no work was required.

```text
HDA teardown idle=true master_off=true flushed=true released=true restored=true closed=true
```

The panic path attempts an emergency MMIO stop without firmware calls or deallocation. A panic, firmware hang, sudden power loss or inaccessible device cannot guarantee the normal teardown sequence. Physical readback and analog mute still need independent hardware validation.

## Regression checks

Use the [workstation release instructions](../README.md#restricted-workstation-release-candidate). The Secure Boot suite checks exactly one clean teardown per claimed controller on normal shutdown, active manual cutout, a missing codec and a forced polling stall. Unsigned and modified images must be rejected before tracker startup. Host tests exercise altered resource descriptors, stuck control bits and failed unmap/free ordering. On physical hardware, compare the new numbered USB log against the line above and check HP mute status separately. A silent start alone does not prove successful teardown.

Protocol references include [UEFI PCI bus support](https://uefi.org/specs/UEFI/2.10/14_Protocols_PCI_Bus_Support.html) and [UEFI boot services](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html).

## Next physical target · GMKtec NucBox M5 Ultra

The [manufacturer's specifications](https://de.gmktec.com/products/gmktec-nucbox-m5-ultra-amd-ryzen-7-7730u) list a Ryzen 7 7730U, two RTL8125 Ethernet ports and a front 3.5 mm CTIA jack. The codec, PCI IDs, board revision and usable firmware interfaces on the actual unit are unconfirmed.

The first milestone is a silent USB boot. The offline driver deliberately skips AMD audio functions. The generic PCI classification code recognizes some AMD devices, but that does not grant hardware access. The QEMU unsupported-device test uses ICH9 as a stand-in for a non-allowlisted controller. It does not simulate AMD hardware.

1. Use an authorized boot policy, a dedicated writable USB volume, a directly connected monitor and a keyboard. Keep analog outputs disconnected. Record the board and firmware version. The private development certificate is not a factory trust anchor.
2. Allow the normal read-only PCI inventory. Check the numbered LEV log for GOP, multimedia PCI IDs, device classes and silent tracker startup. No HDA ownership or teardown line is expected for unsupported controllers.
3. Verify editing, score recovery and shutdown. Separately inventory analog versus display audio, subsystem IDs and codec routing on the actual machine before adding support. Keep Ethernet integration separate from the offline build.
4. Require verified stop, bus-master disable, firmware flush, unmap, page release and protocol close before treating any newly supported audio path as tested.
