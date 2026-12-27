// SPDX-License-Identifier: BSD-3-Clause
//! Multi-BDF Intel VT-d (`DMAR`) and 256-bus AMD-Vi (`IVRS`) page-table builder
//! isolating **both** the PCIe Ethernet PMD (`IOVA 0x1000_0000`, `BounceArenaLayout`)
//! and the PCIe Intel HDA controller (`IOVA 0x1020_0000`, `HdaDmaLayout` with
//! Read-Only `BDL` and PCM output pages).

use rnet_efi::acpi::PciBdf;
use rnet_efi::dma::{BounceArenaLayout, DmaPerm, ARENA_MAPPED_PAGES};
use rnet_efi::iommu::PageTablePage;

use crate::hda::{HdaDmaLayout, HDA_DMA_PAGES, HDA_IOVA_BASE};

/// Pre-allocated Intel VT-d Second-Stage (`SLPT`) tables supporting up to two
/// distinct PCI buses (e.g. Root-Complex HDA on `00:1f.3` + discrete I226 NIC
/// on `03:00.0`) sharing a 4-level IOVA space covering `0x1000_0000` (NIC) and
/// `0x1020_0000` (HDA).
#[repr(C, align(4096))]
#[derive(Debug)]
pub struct DualVtDTableStorage {
    pub root_table: PageTablePage,
    pub context_nic_bus: PageTablePage,
    pub context_hda_bus: PageTablePage,
    pub slpt_l4: PageTablePage,
    pub slpt_l3: PageTablePage,
    pub slpt_l2: PageTablePage,
    /// `slpt_l1[0..2]` map NIC `0x1000_0000..0x1010_2000`;
    /// `slpt_l1[2]` maps HDA `0x1020_0000..0x1020_3000`.
    pub slpt_l1: [PageTablePage; 3],
}

impl DualVtDTableStorage {
    pub fn clear_in_place(&mut self) {
        self.root_table.clear_in_place();
        self.context_nic_bus.clear_in_place();
        self.context_hda_bus.clear_in_place();
        self.slpt_l4.clear_in_place();
        self.slpt_l3.clear_in_place();
        self.slpt_l2.clear_in_place();
        for tbl in &mut self.slpt_l1 {
            tbl.clear_in_place();
        }
    }

    pub fn populate(
        &mut self,
        storage_phys: u64,
        nic_bdf: PciBdf,
        nic_arena: BounceArenaLayout,
        hda_bdf: Option<(PciBdf, HdaDmaLayout)>,
        use_3_level_agaw: bool,
    ) {
        self.clear_in_place();

        let ctx_nic_phys = storage_phys + 4096;
        let ctx_hda_phys = storage_phys + 4096 * 2;
        let l4_phys = storage_phys + 4096 * 3;
        let l3_phys = storage_phys + 4096 * 4;
        let l2_phys = storage_phys + 4096 * 5;
        let l1_0_phys = storage_phys + 4096 * 6;
        let l1_1_phys = storage_phys + 4096 * 7;
        let l1_2_phys = storage_phys + 4096 * 8;

        let (slpt_root_phys, aw_bits) = if use_3_level_agaw {
            (l3_phys, 0b001u64)
        } else {
            (l4_phys, 0b010u64)
        };

        // Bind NIC bus -> context_nic_bus
        let nic_root_lo = usize::from(nic_bdf.bus) * 2;
        if let Some(e) = self.root_table.entries.get_mut(nic_root_lo) {
            *e = (ctx_nic_phys & !0xfff) | 0x1;
        }
        let nic_ctx_lo = usize::from(nic_bdf.devfn()) * 2;
        if let Some(lo) = self.context_nic_bus.entries.get_mut(nic_ctx_lo) {
            *lo = (slpt_root_phys & !0xfff) | 0x1;
        }
        if let Some(hi) = self.context_nic_bus.entries.get_mut(nic_ctx_lo + 1) {
            *hi = (1u64 << 8) | aw_bits;
        }

        // Bind optional HDA BDF (sharing `context_nic_bus` if on the same PCI bus, else `context_hda_bus`).
        if let Some((hbdf, _)) = hda_bdf {
            let hda_ctx_lo = usize::from(hbdf.devfn()) * 2;
            if hbdf.bus == nic_bdf.bus {
                if let Some(lo) = self.context_nic_bus.entries.get_mut(hda_ctx_lo) {
                    *lo = (slpt_root_phys & !0xfff) | 0x1;
                }
                if let Some(hi) = self.context_nic_bus.entries.get_mut(hda_ctx_lo + 1) {
                    *hi = (1u64 << 8) | aw_bits;
                }
            } else {
                let hda_root_lo = usize::from(hbdf.bus) * 2;
                if let Some(e) = self.root_table.entries.get_mut(hda_root_lo) {
                    *e = (ctx_hda_phys & !0xfff) | 0x1;
                }
                if let Some(lo) = self.context_hda_bus.entries.get_mut(hda_ctx_lo) {
                    *lo = (slpt_root_phys & !0xfff) | 0x1;
                }
                if let Some(hi) = self.context_hda_bus.entries.get_mut(hda_ctx_lo + 1) {
                    *hi = (1u64 << 8) | aw_bits;
                }
            }
        }

        let iova_base = nic_arena.iova_base;
        let l4_idx = ((iova_base >> 39) & 0x1ff) as usize;
        let l3_idx = ((iova_base >> 30) & 0x1ff) as usize;
        let l2_idx0 = ((iova_base >> 21) & 0x1ff) as usize; // 128 for 0x1000_0000

        if let Some(e) = self.slpt_l4.entries.get_mut(l4_idx) {
            *e = (l3_phys & !0xfff) | 0b11;
        }
        if let Some(e) = self.slpt_l3.entries.get_mut(l3_idx) {
            *e = (l2_phys & !0xfff) | 0b11;
        }
        if let Some(e) = self.slpt_l2.entries.get_mut(l2_idx0) {
            *e = (l1_0_phys & !0xfff) | 0b11;
        }
        if let Some(e) = self.slpt_l2.entries.get_mut(l2_idx0 + 1) {
            *e = (l1_1_phys & !0xfff) | 0b11;
        }

        // Populate NIC pages (`0x1000_0000 .. 0x1010_2000`).
        for page_idx in 0..ARENA_MAPPED_PAGES {
            let (phys, iova, perm) = nic_arena.page_mapping(page_idx);
            let perm_bits = vtd_perm_bits(perm);
            if perm_bits != 0 {
                let l2_slot = (((iova >> 21) & 0x1ff) as usize).saturating_sub(l2_idx0);
                let l1_idx = ((iova >> 12) & 0x1ff) as usize;
                if let Some(tbl) = self.slpt_l1.get_mut(l2_slot) {
                    if let Some(pte) = tbl.entries.get_mut(l1_idx) {
                        *pte = (phys & !0xfff) | perm_bits;
                    }
                }
            }
        }

        // Populate HDA pages (`0x1020_0000 .. 0x1020_3000`, L2 index 130 -> `slpt_l1[2]`).
        if let Some((_, hda_dma)) = hda_bdf {
            let hda_l2_idx = ((HDA_IOVA_BASE >> 21) & 0x1ff) as usize;
            if let Some(e) = self.slpt_l2.entries.get_mut(hda_l2_idx) {
                *e = (l1_2_phys & !0xfff) | 0b11;
            }
            for page_idx in 0..HDA_DMA_PAGES {
                let (phys, iova, perm) = hda_dma.page_mapping(page_idx);
                let perm_bits = vtd_perm_bits(perm);
                if perm_bits != 0 {
                    let l1_idx = ((iova >> 12) & 0x1ff) as usize;
                    if let Some(pte) = self.slpt_l1[2].entries.get_mut(l1_idx) {
                        *pte = (phys & !0xfff) | perm_bits;
                    }
                }
            }
        }
    }

    pub fn simulate_walk(
        &self,
        storage_phys: u64,
        bdf: PciBdf,
        iova: u64,
        is_write: bool,
    ) -> Option<u64> {
        let root_lo = *self.root_table.entries.get(usize::from(bdf.bus) * 2)?;
        if (root_lo & 1) == 0 {
            return None;
        }
        let ctx_tbl = if (root_lo & !0xfff) == storage_phys + 4096 {
            &self.context_nic_bus
        } else if (root_lo & !0xfff) == storage_phys + 4096 * 2 {
            &self.context_hda_bus
        } else {
            return None;
        };
        let ctx_lo = *ctx_tbl.entries.get(usize::from(bdf.devfn()) * 2)?;
        let ctx_hi = *ctx_tbl.entries.get(usize::from(bdf.devfn()) * 2 + 1)?;
        if (ctx_lo & 1) == 0 {
            return None;
        }
        if (ctx_hi & 0x7) == 0b010 {
            let l4e = *self.slpt_l4.entries.get(((iova >> 39) & 0x1ff) as usize)?;
            if (l4e & 1) == 0 || (is_write && (l4e & 2) == 0) {
                return None;
            }
        }
        let l3e = *self.slpt_l3.entries.get(((iova >> 30) & 0x1ff) as usize)?;
        if (l3e & 1) == 0 || (is_write && (l3e & 2) == 0) {
            return None;
        }
        let l2e = *self.slpt_l2.entries.get(((iova >> 21) & 0x1ff) as usize)?;
        if (l2e & 1) == 0 || (is_write && (l2e & 2) == 0) {
            return None;
        }
        let l1_slot = if (l2e & !0xfff) == storage_phys + 4096 * 6 {
            0
        } else if (l2e & !0xfff) == storage_phys + 4096 * 7 {
            1
        } else if (l2e & !0xfff) == storage_phys + 4096 * 8 {
            2
        } else {
            return None;
        };
        let pte = *self.slpt_l1[l1_slot]
            .entries
            .get(((iova >> 12) & 0x1ff) as usize)?;
        if (pte & 1) == 0 || (is_write && (pte & 2) == 0) {
            return None;
        }
        Some((pte & !0xfff) | (iova & 0xfff))
    }
}

/// 256-bus AMD-Vi Device Table + 4-level I/O page tables supporting both `nic_bdf`
/// and optional `hda_bdf` in Domain `1`, while assigning `blocked_root` (`Mode=4`,
/// all-zero PTEs) to every other BDF on the motherboard.
#[repr(C, align(4096))]
#[derive(Debug)]
pub struct DualAmdViTableStorage<const DEV_PAGES: usize = 512> {
    pub dev_table: [PageTablePage; DEV_PAGES],
    pub blocked_root: PageTablePage,
    pub io_l4: PageTablePage,
    pub io_l3: PageTablePage,
    pub io_l2: PageTablePage,
    pub io_l1: [PageTablePage; 3],
    pub cmd_buf: PageTablePage,
    pub evt_buf: PageTablePage,
}

impl<const DEV_PAGES: usize> DualAmdViTableStorage<DEV_PAGES> {
    #[inline]
    pub const fn cmd_buf_phys(storage_phys: u64) -> u64 {
        storage_phys + ((DEV_PAGES + 7) as u64) * 4096
    }

    #[inline]
    pub const fn evt_buf_phys(storage_phys: u64) -> u64 {
        storage_phys + ((DEV_PAGES + 8) as u64) * 4096
    }

    pub fn clear_in_place(&mut self) {
        for tbl in &mut self.dev_table {
            tbl.clear_in_place();
        }
        self.blocked_root.clear_in_place();
        self.io_l4.clear_in_place();
        self.io_l3.clear_in_place();
        self.io_l2.clear_in_place();
        for tbl in &mut self.io_l1 {
            tbl.clear_in_place();
        }
        self.cmd_buf.clear_in_place();
        self.evt_buf.clear_in_place();
    }

    pub fn populate(
        &mut self,
        storage_phys: u64,
        nic_bdf: PciBdf,
        nic_arena: BounceArenaLayout,
        hda_bdf: Option<(PciBdf, HdaDmaLayout)>,
    ) -> bool {
        if DEV_PAGES == 0 || DEV_PAGES > 512 {
            return false;
        }
        let max_bdfs = DEV_PAGES * 128;
        let nic_id = usize::from(nic_bdf.source_id());
        if nic_id >= max_bdfs {
            return false;
        }
        if let Some((hbdf, _)) = hda_bdf {
            if usize::from(hbdf.source_id()) >= max_bdfs {
                return false;
            }
        }
        self.clear_in_place();

        let blocked_phys = storage_phys + (DEV_PAGES as u64) * 4096;
        let l4_phys = storage_phys + ((DEV_PAGES + 1) as u64) * 4096;
        let l3_phys = storage_phys + ((DEV_PAGES + 2) as u64) * 4096;
        let l2_phys = storage_phys + ((DEV_PAGES + 3) as u64) * 4096;
        let l1_0_phys = storage_phys + ((DEV_PAGES + 4) as u64) * 4096;
        let l1_1_phys = storage_phys + ((DEV_PAGES + 5) as u64) * 4096;
        let l1_2_phys = storage_phys + ((DEV_PAGES + 6) as u64) * 4096;

        // AMD-Vi DTE bits: V=1 (bit 0), TV=1 (bit 1), Mode=4 (4-level, bits 11:9 = 0b100),
        // PageTableRoot[51:12], IR=1 (bit 61), IW=1 (bit 62); DTE[1] bits 15:0 = DomainID.
        let blocked_dte0 = 0b11u64 | (4u64 << 9) | (blocked_phys & !0xfff) | (0b11u64 << 61);
        let active_dte0 = 0b11u64 | (4u64 << 9) | (l4_phys & !0xfff) | (0b11u64 << 61);

        for id in 0..max_bdfs {
            let page = id / 128;
            let base = (id % 128) * 4;
            let is_active = id == nic_id
                || match hda_bdf {
                    Some((hbdf, _)) => id == usize::from(hbdf.source_id()),
                    None => false,
                };
            self.dev_table[page].entries[base] = if is_active { active_dte0 } else { blocked_dte0 };
            self.dev_table[page].entries[base + 1] = if is_active { 1u64 } else { 2u64 };
        }

        let dir_flags = 1u64 | (0b11u64 << 61); // P=1, IR=1, IW=1
        let iova_base = nic_arena.iova_base;
        let l4_idx = ((iova_base >> 39) & 0x1ff) as usize;
        let l3_idx = ((iova_base >> 30) & 0x1ff) as usize;
        let l2_idx0 = ((iova_base >> 21) & 0x1ff) as usize;

        self.io_l4.entries[l4_idx] = (l3_phys & !0xfff) | (3u64 << 9) | dir_flags;
        self.io_l3.entries[l3_idx] = (l2_phys & !0xfff) | (2u64 << 9) | dir_flags;
        self.io_l2.entries[l2_idx0] = (l1_0_phys & !0xfff) | (1u64 << 9) | dir_flags;
        self.io_l2.entries[l2_idx0 + 1] = (l1_1_phys & !0xfff) | (1u64 << 9) | dir_flags;

        for page_idx in 0..ARENA_MAPPED_PAGES {
            let (phys, iova, perm) = nic_arena.page_mapping(page_idx);
            let pte_flags = amdvi_perm_bits(perm);
            if pte_flags != 0 {
                let l2_slot = (((iova >> 21) & 0x1ff) as usize).saturating_sub(l2_idx0);
                let l1_idx = ((iova >> 12) & 0x1ff) as usize;
                self.io_l1[l2_slot].entries[l1_idx] = (phys & !0xfff) | pte_flags;
            }
        }

        if let Some((_, hda_dma)) = hda_bdf {
            let hda_l2_idx = ((HDA_IOVA_BASE >> 21) & 0x1ff) as usize;
            self.io_l2.entries[hda_l2_idx] = (l1_2_phys & !0xfff) | (1u64 << 9) | dir_flags;
            for page_idx in 0..HDA_DMA_PAGES {
                let (phys, iova, perm) = hda_dma.page_mapping(page_idx);
                let pte_flags = amdvi_perm_bits(perm);
                if pte_flags != 0 {
                    let l1_idx = ((iova >> 12) & 0x1ff) as usize;
                    self.io_l1[2].entries[l1_idx] = (phys & !0xfff) | pte_flags;
                }
            }
        }

        true
    }
}

#[inline]
const fn vtd_perm_bits(perm: DmaPerm) -> u64 {
    match perm {
        DmaPerm::None => 0,
        DmaPerm::ReadOnly => 0b01,
        DmaPerm::ReadWrite => 0b11,
    }
}

#[inline]
const fn amdvi_perm_bits(perm: DmaPerm) -> u64 {
    match perm {
        DmaPerm::None => 0,
        DmaPerm::ReadOnly => 1u64 | (1u64 << 61), // P=1, NextLevel=0, IR=1, IW=0
        DmaPerm::ReadWrite => 1u64 | (0b11u64 << 61), // P=1, NextLevel=0, IR=1, IW=1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use rnet_efi::dma::FAULT_PROBE_IOVA;

    #[test]
    fn dual_vtd_isolates_cross_bus_nic_and_readonly_hda_pcm() {
        let mut storage = Box::new(DualVtDTableStorage {
            root_table: PageTablePage::zeroed(),
            context_nic_bus: PageTablePage::zeroed(),
            context_hda_bus: PageTablePage::zeroed(),
            slpt_l4: PageTablePage::zeroed(),
            slpt_l3: PageTablePage::zeroed(),
            slpt_l2: PageTablePage::zeroed(),
            slpt_l1: [
                PageTablePage::zeroed(),
                PageTablePage::zeroed(),
                PageTablePage::zeroed(),
            ],
        });
        let storage_phys = 0x8000_0000u64;
        let nic_bdf = PciBdf::new(0, 3, 0, 0); // discrete PCIe NIC on bus 3
        let hda_bdf = PciBdf::new(0, 0, 31, 3); // PCH HDA on bus 0 (00:1f.3)
        let nic_arena = BounceArenaLayout::new(0x5000_0000).unwrap();
        let hda_dma = HdaDmaLayout::new_iommu(0x6000_0000).unwrap();

        storage.populate(
            storage_phys,
            nic_bdf,
            nic_arena,
            Some((hda_bdf, hda_dma)),
            false,
        );

        // NIC RX ring (ReadWrite) succeeds; NIC TX slot write is blocked!
        assert_eq!(
            storage.simulate_walk(storage_phys, nic_bdf, nic_arena.rx_ring_iova(), true),
            Some(nic_arena.rx_ring_phys())
        );
        assert_eq!(
            storage.simulate_walk(
                storage_phys,
                nic_bdf,
                nic_arena.tx_slot_iova(0).unwrap(),
                true
            ),
            None
        );

        // HDA CORB/RIRB (Page 0) allows write (RIRB DMA response), whereas BDL & PCM ring block DMA writes!
        assert_eq!(
            storage.simulate_walk(storage_phys, hda_bdf, hda_dma.rirb_dma(), true),
            Some(hda_dma.rirb_phys())
        );
        assert_eq!(
            storage.simulate_walk(storage_phys, hda_bdf, hda_dma.pcm_ring_dma(), false),
            Some(hda_dma.pcm_ring_phys())
        );
        assert_eq!(
            storage.simulate_walk(storage_phys, hda_bdf, hda_dma.pcm_ring_dma(), true),
            None,
            "HDA controller must be blocked from DMA-writing to PCM output memory"
        );
        assert_eq!(
            storage.simulate_walk(storage_phys, hda_bdf, FAULT_PROBE_IOVA, false),
            None
        );
    }
}
