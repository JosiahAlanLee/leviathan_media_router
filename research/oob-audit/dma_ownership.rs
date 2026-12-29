// SPDX-License-Identifier: BSD-3-Clause
//! Offline only. Addresses label synthetic pages and are never dereferenced.
use leviathan_efi::hda::{HdaDmaLayout, HDA_DMA_PAGES};
use rnet_efi::{acpi::PciBdf, dma::*, iommu::*};

#[test]
fn two_nics_audio_and_usb_have_independent_owners() {
    let audio = HdaDmaLayout::new_iommu(0x3000000).unwrap();
    let hda = AuxIommuDevice {
        bdf: PciBdf::new(0, 0, 31, 3),
        region: audio.as_aux_dma_region().unwrap(),
    };
    let usb = AuxIommuDevice {
        bdf: PciBdf::new(0, 0, 20, 0),
        region: AuxDmaRegion::for_slot(1, 0x3100000, 8, 5).unwrap(),
    };
    let nics = [0, 1].map(|i| NicIommuPort {
        bdf: PciBdf::new(0, 3, 0, i),
        arena: BounceArenaLayout::for_port(0x2000000 + u64::from(i) * 0x200000, i as usize)
            .unwrap(),
    });
    type Tables = MultiPortVtDTableStorage<2, 2>;
    let mut memory = Box::<Tables>::new_uninit();
    // SAFETY: repr(C) tables contain only pages of u64. No physical access.
    let mut tables = unsafe {
        memory.as_mut_ptr().write_bytes(0, 1);
        memory.assume_init()
    };
    let plan = tables
        .prepare(0x40000000, &nics, &[hda, usb], false)
        .unwrap();
    let mut owners = plan
        .activate(|ids| {
            ids == [
                (nics[0].bdf, 1),
                (nics[1].bdf, 2),
                (hda.bdf, 3),
                (usb.bdf, 4),
            ]
        })
        .unwrap();
    let sound = owners.claim(hda.bdf).unwrap();
    let host = owners.claim(usb.bdf).unwrap();
    for page in 0..HDA_DMA_PAGES {
        let (phys, addr, perm) = audio.page_mapping(page);
        assert_eq!(hda.region.page_mapping(page), Some((phys, addr, perm)));
        assert_eq!(
            sound.checked_iova(page * PAGE_SIZE, PAGE_SIZE, false),
            Some(addr)
        );
        assert_eq!(
            sound.checked_iova(page * PAGE_SIZE, PAGE_SIZE, true),
            (perm == DmaPerm::ReadWrite).then_some(addr)
        );
    }
    assert_eq!(
        sound.checked_iova(HDA_DMA_PAGES * PAGE_SIZE, 1, false),
        None
    );
    assert_eq!(
        host.checked_iova(0, 5 * PAGE_SIZE, true),
        Some(AUX_DMA_IOVA_BASE + 0x200000)
    );
    assert_eq!(host.checked_iova(5 * PAGE_SIZE, 1, true), None);
    for nic in nics {
        let lease = owners.claim(nic.bdf).unwrap();
        assert_eq!(
            lease.checked_iova(0, PAGE_SIZE, true),
            Some(nic.arena.rx_ring_iova())
        );
        assert_eq!(
            lease.checked_iova(TX_SLOTS_START_PAGE * PAGE_SIZE, 1, true),
            None
        );
        assert_eq!(
            lease.checked_iova(TX_SLOTS_START_PAGE * PAGE_SIZE, 1, false),
            nic.arena.tx_slot_iova(0)
        );
        assert!(owners.claim(nic.bdf).is_none());
    }
    assert_eq!(host.stop(|_| true, |_| false), StopOutcome::Quarantined);
    assert!(owners.claim(usb.bdf).is_none());
    assert_eq!(
        sound.checked_iova(PAGE_SIZE, PAGE_SIZE, false),
        Some(audio.bdl_dma())
    );
}
