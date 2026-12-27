// SPDX-License-Identifier: BSD-3-Clause
//! Minimal clean-room PCIe Intel High Definition Audio (`0403`, Rev 1.0a)
//! 48 kHz 16-bit stereo cyclic `BDL` output driver, `CORB`/`RIRB` codec AFG
//! walker, `24.000 MHz` `WALCLK` monotonic clock, and `LPIB`-paced 64-frame
//! quantum scheduler.
//!
//! Designed for both QEMU (`-device intel-hda -device hda-output`) and real
//! Intel PCH / AMD Azalia PCIe controllers (`BAR0` MMIO).

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

use rnet_efi::acpi::{McfgRegion, PciBdf};
use rnet_efi::dma::{AuxDmaRegion, DmaPerm, AUX_DMA_IOVA_BASE, PAGE_SIZE};

pub const PCI_CLASS_MULTIMEDIA: u8 = 0x04;
pub const PCI_SUBCLASS_HDA: u8 = 0x03;

pub const HDA_SAMPLE_RATE: u32 = 48_000;
pub const HDA_WALCLK_HZ: u64 = 24_000_000;
pub const HDA_WALCLK_PER_US: u64 = 24;

/// Matches Leviathan's native 64-sample synthesis block (`1.333 ms` at 48 kHz).
pub const HDA_QUANTUM_FRAMES: usize = 64;
/// 16-bit signed stereo (`2 channels × 2 bytes = 4 bytes` per frame).
pub const HDA_FRAME_BYTES: usize = 4;
/// `64 × 4 = 256` bytes per BDL segment — an exact multiple of the Intel HDA
/// mandatory 128-byte BDL buffer alignment!
pub const HDA_PERIOD_BYTES: usize = HDA_QUANTUM_FRAMES * HDA_FRAME_BYTES;
/// `16 × 256 B = 4,096 B` (1 physical 4 KiB page = `1,024` frames = `21.33 ms`).
pub const HDA_PERIOD_COUNT: usize = 16;
pub const HDA_RING_BYTES: usize = HDA_PERIOD_COUNT * HDA_PERIOD_BYTES;

/// HDA Stream Format `0x0011`: PCM, 48 kHz base (`BASE=0`), `×1` (`MULT=0`),
/// `÷1` (`DIV=0`), 16-bit samples (`BITS=0b001 << 4`), 2 channels (`CHAN=1`).
pub const HDA_FMT_48K_16BIT_STEREO: u16 = 0x0011;
/// Non-zero Output Stream Tag (`1..=15`) binding the controller SD to the DAC.
pub const HDA_OUTPUT_STREAM_TAG: u8 = 1;

/// Intel HDA `SET_PIN_WIDGET_CONTROL` (`0x707`) payload asserting both
/// `OUT_EN` (`0x40`) and `HP_EN` (`0x80` low-impedance headphone / laptop
/// speaker buffer drive). Codecs without an HP buffer on a line-out pin
/// ignore bit 7 per HDA Rev 1.0a §7.3.3.13, while Realtek/Conexant/Cirrus
/// laptop codecs that gate headphone or class-D speaker buffers on `HP_EN`
/// without setting `PIN_CAP[3]` unmute reliably.
pub const HDA_PIN_CTL_OUT_HP: u8 = 0xc0;

/// Computes the `SET_PIN_WIDGET_CONTROL` (`0x707`) byte for a Pin Complex
/// given its `PIN_CAP` (`0xF00_0C`) parameter word, returning `Some(0xC0)`
/// for every output-capable pin (`PIN_CAP[4] != 0`) and `None` otherwise.
#[inline]
pub const fn output_pin_widget_control(pin_cap: u32) -> Option<u8> {
    if (pin_cap & 0x0010) != 0 {
        Some(HDA_PIN_CTL_OUT_HP)
    } else {
        None
    }
}

/// Audio DMA lives outside all four NIC windows.
pub const HDA_IOVA_BASE: u64 = AUX_DMA_IOVA_BASE;
/// Page 0: `CORB` (`0x000..0x400`) + `RIRB` (`0x800..0x1000`) (`ReadWrite`).
/// Page 1: `BDL` (`16 × 16 B = 256 B`, `ReadOnly`!).
/// Page 2: Cyclic 48 kHz stereo PCM ring (`4,096 B`, `ReadOnly`!).
pub const HDA_DMA_PAGES: usize = 3;

const REG_GCAP: usize = 0x00;
const REG_GCTL: usize = 0x08;
const REG_STATESTS: usize = 0x0e;
const REG_INTCTL: usize = 0x20;
const REG_WALCLK: usize = 0x30;
const REG_CORBLBASE: usize = 0x40;
const REG_CORBUBASE: usize = 0x44;
const REG_CORBWP: usize = 0x48;
const REG_CORBRP: usize = 0x4a;
const REG_CORBCTL: usize = 0x4c;
const REG_CORBSTS: usize = 0x4d;
const REG_CORBSIZE: usize = 0x4e;
const REG_RIRBLBASE: usize = 0x50;
const REG_RIRBUBASE: usize = 0x54;
const REG_RIRBWP: usize = 0x58;
const REG_RINTCNT: usize = 0x5a;
const REG_RIRBCTL: usize = 0x5c;
const REG_RIRBSTS: usize = 0x5d;
const REG_RIRBSIZE: usize = 0x5e;
const REG_DPLBASE: usize = 0x70;
const REG_DPUBASE: usize = 0x74;

const SD_CTL_BYTE0: usize = 0x00;
const SD_CTL_BYTE2: usize = 0x02;
const SD_STS: usize = 0x03;
const SD_LPIB: usize = 0x04;
const SD_CBL: usize = 0x08;
const SD_LVI: usize = 0x0c;
const SD_FMT: usize = 0x12;
const SD_BDPL: usize = 0x18;
const SD_BDPU: usize = 0x1c;

/// 16-byte Intel HDA Buffer Descriptor List (`BDL`) entry (Rev 1.0a §3.6.3).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BdlEntry {
    pub addr: u64,
    pub length_bytes: u32,
    pub flags: u32,
}

const _: [(); 16] = [(); core::mem::size_of::<BdlEntry>()];

/// Physical and DMA/IOVA layout of the 3-page (`12 KiB`) Intel HDA DMA region.
///
/// When an IOMMU is active (`hardware` feature), `dma_base` is [`HDA_IOVA_BASE`];
/// in rootless QEMU TCG without a vIOMMU (`snp-qemu` feature), `dma_base == phys_base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaDmaLayout {
    pub phys_base: u64,
    pub dma_base: u64,
}

impl HdaDmaLayout {
    pub const fn new_iommu(phys_base: u64) -> Option<Self> {
        Self::with_dma_base(phys_base, HDA_IOVA_BASE)
    }

    pub const fn new_identity(phys_base: u64) -> Option<Self> {
        Self::with_dma_base(phys_base, phys_base)
    }

    pub const fn with_dma_base(phys_base: u64, dma_base: u64) -> Option<Self> {
        if phys_base == 0 || (phys_base & 0xfff) != 0 || dma_base == 0 || (dma_base & 0xfff) != 0 {
            return None;
        }
        Some(Self {
            phys_base,
            dma_base,
        })
    }

    pub const fn as_aux_dma_region(&self) -> Option<AuxDmaRegion> {
        AuxDmaRegion::new(self.phys_base, self.dma_base, HDA_DMA_PAGES, 1)
    }

    /// Per-page IOMMU permission policy:
    /// - Page 0 (`CORB` + `RIRB`): `ReadWrite` (controller writes 64-bit RIRB responses).
    /// - Page 1 (`BDL`): `ReadOnly` (controller only reads descriptor list).
    /// - Page 2 (`PCM` output ring): `ReadOnly` (controller only reads outbound audio!).
    #[inline]
    pub const fn page_mapping(&self, page_idx: usize) -> (u64, u64, DmaPerm) {
        let off = (page_idx as u64) * (PAGE_SIZE as u64);
        let perm = match page_idx {
            0 => DmaPerm::ReadWrite,
            1 | 2 => DmaPerm::ReadOnly,
            _ => DmaPerm::None,
        };
        (self.phys_base + off, self.dma_base + off, perm)
    }

    #[inline]
    pub const fn corb_phys(&self) -> u64 {
        self.phys_base
    }

    #[inline]
    pub const fn corb_dma(&self) -> u64 {
        self.dma_base
    }

    #[inline]
    pub const fn rirb_phys(&self) -> u64 {
        self.phys_base + 0x800
    }

    #[inline]
    pub const fn rirb_dma(&self) -> u64 {
        self.dma_base + 0x800
    }

    #[inline]
    pub const fn bdl_phys(&self) -> u64 {
        self.phys_base + 0x1000
    }

    #[inline]
    pub const fn bdl_dma(&self) -> u64 {
        self.dma_base + 0x1000
    }

    #[inline]
    pub const fn pcm_ring_phys(&self) -> u64 {
        self.phys_base + 0x2000
    }

    #[inline]
    pub const fn pcm_ring_dma(&self) -> u64 {
        self.dma_base + 0x2000
    }

    #[inline]
    pub const fn period_phys(&self, period_idx: usize) -> Option<u64> {
        if period_idx >= HDA_PERIOD_COUNT {
            return None;
        }
        Some(self.pcm_ring_phys() + (period_idx as u64) * (HDA_PERIOD_BYTES as u64))
    }

    #[inline]
    pub const fn period_dma(&self, period_idx: usize) -> Option<u64> {
        if period_idx >= HDA_PERIOD_COUNT {
            return None;
        }
        Some(self.pcm_ring_dma() + (period_idx as u64) * (HDA_PERIOD_BYTES as u64))
    }
}

/// Encodes a standard 32-bit Intel HDA Codec Command Verb (`[31:28]=CAD`,
/// `[27:20]=NID`, `[19:0]=Verb+Payload`).
#[inline]
pub const fn encode_verb(cad: u8, nid: u8, verb_payload_20: u32) -> u32 {
    (((cad & 0x0f) as u32) << 28) | ((nid as u32) << 20) | (verb_payload_20 & 0x000f_ffff)
}

/// NaN-safe, deterministic clamp + quantization of normalized stereo `f32`
/// (`[-1.0, 1.0]`) to signed 16-bit little-endian PCM (`[-32767, 32767]`).
#[inline]
pub fn quantize_stereo_i16(left: f32, right: f32) -> [i16; 2] {
    #[inline]
    fn one(sample: f32) -> i16 {
        if !sample.is_finite() {
            return 0;
        }
        let clamped = sample.clamp(-1.0_f32, 1.0_f32);
        let scaled = clamped * 32_767.0_f32;
        if scaled >= 0.0_f32 {
            (scaled + 0.5_f32) as i16
        } else {
            (scaled - 0.5_f32) as i16
        }
    }
    [one(left), one(right)]
}

/// Pure sans-I/O `LPIB` cyclic buffer scheduler tracking which 64-frame periods
/// hardware has consumed and detecting ring underruns (`xruns`).
#[derive(Clone, Copy, Debug)]
pub struct LpibScheduler {
    hw_period: usize,
    write_cursor: u64,
    consumed_cursor: u64,
    xruns: u32,
}

impl Default for LpibScheduler {
    fn default() -> Self {
        Self::new_prefilled()
    }
}

impl LpibScheduler {
    /// Initializes assuming all `HDA_PERIOD_COUNT` (`16`) periods were pre-filled
    /// before `SDnCTL.RUN` was asserted (`write_cursor = 16`, `consumed_cursor = 0`).
    pub const fn new_prefilled() -> Self {
        Self {
            hw_period: 0,
            write_cursor: HDA_PERIOD_COUNT as u64,
            consumed_cursor: 0,
            xruns: 0,
        }
    }

    #[inline]
    pub const fn xruns(&self) -> u32 {
        self.xruns
    }

    #[inline]
    pub const fn next_write_period(&self) -> usize {
        (self.write_cursor as usize) & (HDA_PERIOD_COUNT - 1)
    }

    /// Observes the live `SDnLPIB` byte offset (`0 .. HDA_RING_BYTES`), advances
    /// `consumed_cursor`, detects full-ring underruns if the caller stalled past
    /// all queued periods, and returns how many 64-frame periods should be
    /// synthesized right now to refill the cyclic ring.
    pub fn observe_lpib(&mut self, lpib_bytes: u32, elapsed_periods_est: u64) -> usize {
        let clamped = (lpib_bytes as usize) % HDA_RING_BYTES;
        let cur_hw = clamped / HDA_PERIOD_BYTES;
        let step = if cur_hw >= self.hw_period {
            cur_hw - self.hw_period
        } else {
            HDA_PERIOD_COUNT - self.hw_period + cur_hw
        };
        self.hw_period = cur_hw;

        // Detect multi-wrap underrun if hardware WALCLK indicates more than a full ring elapsed.
        let wraps = if elapsed_periods_est >= HDA_PERIOD_COUNT as u64 {
            elapsed_periods_est / (HDA_PERIOD_COUNT as u64)
        } else {
            0
        };
        let total_advance = (step as u64) + wraps * (HDA_PERIOD_COUNT as u64);
        self.consumed_cursor = self.consumed_cursor.saturating_add(total_advance);

        let target_write = self.consumed_cursor + (HDA_PERIOD_COUNT as u64);
        if self.consumed_cursor > self.write_cursor {
            self.xruns = self.xruns.saturating_add(1);
            // Resynchronize write cursor so we refill cleanly ahead of LPIB.
            self.write_cursor = self.consumed_cursor;
        }
        target_write.saturating_sub(self.write_cursor) as usize
    }

    /// Records that one 64-frame period was written at [`Self::next_write_period`].
    #[inline]
    pub fn commit_one_period(&mut self) {
        self.write_cursor = self.write_cursor.saturating_add(1);
    }
}

/// Monotonic 64-bit accumulator wrapping Intel HDA's 32-bit `24.000 MHz` `WALCLK`.
#[derive(Clone, Copy, Debug)]
pub struct WalclkClock {
    last_raw: u32,
    total_ticks: u64,
    last_poll_ticks: u64,
}

impl WalclkClock {
    pub const fn new(initial_walclk: u32) -> Self {
        Self {
            last_raw: initial_walclk,
            total_ticks: 0,
            last_poll_ticks: 0,
        }
    }

    fn peek_us(&self, raw: u32) -> u64 {
        // Read time without consuming the next DMA poll's elapsed interval.
        let delta = raw.wrapping_sub(self.last_raw) as u64;
        self.total_ticks.saturating_add(delta) / HDA_WALCLK_PER_US
    }

    /// Advances the clock from a fresh 32-bit `WALCLK` read and returns
    /// `(now_us, delta_ticks_since_last_sample)`.
    pub fn sample(&mut self, raw_walclk: u32) -> (u64, u64) {
        let delta = raw_walclk.wrapping_sub(self.last_raw) as u64;
        self.last_raw = raw_walclk;
        self.total_ticks = self.total_ticks.saturating_add(delta);
        let since_poll = self.total_ticks.saturating_sub(self.last_poll_ticks);
        self.last_poll_ticks = self.total_ticks;
        (self.total_ticks / HDA_WALCLK_PER_US, since_poll)
    }

    #[inline]
    pub const fn now_us(&self) -> u64 {
        self.total_ticks / HDA_WALCLK_PER_US
    }

    #[inline]
    pub const fn now_ms(&self) -> u64 {
        self.total_ticks / (HDA_WALCLK_PER_US * 1_000)
    }
}

/// Discovered PCIe Intel HDA (`0403`) endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveredHda {
    pub bdf: PciBdf,
    pub vendor_id: u16,
    pub device_id: u16,
    pub bar0_phys: u64,
    pub ecam_fn_phys: u64,
}

impl DiscoveredHda {
    /// Clears Bus Master (`bit 2`) while keeping Memory Space (`bit 1`) and
    /// Interrupt Disable (`bit 10`) active prior to IOMMU activation.
    ///
    /// # Safety
    /// `self.ecam_fn_phys` must point to an identity-mapped PCIe ECAM header.
    pub unsafe fn disable_bus_master_enable_mmio(&self) {
        let cmd_ptr = (self.ecam_fn_phys + 0x04) as *mut u16;
        // SAFETY: Validated ECAM function header pointer.
        let cmd = unsafe { read_volatile(cmd_ptr) };
        let next = (cmd & !(1 << 2)) | (1 << 1) | (1 << 10);
        // SAFETY: Volatile store to PCI Command register.
        unsafe { write_volatile(cmd_ptr, next) };
    }

    /// Enables Bus Master (`bit 2`), Memory Space (`bit 1`), and Interrupt
    /// Disable (`bit 10`).
    ///
    /// # Safety
    /// Must be called only after IOMMU translation for `self.bdf` is active (or
    /// in un-isolated QEMU TCG mode).
    pub unsafe fn enable_bus_master(&self) {
        let cmd_ptr = (self.ecam_fn_phys + 0x04) as *mut u16;
        // SAFETY: Validated ECAM function header pointer.
        let cmd = unsafe { read_volatile(cmd_ptr) };
        // SAFETY: Volatile store to PCI Command register.
        unsafe { write_volatile(cmd_ptr, cmd | (1 << 2) | (1 << 1) | (1 << 10)) };
    }
}

/// Scans `mcfg` across `[start_bus..=end_bus]` for the first Type-0 PCIe
/// Multimedia HD Audio (`class = 0x04, subclass = 0x03`) controller.
///
/// # Safety
/// `mcfg.ecam_base_phys` must point to the identity-mapped PCIe ECAM window.
pub unsafe fn scan_ecam_for_hda(mcfg: McfgRegion) -> Option<DiscoveredHda> {
    for bus in mcfg.start_bus..=mcfg.end_bus {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let bdf = PciBdf::new(mcfg.segment, bus, dev, func);
                let fn_phys = match mcfg.config_phys(bdf) {
                    Some(p) => p,
                    None => continue,
                };
                // SAFETY: Reading Vendor/Device ID at offset 0x00 of ECAM window.
                let id_dword = unsafe { read_volatile(fn_phys as *const u32) };
                let vendor = (id_dword & 0xffff) as u16;
                if vendor == 0xffff || vendor == 0x0000 {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                let device = (id_dword >> 16) as u16;
                // SAFETY: Reading Header Type at offset 0x0E and Class at 0x08.
                let hdr_type = unsafe { read_volatile((fn_phys + 0x0e) as *const u8) };
                let class_dword = unsafe { read_volatile((fn_phys + 0x08) as *const u32) };
                let base_class = (class_dword >> 24) as u8;
                let sub_class = ((class_dword >> 16) & 0xff) as u8;

                if (hdr_type & 0x7f) == 0x00
                    && base_class == PCI_CLASS_MULTIMEDIA
                    && sub_class == PCI_SUBCLASS_HDA
                {
                    // SAFETY: Reading BAR0 (and BAR1 if 64-bit) of Type-0 header.
                    let bar0_lo = unsafe { read_volatile((fn_phys + 0x10) as *const u32) };
                    if (bar0_lo & 0x1) == 0 {
                        let is_64 = ((bar0_lo >> 1) & 0x3) == 0x2;
                        let bar0_hi = if is_64 {
                            unsafe { read_volatile((fn_phys + 0x14) as *const u32) as u64 }
                        } else {
                            0u64
                        };
                        let bar0_phys = (bar0_hi << 32) | ((bar0_lo & 0xffff_fff0) as u64);
                        if bar0_phys != 0 {
                            return Some(DiscoveredHda {
                                bdf,
                                vendor_id: vendor,
                                device_id: device,
                                bar0_phys,
                                ecam_fn_phys: fn_phys,
                            });
                        }
                    }
                }
                if func == 0 && (hdr_type & 0x80) == 0 {
                    break;
                }
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdaError {
    NoOutputStreams,
    ResetTimeout,
    NoCodecPresent,
    CorbRirbTimeout,
    NoDacFound,
}

/// Active polled Intel HDA 48 kHz 16-bit stereo output controller.
#[derive(Debug)]
pub struct HdaController {
    bar0: usize,
    out_sd_base: usize,
    dma: HdaDmaLayout,
    corb_entries: u16,
    rirb_entries: u16,
    corb_wp: u16,
    rirb_rp: u16,
    scheduler: LpibScheduler,
    clock: WalclkClock,
    codec_cad: u8,
    dac_count: u8,
    pin_count: u8,
}

impl HdaController {
    #[inline]
    unsafe fn r8(&self, off: usize) -> u8 {
        // SAFETY: Caller ensures `self.bar0 + off` lies within mapped 16 KiB HDA BAR0.
        unsafe { read_volatile((self.bar0 + off) as *const u8) }
    }

    #[inline]
    unsafe fn w8(&self, off: usize, val: u8) {
        // SAFETY: Caller ensures `self.bar0 + off` lies within mapped 16 KiB HDA BAR0.
        unsafe { write_volatile((self.bar0 + off) as *mut u8, val) };
    }

    #[inline]
    unsafe fn r16(&self, off: usize) -> u16 {
        // SAFETY: Caller ensures `self.bar0 + off` lies within mapped 16 KiB HDA BAR0.
        unsafe { read_volatile((self.bar0 + off) as *const u16) }
    }

    #[inline]
    unsafe fn w16(&self, off: usize, val: u16) {
        // SAFETY: Caller ensures `self.bar0 + off` lies within mapped 16 KiB HDA BAR0.
        unsafe { write_volatile((self.bar0 + off) as *mut u16, val) };
    }

    #[inline]
    unsafe fn r32(&self, off: usize) -> u32 {
        // SAFETY: Caller ensures `self.bar0 + off` lies within mapped 16 KiB HDA BAR0.
        unsafe { read_volatile((self.bar0 + off) as *const u32) }
    }

    #[inline]
    unsafe fn w32(&self, off: usize, val: u32) {
        // SAFETY: Caller ensures `self.bar0 + off` lies within mapped 16 KiB HDA BAR0.
        unsafe { write_volatile((self.bar0 + off) as *mut u32, val) };
    }

    /// Resets the HDA link, enumerates the first AFG codec over `CORB`/`RIRB`,
    /// configures all DAC + Pin widgets for `0.0 dB` 48 kHz 16-bit stereo on
    /// Stream Tag `1`, pre-zeros the 16-period cyclic `BDL` ring, and starts
    /// Output Stream `0` (`0x80 + ISS * 0x20`).
    ///
    /// # Safety
    /// `bar0` must point to the mapped 16 KiB HDA MMIO BAR with PCI Bus Master
    /// enabled, and `dma` must point to `HDA_DMA_PAGES` (`3`) exclusively-owned
    /// 4 KiB physical pages mapped at `dma.dma_base`.
    pub unsafe fn init(
        bar0: usize,
        dma: HdaDmaLayout,
        mut delay_us: impl FnMut(u64),
    ) -> Result<Self, HdaError> {
        // Zero all 3 DMA pages before touching hardware pointers.
        // SAFETY: Caller guarantees 3 contiguous 4 KiB physical pages at `dma.phys_base`.
        unsafe {
            core::ptr::write_bytes(dma.phys_base as *mut u8, 0, HDA_DMA_PAGES * PAGE_SIZE);
        }
        fence(Ordering::SeqCst);

        // SAFETY: Reading GCAP from valid BAR0.
        let gcap = unsafe { read_volatile((bar0 + REG_GCAP) as *const u16) };
        let iss = ((gcap >> 8) & 0x0f) as usize;
        let oss = ((gcap >> 12) & 0x0f) as usize;
        if oss == 0 {
            return Err(HdaError::NoOutputStreams);
        }
        let out_sd_base = 0x80 + iss * 0x20;

        let mut ctl = Self {
            bar0,
            out_sd_base,
            dma,
            corb_entries: 256,
            rirb_entries: 256,
            corb_wp: 0,
            rirb_rp: 0,
            scheduler: LpibScheduler::new_prefilled(),
            clock: WalclkClock::new(0),
            codec_cad: 0,
            dac_count: 0,
            pin_count: 0,
        };

        // 1. Controller Reset: drive GCTL.CRST low -> wait 0 -> drive high -> wait 1.
        // SAFETY: Valid BAR0 MMIO accesses.
        unsafe {
            ctl.w32(REG_INTCTL, 0);
            ctl.w8(REG_CORBCTL, 0);
            ctl.w8(REG_RIRBCTL, 0);
            ctl.w32(REG_DPLBASE, 0);
            ctl.w32(REG_DPUBASE, 0);

            let gctl = ctl.r32(REG_GCTL);
            ctl.w32(REG_GCTL, gctl & !1u32);
            let mut ok = false;
            for _ in 0..5_000 {
                if (ctl.r32(REG_GCTL) & 1) == 0 {
                    ok = true;
                    break;
                }
                delay_us(10);
            }
            if !ok {
                return Err(HdaError::ResetTimeout);
            }
            delay_us(200);
            ctl.w32(REG_GCTL, 1);
            ok = false;
            for _ in 0..5_000 {
                if (ctl.r32(REG_GCTL) & 1) != 0 {
                    ok = true;
                    break;
                }
                delay_us(10);
            }
            if !ok {
                return Err(HdaError::ResetTimeout);
            }
            // HDA Spec §4.3: wait >= 521 us after CRST=1 for codecs to assert STATESTS.
            delay_us(1_000);
        }

        // SAFETY: Reading STATESTS after link initialization delay.
        let statests = unsafe { ctl.r16(REG_STATESTS) } & 0x7fff;
        if statests == 0 {
            return Err(HdaError::NoCodecPresent);
        }

        // 2. Configure CORB & RIRB in Page 0.
        // SAFETY: Valid BAR0 CORB/RIRB registers and zeroed Page 0 DMA memory.
        unsafe {
            let (corb_sel, corb_n) = select_ring_size(ctl.r8(REG_CORBSIZE));
            let (rirb_sel, rirb_n) = select_ring_size(ctl.r8(REG_RIRBSIZE));
            ctl.corb_entries = corb_n;
            ctl.rirb_entries = rirb_n;

            ctl.w8(REG_CORBSIZE, corb_sel);
            ctl.w32(REG_CORBLBASE, ctl.dma.corb_dma() as u32);
            ctl.w32(REG_CORBUBASE, (ctl.dma.corb_dma() >> 32) as u32);
            ctl.w16(REG_CORBWP, 0);
            ctl.w16(REG_CORBRP, 1 << 15);
            delay_us(20);
            ctl.w16(REG_CORBRP, 0);
            for _ in 0..500 {
                if (ctl.r16(REG_CORBRP) & (1 << 15)) == 0 {
                    break;
                }
                delay_us(5);
            }
            ctl.w8(REG_CORBSTS, 0x01);

            ctl.w8(REG_RIRBSIZE, rirb_sel);
            ctl.w32(REG_RIRBLBASE, ctl.dma.rirb_dma() as u32);
            ctl.w32(REG_RIRBUBASE, (ctl.dma.rirb_dma() >> 32) as u32);
            ctl.w16(REG_RIRBWP, 1 << 15);
            ctl.w16(REG_RINTCNT, 1);
            ctl.w8(REG_RIRBSTS, 0x05);

            ctl.w8(REG_CORBCTL, 0x02);
            // Let each response raise RINTFL so the polled RIRBSTS ack
            // releases the next command in QEMU. INTCTL remains masked.
            ctl.w8(REG_RIRBCTL, 0x03);
            delay_us(50);
        }

        // 3. Walk codecs present in STATESTS until an Audio Function Group DAC is configured.
        let mut configured = false;
        for cad in 0..15u8 {
            if (statests & (1u16 << cad)) == 0 {
                continue;
            }
            // SAFETY: CORB/RIRB initialized and running.
            if unsafe { ctl.configure_codec_afg(cad, &mut delay_us) }.is_ok() {
                ctl.codec_cad = cad;
                configured = true;
                break;
            }
        }
        if !configured {
            return Err(HdaError::NoDacFound);
        }

        // 4. Populate 16-entry cyclic BDL in Page 1 pointing at Page 2 PCM segments.
        let bdl_ptr = ctl.dma.bdl_phys() as *mut BdlEntry;
        for idx in 0..HDA_PERIOD_COUNT {
            let seg_dma = ctl.dma.period_dma(idx).unwrap_or(ctl.dma.pcm_ring_dma());
            // SAFETY: `bdl_ptr` points to Page 1 (`4096 B` >= `16 * 16 B`).
            unsafe {
                write_volatile(
                    bdl_ptr.add(idx),
                    BdlEntry {
                        addr: seg_dma,
                        length_bytes: HDA_PERIOD_BYTES as u32,
                        flags: 0,
                    },
                );
            }
        }
        fence(Ordering::SeqCst);

        // 5. Reset Output Stream 0 (`out_sd_base`), program CBL/LVI/FMT/BDPL/BDPU, and start DMA.
        // SAFETY: `out_sd_base` validated from `GCAP` (`oss >= 1`).
        unsafe {
            let sd = ctl.out_sd_base;
            ctl.w8(sd + SD_CTL_BYTE0, 0x00);
            delay_us(20);
            ctl.w8(sd + SD_CTL_BYTE0, 0x01); // SRST = 1
            for _ in 0..1_000 {
                if (ctl.r8(sd + SD_CTL_BYTE0) & 0x01) != 0 {
                    break;
                }
                delay_us(5);
            }
            ctl.w8(sd + SD_CTL_BYTE0, 0x00); // SRST = 0
            for _ in 0..1_000 {
                if (ctl.r8(sd + SD_CTL_BYTE0) & 0x01) == 0 {
                    break;
                }
                delay_us(5);
            }
            ctl.w8(sd + SD_STS, 0x1c);
            ctl.w32(sd + SD_CBL, HDA_RING_BYTES as u32);
            ctl.w16(sd + SD_LVI, (HDA_PERIOD_COUNT - 1) as u16);
            ctl.w16(sd + SD_FMT, HDA_FMT_48K_16BIT_STEREO);
            ctl.w32(sd + SD_BDPL, ctl.dma.bdl_dma() as u32);
            ctl.w32(sd + SD_BDPU, (ctl.dma.bdl_dma() >> 32) as u32);
            ctl.w8(sd + SD_CTL_BYTE2, HDA_OUTPUT_STREAM_TAG << 4);

            ctl.clock = WalclkClock::new(ctl.r32(REG_WALCLK));
            ctl.scheduler = LpibScheduler::new_prefilled();
            ctl.w8(sd + SD_CTL_BYTE0, 0x02); // RUN = 1 (no IRQ)
        }

        Ok(ctl)
    }

    unsafe fn cmd(
        &mut self,
        cad: u8,
        nid: u8,
        verb20: u32,
        delay_us: &mut impl FnMut(u64),
    ) -> Result<u32, HdaError> {
        let next_wp = (self.corb_wp + 1) % self.corb_entries;
        let corb_ptr = self.dma.corb_phys() as *mut u32;
        let rirb_ptr = self.dma.rirb_phys() as *const [u32; 2];

        // SAFETY: `next_wp < corb_entries <= 256` within Page 0 CORB (`0x000..0x400`).
        unsafe {
            write_volatile(
                corb_ptr.add(next_wp as usize),
                encode_verb(cad, nid, verb20),
            );
        }
        fence(Ordering::Release);
        self.corb_wp = next_wp;
        // SAFETY: Writing CORBWP in BAR0.
        unsafe { self.w16(REG_CORBWP, next_wp) };

        for _ in 0..2_000 {
            // SAFETY: Reading RIRBWP in BAR0.
            let hw_wp = unsafe { self.r16(REG_RIRBWP) } & 0x00ff;
            if hw_wp != self.rirb_rp {
                self.rirb_rp = (self.rirb_rp + 1) % self.rirb_entries;
                fence(Ordering::Acquire);
                // SAFETY: `rirb_rp < rirb_entries <= 256` within Page 0 RIRB (`0x800..0x1000`).
                let pair = unsafe { read_volatile(rirb_ptr.add(self.rirb_rp as usize)) };
                unsafe { self.w8(REG_RIRBSTS, 0x05) };
                // Ignore unsolicited responses (bit 4 in resp_ex).
                if (pair[1] & (1 << 4)) == 0 {
                    return Ok(pair[0]);
                }
            }
            delay_us(5);
        }
        Err(HdaError::CorbRirbTimeout)
    }

    unsafe fn unity_out_amp_gain(
        &mut self,
        cad: u8,
        nid: u8,
        afg_amp_cap: u32,
        delay_us: &mut impl FnMut(u64),
    ) -> u32 {
        // HDA Spec §7.3.4.10: Output Amp Capabilities (0xF00_12) bits 6:0 hold the exact 0.0 dB step index!
        // SAFETY: Forwarded from `configure_codec_afg`.
        let cap = unsafe { self.cmd(cad, nid, 0xf0012, delay_us) }.unwrap_or(0);
        let eff = if cap != 0 { cap } else { afg_amp_cap };
        eff & 0x7f
    }

    unsafe fn configure_codec_afg(
        &mut self,
        cad: u8,
        delay_us: &mut impl FnMut(u64),
    ) -> Result<(), HdaError> {
        // Root node (NID 0) -> Subordinate Node Count (0xF00_04).
        // SAFETY: CORB/RIRB live.
        let sub = unsafe { self.cmd(cad, 0, 0xf0004, delay_us)? };
        let fg_start = ((sub >> 16) & 0xff) as u8;
        let fg_count = (sub & 0xff) as u8;

        let mut afg_nid_opt = None;
        for i in 0..fg_count {
            let nid = fg_start.wrapping_add(i);
            // SAFETY: Querying Function Group Type (0xF00_05).
            let fg_type = unsafe { self.cmd(cad, nid, 0xf0005, delay_us)? } & 0xff;
            if fg_type == 0x01 {
                afg_nid_opt = Some(nid);
                break;
            }
        }
        let afg_nid = match afg_nid_opt {
            Some(n) => n,
            None => return Err(HdaError::NoDacFound),
        };

        // Power AFG to D0 (`SET_POWER_STATE = 0x705_00`), assert AFG-level external
        // amplifier power (`SET_EAPD_BTLENABLE = 0x70C_02`), and query default Output Amp Cap (`0xF00_12`).
        // SAFETY: CORB/RIRB live.
        let _ = unsafe { self.cmd(cad, afg_nid, 0x70500, delay_us) };
        let _ = unsafe { self.cmd(cad, afg_nid, 0x70c02, delay_us) };
        delay_us(100);
        let afg_amp_cap = unsafe { self.cmd(cad, afg_nid, 0xf0012, delay_us) }.unwrap_or(0);
        let widgets = unsafe { self.cmd(cad, afg_nid, 0xf0004, delay_us)? };
        let w_start = ((widgets >> 16) & 0xff) as u8;
        let w_count = (widgets & 0xff) as u8;

        let mut dacs = 0u8;
        let mut pins = 0u8;

        for i in 0..w_count {
            let nid = w_start.wrapping_add(i);
            // Audio Widget Capabilities (`0xF00_09`).
            // SAFETY: CORB/RIRB live.
            let wcap = match unsafe { self.cmd(cad, nid, 0xf0009, delay_us) } {
                Ok(v) => v,
                Err(_) => continue,
            };
            let wtype = ((wcap >> 20) & 0x0f) as u8;
            let out_amp = (wcap & 0x0004) != 0;
            let in_amp = (wcap & 0x0002) != 0;
            let pwr_cap = (wcap & 0x0400) != 0;

            if pwr_cap {
                let _ = unsafe { self.cmd(cad, nid, 0x70500, delay_us) };
            }

            match wtype {
                // 0x0: Audio Output (DAC Converter)
                0x0 => {
                    // SET_CONVERTER_STREAM_CHANNEL (0x706): Stream Tag 1, Channel 0 -> 0x10.
                    let _ = unsafe {
                        self.cmd(
                            cad,
                            nid,
                            0x70600 | ((HDA_OUTPUT_STREAM_TAG as u32) << 4),
                            delay_us,
                        )
                    };
                    // SET_CONVERTER_FORMAT (0x2_xxxx): 0x0011 = 48 kHz, 16-bit, Stereo.
                    let _ = unsafe {
                        self.cmd(
                            cad,
                            nid,
                            0x20000 | (HDA_FMT_48K_16BIT_STEREO as u32),
                            delay_us,
                        )
                    };
                    if out_amp {
                        let gain =
                            unsafe { self.unity_out_amp_gain(cad, nid, afg_amp_cap, delay_us) };
                        // SET_AMP_GAIN_MUTE (0x3_B0xx): Set Output (bit 15) + Left (13) + Right (12), unmuted.
                        let _ = unsafe { self.cmd(cad, nid, 0x3b000 | gain, delay_us) };
                    }
                    dacs = dacs.saturating_add(1);
                }
                // 0x2: Audio Mixer / 0x3: Audio Selector
                0x2 | 0x3 => {
                    if out_amp {
                        let gain =
                            unsafe { self.unity_out_amp_gain(cad, nid, afg_amp_cap, delay_us) };
                        let _ = unsafe { self.cmd(cad, nid, 0x3b000 | gain, delay_us) };
                    }
                    if in_amp {
                        // Unmute first 4 mixer input indices at 0 step offset.
                        for idx in 0..4u32 {
                            let _ = unsafe { self.cmd(cad, nid, 0x37000 | (idx << 8), delay_us) };
                        }
                    }
                }
                // 0x4: Pin Complex
                0x4 => {
                    let pin_cap = unsafe { self.cmd(cad, nid, 0xf000c, delay_us) }.unwrap_or(0);
                    if let Some(pin_ctl) = output_pin_widget_control(pin_cap) {
                        // Unconditionally assert EAPD (`0x70C_02`) and `0xC0` (`OUT_EN | HP_EN`)
                        // so laptop headphone amps and class-D speaker buffers unmute even when
                        // vendor `PIN_CAP` omits optional HP/EAPD capability bits.
                        let _ = unsafe { self.cmd(cad, nid, 0x70c02, delay_us) };
                        let _ =
                            unsafe { self.cmd(cad, nid, 0x70700 | u32::from(pin_ctl), delay_us) };
                        if out_amp {
                            let gain =
                                unsafe { self.unity_out_amp_gain(cad, nid, afg_amp_cap, delay_us) };
                            let _ = unsafe { self.cmd(cad, nid, 0x3b000 | gain, delay_us) };
                        }
                        if in_amp {
                            for idx in 0..2u32 {
                                let _ =
                                    unsafe { self.cmd(cad, nid, 0x37000 | (idx << 8), delay_us) };
                            }
                        }
                        pins = pins.saturating_add(1);
                    }
                }
                _ => {}
            }
        }

        if dacs == 0 {
            return Err(HdaError::NoDacFound);
        }
        self.dac_count = dacs;
        self.pin_count = pins;
        Ok(())
    }

    #[inline]
    pub const fn codec_cad(&self) -> u8 {
        self.codec_cad
    }

    #[inline]
    pub const fn dac_count(&self) -> u8 {
        self.dac_count
    }

    #[inline]
    pub const fn pin_count(&self) -> u8 {
        self.pin_count
    }

    #[inline]
    pub const fn xruns(&self) -> u32 {
        self.scheduler.xruns()
    }

    /// Reads the 24 MHz hardware `WALCLK` and returns monotonic microseconds
    /// since stream start.
    pub fn poll_clock_us(&mut self) -> u64 {
        // SAFETY: Reading `WALCLK` from valid BAR0.
        let raw = unsafe { self.r32(REG_WALCLK) };
        self.clock.peek_us(raw)
    }

    #[inline]
    pub const fn now_us(&self) -> u64 {
        self.clock.now_us()
    }

    #[inline]
    pub const fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Polls `WALCLK` + `SDnLPIB` and invokes `render_quantum` for each vacated
    /// 64-frame (`1.333 ms`) period in the cyclic DMA buffer, returning the
    /// number of 64-frame periods rendered during this poll.
    pub fn poll_and_fill(
        &mut self,
        max_periods_per_poll: usize,
        mut render_quantum: impl FnMut(&mut [[i16; 2]; HDA_QUANTUM_FRAMES]),
        mut record_duration_us: impl FnMut(u64),
    ) -> usize {
        // SAFETY: Reading WALCLK and SDnLPIB from valid BAR0.
        let (raw_walclk, lpib) =
            unsafe { (self.r32(REG_WALCLK), self.r32(self.out_sd_base + SD_LPIB)) };
        let (_, delta_ticks) = self.clock.sample(raw_walclk);
        // 1 period = 64 frames = 64 * 500 = 32,000 WALCLK ticks at 24 MHz / 48 kHz.
        let est_periods = delta_ticks / 32_000;
        let ready = self.scheduler.observe_lpib(lpib, est_periods);
        let to_fill = ready.min(max_periods_per_poll).min(HDA_PERIOD_COUNT);

        let mut scratch = [[0i16; 2]; HDA_QUANTUM_FRAMES];
        for _ in 0..to_fill {
            let t0 = unsafe { self.r32(REG_WALCLK) };
            render_quantum(&mut scratch);
            let t1 = unsafe { self.r32(REG_WALCLK) };
            record_duration_us(u64::from(t1.wrapping_sub(t0)) / HDA_WALCLK_PER_US);
            let slot = self.scheduler.next_write_period();
            if let Some(dst_phys) = self.dma.period_phys(slot) {
                let dst_ptr = dst_phys as *mut [i16; 2];
                for (i, &frame) in scratch.iter().enumerate() {
                    // SAFETY: `dst_phys` points to a 256-byte period inside Page 2 (`4096 B`).
                    unsafe { write_volatile(dst_ptr.add(i), frame) };
                }
            }
            fence(Ordering::Release);
            self.scheduler.commit_one_period();
        }
        to_fill
    }
}

#[inline]
const fn select_ring_size(cap_reg: u8) -> (u8, u16) {
    let caps = cap_reg >> 4;
    if (caps & 0x4) != 0 {
        (0x02, 256)
    } else if (caps & 0x2) != 0 {
        (0x01, 16)
    } else {
        (0x00, 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_layout_enforces_128_byte_bdl_alignment_and_readonly_pcm_pages() {
        assert!(HdaDmaLayout::new_iommu(0).is_none());
        assert!(HdaDmaLayout::new_iommu(0x1004).is_none());

        let layout = HdaDmaLayout::new_iommu(0x4000_0000).unwrap();
        assert_eq!(
            layout.page_mapping(0),
            (0x4000_0000, HDA_IOVA_BASE, DmaPerm::ReadWrite)
        );
        assert_eq!(
            layout.page_mapping(1),
            (0x4000_1000, HDA_IOVA_BASE + 0x1000, DmaPerm::ReadOnly)
        );
        assert_eq!(
            layout.page_mapping(2),
            (0x4000_2000, HDA_IOVA_BASE + 0x2000, DmaPerm::ReadOnly)
        );
        assert_eq!(layout.page_mapping(3).2, DmaPerm::None);

        assert_eq!(layout.bdl_dma() & 0x7f, 0);
        for idx in 0..HDA_PERIOD_COUNT {
            let addr = layout.period_dma(idx).unwrap();
            assert_eq!(addr & 0x7f, 0, "BDL segment {idx} must be 128-byte aligned");
        }
        assert!(layout.period_dma(HDA_PERIOD_COUNT).is_none());
    }

    #[test]
    fn lpib_scheduler_tracks_cyclic_wrap_and_xrun_recovery() {
        let mut sched = LpibScheduler::new_prefilled();
        assert_eq!(sched.observe_lpib(0, 0), 0);
        assert_eq!(sched.observe_lpib(128, 0), 0); // halfway through period 0

        // Hardware advances into period 3 (3 * 256 = 768 bytes): 3 periods vacated!
        assert_eq!(sched.observe_lpib(768, 3), 3);
        for expected_slot in 0..3 {
            assert_eq!(sched.next_write_period(), expected_slot);
            sched.commit_one_period();
        }
        assert_eq!(sched.observe_lpib(768, 0), 0);

        // Wrap around from period 3 -> period 1 (14 periods consumed).
        assert_eq!(sched.observe_lpib(256, 14), 14);
        assert_eq!(sched.xruns(), 0);
        for _ in 0..14 {
            sched.commit_one_period();
        }

        // Simulate a full-ring stall (20 periods elapsed without refilling -> 1 xrun).
        let needed = sched.observe_lpib(512, 20);
        assert_eq!(sched.xruns(), 1);
        assert_eq!(needed, HDA_PERIOD_COUNT);
    }

    #[test]
    fn network_timestamp_does_not_hide_a_dropped_dma_ring() {
        let mut clk = WalclkClock::new(0);
        let mut sched = LpibScheduler::new_prefilled();
        assert_eq!(clk.peek_us(20 * 32_000 - 8), 26_666);
        let (_, elapsed) = clk.sample(20 * 32_000);
        assert_eq!(elapsed, 640_000);
        sched.observe_lpib(4 * HDA_PERIOD_BYTES as u32, elapsed / 32_000);
        assert_eq!(sched.xruns(), 1);
    }

    #[test]
    fn walclk_wraps_32bit_counter_monotonically_and_quantizes_pcm() {
        let mut clk = WalclkClock::new(u32::MAX - 23);
        // 48 ticks across u32::MAX wrap = 2 microseconds.
        let (us, ticks) = clk.sample(24);
        assert_eq!(ticks, 48);
        assert_eq!(us, 2);

        assert_eq!(quantize_stereo_i16(0.0, f32::NAN), [0, 0]);
        assert_eq!(quantize_stereo_i16(1.5, -1.5), [32_767, -32_767]);
        assert_eq!(
            encode_verb(0, 2, 0x20000 | (HDA_FMT_48K_16BIT_STEREO as u32)),
            0x0022_0011
        );
    }

    #[test]
    fn output_pin_control_enables_headphone_amp_0xc0_on_output_widgets() {
        // Input-only mic pin (`IN_CAP = 0x20`, `OUT_CAP = 0`): untouched.
        assert_eq!(output_pin_widget_control(0x0000_0020), None);
        // Line-out / speaker pin (`OUT_CAP = 0x10`, `HP_CAP = 0`): still drives `0xC0` (`OUT_EN | HP_EN`).
        assert_eq!(output_pin_widget_control(0x0000_0010), Some(0xc0));
        // Headphone + EAPD pin (`EAPD = 0x10000 | OUT_CAP = 0x10 | HP_CAP = 0x08`): drives `0xC0`.
        assert_eq!(output_pin_widget_control(0x0001_0018), Some(HDA_PIN_CTL_OUT_HP));
        assert_eq!(
            encode_verb(0, 0x14, 0x70700 | u32::from(HDA_PIN_CTL_OUT_HP)),
            0x0147_07c0
        );
    }
}
