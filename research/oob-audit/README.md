# Shared bare-metal platform audit

## Decision

Build on the existing Leviathan hardware path and arr_net static DMA windows. Keep the OOB workspace as a source of test cases and interface ideas. **Block adoption of its reclaiming DMA arena** until ownership, revocation and range checks are enforced. The Intel surplus HAL is useful as a second consumer of checked buffers. Neither archive provides a bootable platform.

The first useful milestone is a host-tested plan for two NICs, HDA and xHCI with separate requester windows. The current single auxiliary slot is already occupied by HDA. Adding a USB device class behind xHCI does not create another PCI requester. Keep the signed workstation on its existing firmware protocols and leave recovery, remote control and network policy out of that build.

## Evidence and scope

Reviewed Leviathan EFI a47a16b with sibling arr_net d978657 and Leviathan b26c4be. Archive references below use crate names and src/lib.rs lines from the two exact inputs pinned in [run.sh](run.sh). The audit covers source contracts and host behavior. Hardware identities and register recipes in the supplied design documents are unverified assumptions.

| Component | Implemented | Boundary |
| --- | --- | --- |
| OOB workspace | Five no_std libraries for grants, serial buffering, watchdog votes, configuration and coordination | No EFI entry, arr_net link, concrete IOMMU, USB host controller, NIC driver or hardware watchdog. Cargo flags the unused oob-dma dependency in oob-appliance. |
| arr_net | crates/rnet-efi/src/alloc_arena/reclaim.rs is a CPU heap. dma.rs and iommu/multi.rs:40–112 separately plan NIC and auxiliary DMA, check conflicts and build per-requester trees. iommu.rs includes controllers and fault polling. | Static setup with at least one NIC and at most one auxiliary controller. Heap reclamation proves nothing about DMA revocation. No dynamic unmap completion contract in this path. |
| Leviathan hardware | src/main.rs:1577–1796 exits Boot Services, prepares NICs and HDA, checks translation unit coverage and enables translation before bus mastering. src/hda.rs:1187–1215 makes only page zero writable by HDA. | The disable loop covers selected NICs and HDA. Do not infer that all firmware devices are idle. After enable, an HDA init error at line 1850 reaches halt_forever at 2223, which prints and spins. No shutdown proof there. |
| Leviathan workstation | src/snp_qemu_boot/laptop/dma.rs:193–252,283–290 keeps CPU and device addresses separate, checks full mapping size, stops HDA, verifies bus mastering off and flushes before unmap and free. | Preserve the EFI token even when null. Failed stop or unmap pins storage. EFI ownership ends with its boot-services lifetime. Keep native controller ownership separate. |
| Surplus Intel HAL | oob-hal-spt:52–180,194–257 classifies IDs and encodes VLAN tables, descriptors, timer values and UART writes. | Pure codecs. No ring ownership, controller handoff or DMA mapper. Its Realtek match is 10ec:8168, outside the OOB proposal's 10ec:8125 target. VLAN separation on one NIC still shares one DMA requester. |

## DMA findings

**Blocker 1 — A grant has no arena identity.** oob-dma:49–57,126–134,200–225. Two fresh arenas issue slot zero and generation one for the same PCI function. With different physical ranges, IOVAs and sizes, reclaiming A's handle through B successfully unmapped B and invalidated B's real handle. This is reproducible with one ordinary model mapper. The stored entry determines the range, so validating the BDF alone cannot distinguish owners. Bind an opaque, non-copyable lease to a unique arena lifetime, backend domain and epoch. Reject foreign leases before mapper calls. Retire an exhausted epoch instead of recycling the wrapping u32 counter at line 179. Wrap was identified by inspection.

**Blocker 2 — Mapping and revocation lack a shared owner.** Lines 98–115,137–175,200–225. The caller supplies a mapper independently on each operation. A second mapper that treats absent entries as successfully unmapped left the original model mapping live while the bitmap became free. A model that installed page one then returned an error allowed the next requester to receive the same physical page. These are contract gaps demonstrated with injected backend behavior. No real IOMMU was involved. Require a domain-owned mapper, reserve before publishing, and distinguish clean rollback from unknown completion. Quarantine both physical and device ranges on uncertainty.

**Blocker 3 — Reclaim has no device completion prerequisite.** An explicit unmap error does retain the bitmap and grant, and a stale handle after normal reuse is rejected. A successful return alone carries no defined ordering for device stop, queued writes or translation invalidation. Require a device-specific drain and a backend completion acknowledgement before reuse. During shutdown verify bus mastering off where owned. A timeout, fault or ambiguous partial operation must pin the range until verified reset. Keep static windows for the first release.

**Required validation — Requesters, ranges and access.** Lines 9–29,144–172,190–197. The constructor folds device 32 and function 8 onto zero. Public fields also permit unchecked values. Reject invalid input and include segment and translation unit in domain selection. A two-page request starting at the final aligned u64 physical page reached the mapper. Validate the entire physical and IOVA extents, device address width, reserved regions, table storage and conflicts across arenas with checked arithmetic. Require owned backing memory. Preserve the requested byte count separately from page capacity, clear padding before exposure and scrub between owners. The direction passed to a mapper cannot encode HDA's mixed permissions in one uniform grant. Preserve per-page rights including read-only NIC TX data and HDA BDL/PCM.

## Other integration findings

- **Descriptor boundary.** oob-hal-spt:144–180 accepts a raw IOVA and length. The probe encoded 4097 bytes against a one-page allocation and decoded a completion of that size. These are valid codec observations, with no transfer performed. Require a live, direction-appropriate buffer slice on submission. Validate completion status, errors, actual posted capacity and VLAN policy before delivering bytes. The TX codec masks tags while the allowlist rejects reserved IDs. Use one validated policy type.
- **Recovery integrity.** oob-serial-mux queue_tx discards push_slice's count. A full 1024-byte queue still reports success. oob-appliance apply_authenticated_recovery_frame advances the generation before enqueue and reports the requested length. Reserve the full frame or return backpressure without advancing state. Distinguish accepted, transmitted and confirmed application. oob-wg-cfg supplies a parser, verifier interface, timestamp and replay helpers. The caller supplies authenticated transport and durable epoch/generation state. Endpoint matching and test doubles cannot establish those properties.
- **Watchdog freshness.** oob-watchdog:45–65 retains votes across unsuccessful finish_tick calls. Two incomplete ticks together issued a pet, consistent with the supplied test. Specify the intended time window. If every poll must be healthy, clear all votes at each boundary. Otherwise enforce explicit per-stage deadlines and test stalled stages. Keep the audio deadline independent of recovery work.

## First implementation and acceptance gates

1. Factor a no_std, allocation-free window planner from arr_net. Represent CPU, physical and device addresses separately. Accept a bounded list of auxiliary regions with distinct windows and permissions. Compare existing NIC and HDA tables byte-for-byte before enabling additional devices. Reject duplicate requesters, overlapping storage, unsupported translation units and address overflow.
2. Test both table formats with two NICs, HDA and a synthetic xHCI controller. Check allowed reads and writes, forbidden cross-device access, guard pages, and a configuration without networking. The current tables require a NIC. Keep device queues and DMA allocation off the audio render loop.
3. Model reserved → mapped → in flight → drained → revoked → scrubbed → free. Add a terminal quarantined state on uncertain transitions. Reverse the gap assertions in the replacement implementation's acceptance suite. Include stale epochs, partial setup, delayed invalidation, startup failure after enable and repeated shutdown. Never recycle a page on a timeout.
4. Only then test an independent boot harness in QEMU and on the intended NUC. Record actual PCI IDs, IVRS coverage, controller ownership, fault logs, shutdown evidence and audio underruns under load. Treat Secure Boot verification as a separate test. Neither archive supplies a boot image.

## Reproduction and results

From the research worktree with Bash, sha256sum, unzip, rustup stable and the x86_64-unknown-uefi target installed, run the following with the original ZIP paths. The runner checks both hashes before compiling source in temporary storage. No vendor source is committed.

```sh
bash research/oob-audit/run.sh /path/rnet_oob_console_architecture.zip /path/rnet_win10_surplus_1l_spt_hal.zip
cargo +stable test --locked --offline --manifest-path ../arr_net/Cargo.toml -p rnet-efi --test multi_port
cargo +stable test --locked --offline --no-default-features --features host-check,workstation-release --bin leviathan-efi laptop::dma
```

With rustc 1.100.0 both archives passed UEFI library checks. All 7 OOB and 3 HAL unit tests passed in each of debug and release. All 9 [characterization probes](probes.rs) matched in both profiles. A passing gap probe means the behavior was reproduced. The separate host comparisons passed 3 arr_net multi_port tests and 2 workstation DMA tests. No QEMU, Secure Boot, hardware DMA, board qualification or performance result is claimed.
