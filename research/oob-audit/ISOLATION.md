# Offline DMA ownership and isolation

The matching arr_net research branch is codex/oob-platform-audit at a34c6de. The earlier audit describes the baseline. This experiment replaces no boot or signing code. From this EFI worktree run `bash research/oob-audit/test-dma.sh` with arr_net-oob and Leviathan as siblings. An optional first argument overrides the arr_net path. Use Rust stable with the x86_64-unknown-uefi target installed.

The runner builds in a temporary directory and runs host tests with synthetic addresses. It checks compilation for the EFI libraries and hardware entry point. It never starts firmware, executes an EFI image, stages USB media, signs a release or accesses physical controllers. The normal workspace keeps its original dependency paths.

## Implemented model

The planner supports zero to four NICs and zero to four auxiliary devices with at least one requester. Each auxiliary slot gets a separate aligned 2 MiB window. Slot zero retains HDA's existing address. The default capacity stays at one auxiliary device. Each mapping grants writes only to a leading page range. Invalid BDF fields, duplicate slots, duplicate requesters, mixed segments, table collisions, overlapping backing ranges and out-of-range spans fail planning.

PreparedDomains holds the table borrow. A simulated completion callback gates activation. ActiveDomains allows one non-copyable DeviceLease per PCI requester per activation. A lease checks nonempty byte spans and device write permissions. Stop consumes it, attempts both drain and disable callbacks, and returns StoppedPinned or Quarantined. Neither result permits another claim in that activation. The model relies on the caller for physical ownership, topology, completion and lifetime beyond the borrow. It cannot prevent a new independent plan for the same synthetic addresses. It has no live unmap or reuse path.

## Verification

| Requester | IOVA | Mapped pages | Writable prefix |
| --- | --- | ---: | ---: |
| NIC 0 | 0x10000000 | 258 | 130 |
| NIC 1 | 0x10400000 | 258 | 130 |
| HDA | 0x11000000 | 3 | 1 |
| Synthetic xHCI | 0x11200000 | 8 | 5 |

The arr_net auxiliary test walks generated VT-d three-level, VT-d four-level and AMD-Vi tables. Four owners × four targets × 512 pages × two directions × three formats gives 49,152 comparisons per build profile. Each checks the translated physical address or absence of access. Additional cases cover unknown requesters, the fault sentinel, full eight-window offline capacity, legacy offsets, auxiliary-only operation, failed activation, failed drain, double claim and descriptor bounds.

The [EFI integration test](dma_ownership.rs) uses the actual HdaDmaLayout, including the larger workstation ring. It checks NIC TX restrictions and confirms that a simulated USB disable failure leaves the audio lease usable.

Host results include 16 arr_net tests with one existing ignored doctest, four auxiliary release tests, 50 hardware-profile tests and 61 workstation-profile tests. These are software results. The USB split is illustrative. No xHCI driver, hardware isolation, live shutdown, Secure Boot or target compatibility is established. The existing AMD controller activation limit remains five domains. Eight windows are supported only by the offline planner in this work.
