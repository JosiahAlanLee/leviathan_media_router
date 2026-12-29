// SPDX-License-Identifier: BSD-3-Clause
//! Minimal clean-room PCIe Intel High Definition Audio (`0403`, Rev 1.0a)
//! 48 kHz 16-bit stereo cyclic `BDL` output driver, `CORB`/`RIRB` codec AFG
//! walker, `24.000 MHz` `WALCLK` monotonic clock, and `LPIB`-paced 64-frame
//! quantum scheduler.
//!
//! Designed for both QEMU (`-device intel-hda -device hda-output`) and real
//! Intel PCH / AMD Azalia PCIe controllers (`BAR0` MMIO).

use core::fmt::{self, Write as FmtWrite};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

use rnet_efi::acpi::{McfgRegion, PciBdf};
use rnet_efi::dma::{AuxDmaRegion, DmaPerm, AUX_DMA_IOVA_BASE, PAGE_SIZE};

pub const PCI_CLASS_MULTIMEDIA: u8 = 0x04;
pub const PCI_SUBCLASS_AUDIO_DSP: u8 = 0x01;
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
/// An extra page on the USB tracker absorbs short firmware stalls.
pub const HDA_PERIOD_COUNT: usize = if cfg!(feature = "l14") { 32 } else { 16 };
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

/// Returns `true` when `(vendor_id, device_id)` identifies a dedicated GPU
/// HDMI/DisplayPort HDA function rather than an analog PCH/FCH audio controller.
#[inline]
pub const fn is_gpu_hdmi_hda_pci(vendor_id: u16, device_id: u16) -> bool {
    // 0x1002 = AMD/ATI Radeon HDMI/DP Audio (e.g. 1002:15de Raven Ridge HDMI);
    // 0x10de = NVIDIA GPU HDMI/DP Audio;
    // 0x1022:0x1637|0x1640 = AMD Van Gogh / Rembrandt / Phoenix Display HD Audio
    //   (whereas 0x1022:0x15e3 Family 17h and 0x1022:0x780d FCH are analog!);
    // 0x8086:0x4f90..=0x4f93|0xe2f7 = Intel Arc discrete GPU HDMI Audio.
    vendor_id == 0x1002
        || vendor_id == 0x10de
        || (vendor_id == 0x1022 && matches!(device_id, 0x1637 | 0x1640))
        || (vendor_id == 0x8086 && matches!(device_id, 0x4f90..=0x4f93 | 0xe2f7))
}

/// Exact codec and subsystem reported by the HP 15-f033wm. Leave
/// other Realtek boards, the router and QEMU on their own routing.
pub const fn hp15_headphones(codec: u32, subsystem: u32) -> bool {
    cfg!(feature = "l14") && codec == 0x10ec_0282 && subsystem == 0x103c_21dd
}

fn hp15_jack(nid: u8, config: u32) -> bool {
    nid == 0x21 && config >> 30 == 0 && (config >> 20) & 15 == 2
}

// ALC282 direct-drive headphone startup, scoped to the HP subsystem.
// Timing and register reference: Linux v6.12 sound/pci/hda/patch_realtek.c,
// alc282_init and alc_fill_eapd_coef. No speaker signal is enabled.
fn hp15_bias<D: FnMut(u64)>(
    mut send: impl FnMut(u8, u32, &mut D) -> Result<u32, HdaError>,
    wait: &mut D,
) -> Result<(), HdaError> {
    let mut coef = |index: u8, value: Option<u16>| -> Result<u16, HdaError> {
        send(0x20, 0x50000 | u32::from(index), wait)?;
        if let Some(v) = value {
            send(0x20, 0x40000 | u32::from(v), wait)?;
            Ok(v)
        } else {
            let v = send(0x20, 0xc0000, wait)?;
            if v >= 0xffff {
                return Err(HdaError::NoDacFound);
            }
            Ok(v as u16)
        }
    };
    // Read-modify-write only the headphone power bit, keeping board trims.
    let power = coef(0x10, None)?;
    if power & 0x200 != 0 {
        coef(0x10, Some(power & !0x200))?;
    }
    let normal = coef(0x78, None)?;
    coef(0x78, Some(0x9004))?;
    // Don't skip restoration if a pin command times out. Allow a plugged
    // load the full settling interval even if detection has not settled.
    wait(2000);
    let result = send(0x21, 0x3b080, wait).and_then(|_| {
        wait(85_000);
        send(0x21, 0x70740, wait)?;
        wait(100_000);
        Ok(())
    });
    send(0x20, 0x50078, wait)?;
    send(0x20, 0x40000 | u32::from(normal), wait)?;
    result
}

// HP 15-f033wm only. Stopping cyclic DMA alone leaves the analog jack open.
// Try both independent mute mechanisms even if the first verb fails.
#[cfg(feature = "l14")]
fn hp15_gate(
    open: bool,
    mut send: impl FnMut(u8, u32) -> Result<u32, HdaError>,
) -> Result<(), HdaError> {
    if open {
        send(0x14, 0x70c02)?;
        send(0x21, 0x707c0)?;
        send(0x21, 0x3b000)?;
    } else {
        let amp = send(0x21, 0x3b080);
        let pin = send(0x21, 0x70700);
        let supply = send(0x14, 0x70c00);
        amp?;
        pin?;
        supply?;
    }
    let ctl = send(0x21, 0xf0700)?;
    let left = send(0x21, 0xba000)?;
    let right = send(0x21, 0xb8000)?;
    let speaker = send(0x14, 0xf0700)?;
    let expected = if open { 0 } else { 0x80 };
    if ctl != (if open { 0xc0 } else { 0 }) || left != expected || right != expected || speaker != 0
    {
        return Err(HdaError::NoDacFound);
    }
    Ok(())
}

/// Functional classification of a PCI audio controller candidate (`0403` or `0401`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdaPciRole {
    /// Primary Intel PCH (`8086`) or AMD FCH (`1022`) analog `0403` HD Audio controller (`prio = 40`).
    AnalogChipset0403,
    /// Non-GPU third-party chipset `0403` HD Audio controller (`prio = 30`).
    GenericHda0403,
    /// Intel Smart Sound Technology (`0401` Audio DSP with HDA register interface, `prio = 20`).
    IntelSst0401,
    /// Dedicated GPU HDMI/DisplayPort `0403` audio function (`1002`, `10de`, AMD iGPU HDMI, Arc HDMI, `prio = 10`).
    GpuDisplay0403,
}

impl HdaPciRole {
    #[inline]
    pub const fn priority(self) -> u8 {
        match self {
            Self::AnalogChipset0403 => 40,
            Self::GenericHda0403 => 30,
            Self::IntelSst0401 => 20,
            Self::GpuDisplay0403 => 10,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnalogChipset0403 => "analog_pch",
            Self::GenericHda0403 => "chipset_hda",
            Self::IntelSst0401 => "intel_sst",
            Self::GpuDisplay0403 => "gpu_hdmi",
        }
    }
}

/// Classifies a PCI function into an [`HdaPciRole`] when it exposes an HDA-compatible
/// register interface (`0403` HD Audio or Intel `0401` Smart Sound Technology).
#[inline]
pub const fn classify_hda_pci_role(
    vendor_id: u16,
    device_id: u16,
    base_class: u8,
    sub_class: u8,
) -> Option<HdaPciRole> {
    if base_class != PCI_CLASS_MULTIMEDIA {
        return None;
    }
    if sub_class == PCI_SUBCLASS_HDA {
        if is_gpu_hdmi_hda_pci(vendor_id, device_id) {
            Some(HdaPciRole::GpuDisplay0403)
        } else if matches!(vendor_id, 0x8086 | 0x1022) {
            Some(HdaPciRole::AnalogChipset0403)
        } else {
            Some(HdaPciRole::GenericHda0403)
        }
    } else if sub_class == PCI_SUBCLASS_AUDIO_DSP
        && vendor_id == 0x8086
        && !is_gpu_hdmi_hda_pci(vendor_id, device_id)
    {
        Some(HdaPciRole::IntelSst0401)
    } else {
        None
    }
}

/// Probe only explicitly supported controller/class pairs. The HP
/// exposes Bay Trail HD Audio (0f04), distinct from its LPE DSP (0f28).
pub const fn laptop_audio_supported(vendor: u16, device: u16, base: u8, sub: u8) -> bool {
    base == PCI_CLASS_MULTIMEDIA
        && match (vendor, device) {
            (0x8086, 0x0f04 | 0x2668) | (0x1022, 0x15e3) => sub == PCI_SUBCLASS_HDA,
            (0x8086, 0x51c8 | 0x51ca) => matches!(sub, PCI_SUBCLASS_HDA | PCI_SUBCLASS_AUDIO_DSP),
            _ => false,
        }
}

/// Scores a PCI function as an Intel HDA controller candidate (`higher = preferred`),
/// ranking analog Intel PCH / AMD FCH `0403` controllers (`40`) and other chipset
/// `0403` controllers (`30`) above Intel Smart Sound Technology `0401` (`20`) and
/// GPU HDMI/DisplayPort `0403` controllers (`10`).
#[inline]
pub const fn hda_pci_controller_priority(
    vendor_id: u16,
    device_id: u16,
    base_class: u8,
    sub_class: u8,
) -> Option<u8> {
    match classify_hda_pci_role(vendor_id, device_id, base_class, sub_class) {
        Some(role) => Some(role.priority()),
        None => None,
    }
}

/// Human-readable short vendor slug for an HDA codec's 16-bit Vendor ID (`0xF00_00 >> 16`).
#[inline]
pub const fn hda_codec_vendor_slug(vendor_id: u16) -> &'static str {
    match vendor_id {
        0x10ec => "realtek",
        0x14f1 => "conexant",
        0x1013 => "cirrus",
        0x111d => "idt",
        0x11d4 => "adi",
        0x1106 => "via",
        0x8384 => "sigmatel",
        0x1af4 => "qemu",
        0x8086 => "intel",
        0x1002 => "amd_hdmi",
        0x10de => "nvidia_hdmi",
        0x1022 => "amd",
        _ => "other",
    }
}

/// Decodes Intel HDA `Configuration Default` (`0xF1C_00`, §7.3.3.31) bits `23:20` (`Default Device`).
#[inline]
pub const fn decode_pin_default_device(def_cfg: u32) -> &'static str {
    match (def_cfg >> 20) & 0x0f {
        0x0 => "line_out",
        0x1 => "speaker",
        0x2 => "hp_out",
        0x3 => "cd",
        0x4 => "spdif_out",
        0x5 => "dig_out",
        0x6 => "modem_line",
        0x7 => "handset",
        0x8 => "line_in",
        0x9 => "aux",
        0xa => "mic_in",
        0xb => "telephony",
        0xc => "spdif_in",
        0xd => "dig_in",
        0xe => "rsvd_e",
        _ => "other",
    }
}

/// Decodes Intel HDA `Configuration Default` (`0xF1C_00`, §7.3.3.31) bits `31:30` (`Port Connectivity`).
#[inline]
pub const fn decode_pin_port_connectivity(def_cfg: u32) -> &'static str {
    match (def_cfg >> 30) & 0x03 {
        0x0 => "jack",
        0x1 => "nc",
        0x2 => "fixed",
        _ => "both",
    }
}

/// Returns `true` when an HDA codec's `GET_PARAMETER(VendorId = 0xF00_00)` response
/// identifies an HDMI/DisplayPort display audio codec (`Intel 8086:28xx`,
/// `AMD/ATI 1002:xxxx`, `NVIDIA 10de:xxxx`) rather than an analog codec
/// (`Realtek 10ec`, `Conexant 14f1`, `Cirrus 1013`, `IDT 111d`, `QEMU 1af4`).
#[inline]
pub const fn is_display_hdmi_codec_id(vendor_device_id: u32) -> bool {
    let vid = ((vendor_device_id >> 16) & 0xffff) as u16;
    let did = (vendor_device_id & 0xffff) as u16;
    vid == 0x1002 || vid == 0x10de || (vid == 0x8086 && (did & 0xff00) == 0x2800)
}

#[inline]
fn nid_mask_set(mask: &mut [u64; 4], nid: u8) {
    let word = (nid >> 6) as usize;
    let bit = nid & 63;
    mask[word] |= 1u64 << bit;
}

#[inline]
pub const fn nid_mask_contains(mask: &[u64; 4], nid: u8) -> bool {
    let word = (nid >> 6) as usize;
    let bit = nid & 63;
    (mask[word] & (1u64 << bit)) != 0
}

/// Unpacks one 32-bit short-form `GET_CONNECTION_LIST_ENTRY` (`0xF02_xx`) response
/// per Intel HDA Rev 1.0a §7.1.2 (including bit-7 range entries `prev..=end`) into
/// `out`, returning `(written_count, updated_prev_nid)`.
pub fn unpack_short_conn_list_dword(
    dword: u32,
    mut prev_nid: Option<u8>,
    out: &mut [u8],
) -> (usize, Option<u8>) {
    let mut written = 0usize;
    let raw_bytes = dword.to_le_bytes();
    for &raw in &raw_bytes {
        if raw == 0 || written >= out.len() {
            break;
        }
        let target = raw & 0x7f;
        if (raw & 0x80) != 0 {
            if let Some(start) = prev_nid {
                if target >= start {
                    let mut cur = start.saturating_add(1);
                    while cur <= target && written < out.len() {
                        out[written] = cur;
                        written += 1;
                        prev_nid = Some(cur);
                        if cur == target {
                            break;
                        }
                        cur = cur.saturating_add(1);
                    }
                    continue;
                }
            }
        }
        out[written] = target;
        written += 1;
        prev_nid = Some(target);
    }
    (written, prev_nid)
}

/// Classification of how an output Pin Complex or Audio Selector reaches an Audio Output DAC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdaMuxPathKind {
    /// Selected mux input connects directly to an analog Audio Output DAC (`wtype = 0x0`).
    DirectAnalogDac,
    /// Selected mux input connects through a Mixer/Selector verified to reach a DAC.
    DacFedNode,
    /// Connection list was non-empty, but no entry matched `dac_fed_mask` (fell back to index `0`).
    FallbackIndex0,
    /// Widget has no selectable connection list (`conn_len == 0` or fixed single connection).
    FixedNoMux,
    /// Manually overridden at runtime via `HDA_PIN_MUX` / `PIN_MUX`.
    ManualOverride,
}

impl HdaMuxPathKind {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectAnalogDac => "direct_dac",
            Self::DacFedNode => "dac_fed",
            Self::FallbackIndex0 => "fallback0",
            Self::FixedNoMux => "fixed",
            Self::ManualOverride => "override",
        }
    }
}

/// Selects the optimal `SET_CONNECTION_SELECT_CONTROL` (`0x701`) `(index, target_nid, path_kind)`
/// for an Audio Selector (`0x3`) or output Pin Complex (`0x4`).
pub fn choose_best_connection_route(
    conn_list: &[u8],
    analog_dac_mask: &[u64; 4],
    dac_fed_mask: &[u64; 4],
) -> Option<(usize, u8, HdaMuxPathKind)> {
    if conn_list.is_empty() {
        return None;
    }
    for (idx, &nid) in conn_list.iter().enumerate() {
        if nid_mask_contains(analog_dac_mask, nid) {
            return Some((idx, nid, HdaMuxPathKind::DirectAnalogDac));
        }
    }
    for (idx, &nid) in conn_list.iter().enumerate() {
        if nid_mask_contains(dac_fed_mask, nid) {
            return Some((idx, nid, HdaMuxPathKind::DacFedNode));
        }
    }
    Some((0, conn_list[0], HdaMuxPathKind::FallbackIndex0))
}

/// Selects the optimal `SET_CONNECTION_SELECT_CONTROL` (`0x701`) input index for an
/// Audio Selector (`0x3`) or output Pin Complex (`0x4`):
/// 1. Direct connection to an analog Audio Output DAC (`analog_dac_mask`),
/// 2. Connection through a Mixer/Selector known to reach a DAC (`dac_fed_mask`,
///    skipping Mic/Beep-only loopback mixers such as Realtek `NID 0x0B`),
/// 3. Fallback index `0` when `conn_list` is non-empty.
pub fn choose_best_connection_index(
    conn_list: &[u8],
    analog_dac_mask: &[u64; 4],
    dac_fed_mask: &[u64; 4],
) -> Option<usize> {
    choose_best_connection_route(conn_list, analog_dac_mask, dac_fed_mask).map(|(idx, _, _)| idx)
}

pub const MAX_HDA_PCI_CANDIDATES: usize = 8;
pub const MAX_HDA_CODECS: usize = 8;
pub const MAX_HDA_DUMP_DACS: usize = 8;
pub const MAX_HDA_DUMP_NODES: usize = 12;
pub const MAX_HDA_DUMP_PINS: usize = 12;
pub const MAX_HDA_NODE_CONNS: usize = 8;

/// One PCI audio function (`0403` HD Audio or `0401` Intel SST) observed during boot enumeration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaPciCandidate {
    pub bdf: PciBdf,
    pub vendor_id: u16,
    pub device_id: u16,
    pub base_class: u8,
    pub sub_class: u8,
    pub bar0_phys: u64,
    pub role: HdaPciRole,
    pub priority: u8,
    pub selected: bool,
}

impl HdaPciCandidate {
    pub const fn amd_analog(&self) -> bool {
        self.vendor_id == 0x1022
            && self.device_id == 0x15e3
            && self.base_class == 4
            && self.sub_class == 3
    }

    /// Recheck the selected function against fresh PCI config reads before any writes.
    pub fn matches_laptop_config(&self, id: u32, class: u32) -> bool {
        self.selected
            && self.vendor_id == id as u16
            && self.device_id == (id >> 16) as u16
            && self.base_class == (class >> 24) as u8
            && self.sub_class == (class >> 16) as u8
            && laptop_audio_supported(
                self.vendor_id,
                self.device_id,
                self.base_class,
                self.sub_class,
            )
            && (!self.amd_analog() || class & 0xff00 == 0)
    }

    pub const fn empty() -> Self {
        Self {
            bdf: PciBdf::new(0, 0, 0, 0),
            vendor_id: 0,
            device_id: 0,
            base_class: 0,
            sub_class: 0,
            bar0_phys: 0,
            role: HdaPciRole::GenericHda0403,
            priority: 0,
            selected: false,
        }
    }
}

/// Fixed-size zero-heap record of all PCI audio functions discovered during boot scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaPciScanReport {
    pub candidates: [HdaPciCandidate; MAX_HDA_PCI_CANDIDATES],
    pub count: u8,
    pub total_seen: u8,
}

impl Default for HdaPciScanReport {
    fn default() -> Self {
        Self::empty()
    }
}

impl HdaPciScanReport {
    pub const fn empty() -> Self {
        Self {
            candidates: [HdaPciCandidate::empty(); MAX_HDA_PCI_CANDIDATES],
            count: 0,
            total_seen: 0,
        }
    }

    pub fn record_candidate(&mut self, cand: HdaPciCandidate) {
        self.total_seen = self.total_seen.saturating_add(1);
        let idx = self.count as usize;
        if idx < MAX_HDA_PCI_CANDIDATES {
            self.candidates[idx] = cand;
            self.count += 1;
        }
    }

    pub fn mark_selected(&mut self, bdf: PciBdf, bar0_phys: u64) {
        let mut matched = false;
        let n = self.count as usize;
        for slot in &mut self.candidates[..n] {
            if !matched && slot.bdf == bdf && slot.bar0_phys == bar0_phys {
                slot.selected = true;
                matched = true;
            } else {
                slot.selected = false;
            }
        }
    }
}

/// One HDA codec discovered in `STATESTS` (`cad = 0..14`) on the selected controller link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaCodecEntry {
    pub cad: u8,
    pub vendor_device_id: u32,
    pub revision_id: u32,
    pub subsystem_id: u32,
    pub afg_nid: u8,
    pub is_hdmi: bool,
    pub selected: bool,
}

impl HdaCodecEntry {
    pub const fn empty() -> Self {
        Self {
            cad: 0,
            vendor_device_id: 0,
            revision_id: 0,
            subsystem_id: 0,
            afg_nid: 0,
            is_hdmi: false,
            selected: false,
        }
    }

    #[inline]
    pub const fn vendor_id(self) -> u16 {
        ((self.vendor_device_id >> 16) & 0xffff) as u16
    }

    #[inline]
    pub const fn device_id(self) -> u16 {
        (self.vendor_device_id & 0xffff) as u16
    }
}

/// Configured Audio Output DAC (`wtype = 0x0`) on the active AFG.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaDacNode {
    pub nid: u8,
    pub digital: bool,
    pub stream_tag: u8,
    pub format: u16,
    pub out_amp_0db_step: Option<u8>,
}

impl HdaDacNode {
    pub const fn empty() -> Self {
        Self {
            nid: 0,
            digital: false,
            stream_tag: 0,
            format: 0,
            out_amp_0db_step: None,
        }
    }
}

/// Intermediate Audio Mixer (`wtype = 0x2`) or Audio Selector (`wtype = 0x3`) widget on the active AFG.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaRouteNode {
    pub nid: u8,
    pub is_selector: bool,
    pub dac_fed: bool,
    pub selected_idx: Option<u8>,
    pub selected_nid: Option<u8>,
    pub conn_len: u8,
    pub conn: [u8; MAX_HDA_NODE_CONNS],
}

impl HdaRouteNode {
    pub const fn empty() -> Self {
        Self {
            nid: 0,
            is_selector: false,
            dac_fed: false,
            selected_idx: None,
            selected_nid: None,
            conn_len: 0,
            conn: [0; MAX_HDA_NODE_CONNS],
        }
    }
}

/// Intel HDA `SET_EAPD_BTLENABLE` (`0x70C`) default byte (`bit 1 = EAPD` external amp power).
pub const HDA_EAPD_ENABLE: u8 = 0x02;
/// Intel HDA `SET_EAPD_BTLENABLE` (`0x70C`) `EAPD | BTL_ENABLE` (`0x03`, balanced speaker bridge).
pub const HDA_EAPD_BTL_ENABLE: u8 = 0x03;

/// Runtime override request for an HDA widget's `0x701` connection-select mux,
/// `0x707` Pin Widget Control (`0xC0` `OUT_EN | HP_EN`), `0x70C` EAPD/BTL latch,
/// and output amplifier mute state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaPinOverride {
    pub nid: u8,
    pub mux_idx: Option<u8>,
    pub force_mux: bool,
    pub pin_ctl: Option<u8>,
    pub eapd_byte: Option<u8>,
    pub out_amp_unmute: Option<bool>,
}

impl HdaPinOverride {
    pub const fn new(nid: u8) -> Self {
        Self {
            nid,
            mux_idx: None,
            force_mux: false,
            pin_ctl: None,
            eapd_byte: None,
            out_amp_unmute: None,
        }
    }

    #[inline]
    pub const fn is_noop(&self) -> bool {
        self.mux_idx.is_none()
            && self.pin_ctl.is_none()
            && self.eapd_byte.is_none()
            && self.out_amp_unmute.is_none()
    }
}

/// Configured output-capable Pin Complex (`wtype = 0x4`) and its `0x701` mux selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaPinRoute {
    pub nid: u8,
    pub def_cfg: u32,
    pub pin_cap: u32,
    pub pin_ctl: u8,
    pub eapd_byte: u8,
    pub out_amp_muted: bool,
    pub overridden: bool,
    pub selected_idx: Option<u8>,
    pub selected_nid: Option<u8>,
    pub path_kind: HdaMuxPathKind,
    pub conn_len: u8,
    pub conn: [u8; MAX_HDA_NODE_CONNS],
}

impl HdaPinRoute {
    pub const fn empty() -> Self {
        Self {
            nid: 0,
            def_cfg: 0,
            pin_cap: 0,
            pin_ctl: 0,
            eapd_byte: HDA_EAPD_ENABLE,
            out_amp_muted: false,
            overridden: false,
            selected_idx: None,
            selected_nid: None,
            path_kind: HdaMuxPathKind::FixedNoMux,
            conn_len: 0,
            conn: [0; MAX_HDA_NODE_CONNS],
        }
    }
}

/// Section selector for `CODEC` / `HDA_DUMP` inspection queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdaDumpFilter {
    All,
    Pci,
    Codecs,
    Nodes,
    Pins,
}

/// Zero-heap, lock-free snapshot of PCI audio BDFs, `STATESTS` codecs, AFG nodes,
/// and `0x701` pin mux routes captured during boot initialization so `CODEC` and
/// `HDA_DUMP` execute in nanoseconds without stalling 48 kHz HDA DMA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdaTopologyReport {
    pub pci: HdaPciScanReport,
    pub controller_bar0: u64,
    pub statests_mask: u16,
    pub active_cad: u8,
    pub active_afg_nid: u8,
    pub active_vendor_device_id: u32,
    pub active_subsystem_id: u32,
    pub dac_total: u8,
    pub pin_total: u8,
    pub codecs: [HdaCodecEntry; MAX_HDA_CODECS],
    pub codec_count: u8,
    pub dacs: [HdaDacNode; MAX_HDA_DUMP_DACS],
    pub dac_len: u8,
    pub nodes: [HdaRouteNode; MAX_HDA_DUMP_NODES],
    pub node_len: u8,
    pub pins: [HdaPinRoute; MAX_HDA_DUMP_PINS],
    pub pin_len: u8,
}

impl Default for HdaTopologyReport {
    fn default() -> Self {
        Self::empty()
    }
}

impl HdaTopologyReport {
    pub const fn empty() -> Self {
        Self {
            pci: HdaPciScanReport::empty(),
            controller_bar0: 0,
            statests_mask: 0,
            active_cad: 0,
            active_afg_nid: 0,
            active_vendor_device_id: 0,
            active_subsystem_id: 0,
            dac_total: 0,
            pin_total: 0,
            codecs: [HdaCodecEntry::empty(); MAX_HDA_CODECS],
            codec_count: 0,
            dacs: [HdaDacNode::empty(); MAX_HDA_DUMP_DACS],
            dac_len: 0,
            nodes: [HdaRouteNode::empty(); MAX_HDA_DUMP_NODES],
            node_len: 0,
            pins: [HdaPinRoute::empty(); MAX_HDA_DUMP_PINS],
            pin_len: 0,
        }
    }

    /// Formats the topology report as compact, `< 112`-column ASCII lines suitable for
    /// both `TCP :9480` network clients and the `114`-column UEFI GOP console log.
    pub fn format_dump(&self, filter: HdaDumpFilter, ok_tag: &str, out: &mut dyn FmtWrite) {
        if matches!(filter, HdaDumpFilter::All | HdaDumpFilter::Pci) {
            let n_pci = self.pci.count as usize;
            for (idx, c) in self.pci.candidates[..n_pci].iter().enumerate() {
                let _ = writeln!(
                    out,
                    "HDA_PCI idx={} bdf={} id={:04x}:{:04x} cls={:02x}{:02x} role={} prio={} bar0={:#x} sel={}",
                    idx,
                    FmtPciBdf(c.bdf),
                    c.vendor_id,
                    c.device_id,
                    c.base_class,
                    c.sub_class,
                    c.role.as_str(),
                    c.priority,
                    c.bar0_phys,
                    c.selected,
                );
            }
        }

        if matches!(filter, HdaDumpFilter::All | HdaDumpFilter::Codecs) {
            let n_cod = self.codec_count as usize;
            for c in &self.codecs[..n_cod] {
                let vid = c.vendor_id();
                let did = c.device_id();
                let _ = writeln!(
                    out,
                    "HDA_CODEC cad={} id={:04x}:{:04x} vendor={} rev={:#010x} subsys={:#010x} afg={:#04x} hdmi={} sel={}",
                    c.cad,
                    vid,
                    did,
                    hda_codec_vendor_slug(vid),
                    c.revision_id,
                    c.subsystem_id,
                    c.afg_nid,
                    c.is_hdmi,
                    c.selected,
                );
            }
        }

        if matches!(filter, HdaDumpFilter::All | HdaDumpFilter::Nodes) {
            let n_dac = self.dac_len as usize;
            for d in &self.dacs[..n_dac] {
                let _ = write!(
                    out,
                    "HDA_DAC nid={:#04x} kind={} stream={} fmt={:#06x} amp_0db=",
                    d.nid,
                    if d.digital { "digital" } else { "analog" },
                    d.stream_tag,
                    d.format,
                );
                match d.out_amp_0db_step {
                    Some(step) => {
                        let _ = writeln!(out, "{:#04x}", step);
                    }
                    None => {
                        let _ = writeln!(out, "none");
                    }
                }
            }

            let n_nodes = self.node_len as usize;
            for node in &self.nodes[..n_nodes] {
                let kind_tag = if node.is_selector {
                    "HDA_SEL"
                } else {
                    "HDA_MIX"
                };
                let _ = write!(
                    out,
                    "{} nid={:#04x} dac_fed={}",
                    kind_tag, node.nid, node.dac_fed
                );
                if node.is_selector {
                    match (node.selected_idx, node.selected_nid) {
                        (Some(idx), Some(target)) => {
                            let _ = write!(out, " mux={}->{:#04x}", idx, target);
                        }
                        _ => {
                            let _ = write!(out, " mux=none");
                        }
                    }
                }
                let _ = write!(out, " conn=");
                write_nid_slice(&node.conn[..(node.conn_len as usize)], out);
                let _ = writeln!(out);
            }
        }

        if matches!(filter, HdaDumpFilter::All | HdaDumpFilter::Pins) {
            let n_pins = self.pin_len as usize;
            for pin in &self.pins[..n_pins] {
                let _ = write!(
                    out,
                    "HDA_PIN nid={:#04x} dev={} port={} def={:#010x} ctl={:#04x} eapd={:#04x} mux=",
                    pin.nid,
                    decode_pin_default_device(pin.def_cfg),
                    decode_pin_port_connectivity(pin.def_cfg),
                    pin.def_cfg,
                    pin.pin_ctl,
                    pin.eapd_byte,
                );
                match (pin.selected_idx, pin.selected_nid) {
                    (Some(idx), Some(target)) => {
                        let _ = write!(out, "{}->{:#04x}({})", idx, target, pin.path_kind.as_str());
                    }
                    _ => {
                        let _ = write!(out, "fixed({})", pin.path_kind.as_str());
                    }
                }
                let _ = write!(out, " conn=");
                write_nid_slice(&pin.conn[..(pin.conn_len as usize)], out);
                let _ = writeln!(out);
            }
        }

        let active_vid = ((self.active_vendor_device_id >> 16) & 0xffff) as u16;
        let active_did = (self.active_vendor_device_id & 0xffff) as u16;
        let _ = writeln!(
            out,
            "OK {} pci={}/{} statests={:#06x} cad={} id={:04x}:{:04x} vendor={} afg={:#04x} dacs={} nodes={} pins={}",
            ok_tag,
            self.pci.count,
            self.pci.total_seen,
            self.statests_mask,
            self.active_cad,
            active_vid,
            active_did,
            hda_codec_vendor_slug(active_vid),
            self.active_afg_nid,
            self.dac_total,
            self.node_len,
            self.pin_total,
        );
    }

    /// Looks up a discovered or previously overridden Pin Complex by `nid`.
    pub fn find_pin(&self, nid: u8) -> Option<HdaPinRoute> {
        let n = self.pin_len as usize;
        for p in &self.pins[..n] {
            if p.nid == nid {
                return Some(*p);
            }
        }
        None
    }

    /// Validates `ov` against discovered connection-list bounds (unless `ov.force_mux`
    /// is set) and updates this in-memory topology snapshot, returning the updated
    /// [`HdaPinRoute`] on success.
    pub fn validate_and_apply_pin_override(
        &mut self,
        ov: HdaPinOverride,
    ) -> Result<HdaPinRoute, &'static str> {
        if !(0x02..=0x7f).contains(&ov.nid) {
            return Err("nid_out_of_range_0x02_to_0x7f");
        }
        if self.active_afg_nid != 0 && ov.nid == self.active_afg_nid {
            return Err("cannot_override_afg_root_nid");
        }
        if let Some(idx) = ov.mux_idx {
            if idx >= 16 {
                return Err("mux_index_out_of_range_0_to_15");
            }
        }

        let n_pins = self.pin_len as usize;
        for pin in &mut self.pins[..n_pins] {
            if pin.nid == ov.nid {
                if let Some(idx) = ov.mux_idx {
                    if !ov.force_mux && pin.conn_len > 0 && idx >= pin.conn_len {
                        return Err("mux_index_exceeds_conn_len_use_force");
                    }
                    pin.selected_idx = Some(idx);
                    pin.selected_nid = if (idx as usize) < (pin.conn_len as usize) {
                        Some(pin.conn[idx as usize])
                    } else {
                        None
                    };
                    pin.path_kind = HdaMuxPathKind::ManualOverride;
                }
                if let Some(ctl) = ov.pin_ctl {
                    pin.pin_ctl = ctl;
                }
                if let Some(eapd) = ov.eapd_byte {
                    pin.eapd_byte = eapd;
                }
                if let Some(unmute) = ov.out_amp_unmute {
                    pin.out_amp_muted = !unmute;
                } else if let Some(ctl) = ov.pin_ctl {
                    if (ctl & 0xc0) != 0 {
                        pin.out_amp_muted = false;
                    }
                }
                pin.overridden = true;
                return Ok(*pin);
            }
        }

        // Check if `ov.nid` matches an Audio Selector (`0x3`) in `self.nodes`
        let mut inherited_conn = [0u8; MAX_HDA_NODE_CONNS];
        let mut inherited_conn_len = 0u8;
        let mut resolved_sel_nid = None;
        let n_nodes = self.node_len as usize;
        for node in &mut self.nodes[..n_nodes] {
            if node.nid == ov.nid {
                if let Some(idx) = ov.mux_idx {
                    if !ov.force_mux && node.conn_len > 0 && idx >= node.conn_len {
                        return Err("mux_index_exceeds_conn_len_use_force");
                    }
                    if node.is_selector {
                        node.selected_idx = Some(idx);
                        node.selected_nid = if (idx as usize) < (node.conn_len as usize) {
                            Some(node.conn[idx as usize])
                        } else {
                            None
                        };
                    }
                    if (idx as usize) < (node.conn_len as usize) {
                        resolved_sel_nid = Some(node.conn[idx as usize]);
                    }
                }
                inherited_conn = node.conn;
                inherited_conn_len = node.conn_len;
                break;
            }
        }

        // Allow waking/routing vendor-hidden or unadvertised Pin Complexes / Selectors!
        let new_route = HdaPinRoute {
            nid: ov.nid,
            def_cfg: 0x00f0_0000, // `other` device until probed
            pin_cap: 0,
            pin_ctl: ov.pin_ctl.unwrap_or(HDA_PIN_CTL_OUT_HP),
            eapd_byte: ov.eapd_byte.unwrap_or(HDA_EAPD_ENABLE),
            out_amp_muted: !ov.out_amp_unmute.unwrap_or(true),
            overridden: true,
            selected_idx: ov.mux_idx,
            selected_nid: resolved_sel_nid,
            path_kind: HdaMuxPathKind::ManualOverride,
            conn_len: inherited_conn_len,
            conn: inherited_conn,
        };
        if (self.pin_len as usize) < MAX_HDA_DUMP_PINS {
            self.pins[self.pin_len as usize] = new_route;
            self.pin_len += 1;
            self.pin_total = self.pin_total.saturating_add(1);
        }
        Ok(new_route)
    }
}

/// `lspci`-compatible `SSSS:BB:DD.F` formatter for [`PciBdf`].
#[derive(Clone, Copy, Debug)]
pub struct FmtPciBdf(pub PciBdf);

impl fmt::Display for FmtPciBdf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04x}:{:02x}:{:02x}.{:x}",
            self.0.segment, self.0.bus, self.0.device, self.0.function
        )
    }
}

fn write_nid_slice(nids: &[u8], out: &mut dyn FmtWrite) {
    let _ = out.write_str("[");
    for (i, &nid) in nids.iter().enumerate() {
        if i > 0 {
            let _ = out.write_str(",");
        }
        let _ = write!(out, "{:#04x}", nid);
    }
    let _ = out.write_str("]");
}

/// Audio DMA lives outside all four NIC windows.
pub const HDA_IOVA_BASE: u64 = AUX_DMA_IOVA_BASE;
/// Page 0: `CORB` (`0x000..0x400`) + `RIRB` (`0x800..0x1000`) (`ReadWrite`).
/// Page 1 stores descriptors. Pages 2 onward store stereo PCM.
pub const HDA_DMA_PAGES: usize = 2 + HDA_RING_BYTES / PAGE_SIZE;
const _: () = assert!(
    HDA_PERIOD_COUNT.is_power_of_two()
        && HDA_RING_BYTES % PAGE_SIZE == 0
        && HDA_PERIOD_COUNT * 16 <= PAGE_SIZE
);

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

/// Stop every HDA stream and both verb rings, disable position reports and
/// leave the link in reset. Works even if prepare() returned no controller.
///
/// # Safety
/// Caller owns a live, decoded HDA BAR0 of at least 16 KiB, with no concurrent
/// register access. This is terminal for any controller referencing this BAR.
#[cfg(feature = "l14")]
pub unsafe fn quiesce_hda(bar: usize, mut delay: impl FnMut(u64)) -> bool {
    // SAFETY: all offsets are within the caller's BAR, including every SD.
    unsafe {
        let r8 = |off: usize| read_volatile((bar + off) as *const u8);
        let r32 = |off: usize| read_volatile((bar + off) as *const u32);
        let w8 = |off: usize| write_volatile((bar + off) as *mut u8, 0);
        let w32 = |off: usize| write_volatile((bar + off) as *mut u32, 0);
        let caps = read_volatile((bar + REG_GCAP) as *const u16);
        let count = usize::from((caps >> 12) + ((caps >> 8) & 15) + ((caps >> 3) & 31));
        if caps == u16::MAX || count == 0 || count > 30 {
            return false;
        }
        w32(REG_INTCTL);
        for n in 0..count {
            w8(0x80 + n * 0x20 + SD_CTL_BYTE0);
        }
        w8(REG_CORBCTL);
        w8(REG_RIRBCTL);
        w32(REG_DPLBASE);
        let idle = || {
            (0..count).all(|n| r8(0x80 + n * 0x20 + SD_CTL_BYTE0) & 2 == 0)
                && r8(REG_CORBCTL) & 2 == 0
                && r8(REG_RIRBCTL) & 2 == 0
                && r32(REG_DPLBASE) & 1 == 0
        };
        for _ in 0..200 {
            if idle() {
                break;
            }
            delay(5);
        }
        // Reset is also the fallback for a stream that missed its stop deadline.
        w32(REG_GCTL);
        for _ in 0..1000 {
            if r32(REG_GCTL) & 1 == 0 && idle() {
                delay(200);
                return r32(REG_GCTL) & 1 == 0 && idle();
            }
            delay(5);
        }
        false
    }
}

#[cfg(all(test, feature = "l14"))]
#[test]
fn shutdown_covers_all_streams_and_rejects_stuck_reset() {
    let mut regs = [0u32; 4096];
    let bar = regs.as_mut_ptr() as usize;
    regs[0] = 0x1108;
    for off in [
        0x80,
        0xa0,
        0xc0,
        REG_CORBCTL,
        REG_RIRBCTL,
        REG_DPLBASE,
        REG_GCTL,
    ] {
        regs[off / 4] = 3;
    }
    assert!(unsafe { quiesce_hda(bar, |_| {}) });
    for off in [
        0x80,
        0xa0,
        0xc0,
        REG_CORBCTL,
        REG_RIRBCTL,
        REG_DPLBASE,
        REG_GCTL,
    ] {
        assert_eq!(regs[off / 4], 0);
    }
    for (offset, value) in [
        (REG_GCTL, 1u32),
        (REG_CORBCTL, 2),
        (REG_RIRBCTL, 2),
        (REG_DPLBASE, 1),
        (0x80, 2),
    ] {
        let mut waited = 0;
        assert!(!unsafe {
            quiesce_hda(bar, |us| {
                waited += us;
                write_volatile((bar + offset) as *mut u32, value)
            })
        });
        assert!(waited <= 6200);
    }
    unsafe { write_volatile(bar as *mut u32, 0xffff) };
    assert!(!unsafe { quiesce_hda(bar, |_| {}) });
}

/// 16-byte Intel HDA Buffer Descriptor List (`BDL`) entry (Rev 1.0a §3.6.3).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BdlEntry {
    pub addr: u64,
    pub length_bytes: u32,
    pub flags: u32,
}

const _: [(); 16] = [(); core::mem::size_of::<BdlEntry>()];

/// Physical and DMA/IOVA layout of the Intel HDA DMA region.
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
    /// - Page 2 onward (`PCM` output ring): `ReadOnly` (controller only reads outbound audio!).
    #[inline]
    pub const fn page_mapping(&self, page_idx: usize) -> (u64, u64, DmaPerm) {
        let off = (page_idx as u64) * (PAGE_SIZE as u64);
        let perm = match page_idx {
            0 => DmaPerm::ReadWrite,
            n if n < HDA_DMA_PAGES => DmaPerm::ReadOnly,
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

/// Scans `mcfg` across `[start_bus..=end_bus]` for the highest-priority Type-0
/// PCIe Intel/AMD HD Audio controller according to [`classify_hda_pci_role`],
/// recording every candidate audio BDF into `report` for `CODEC` / `HDA_DUMP` inspection.
///
/// # Safety
/// `mcfg.ecam_base_phys` must point to the identity-mapped PCIe ECAM window.
pub unsafe fn scan_ecam_for_hda_with_report(
    mcfg: McfgRegion,
    report: &mut HdaPciScanReport,
) -> Option<DiscoveredHda> {
    *report = HdaPciScanReport::empty();
    let mut best: Option<(u8, DiscoveredHda)> = None;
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

                if (hdr_type & 0x7f) == 0x00 {
                    if let Some(role) = classify_hda_pci_role(vendor, device, base_class, sub_class)
                    {
                        let prio = role.priority();
                        // SAFETY: Reading BAR0 (and BAR1 if 64-bit) of Type-0 header.
                        let bar0_lo = unsafe { read_volatile((fn_phys + 0x10) as *const u32) };
                        let bar0_phys = if (bar0_lo & 0x1) == 0 {
                            let is_64 = ((bar0_lo >> 1) & 0x3) == 0x2;
                            let bar0_hi = if is_64 {
                                unsafe { read_volatile((fn_phys + 0x14) as *const u32) as u64 }
                            } else {
                                0u64
                            };
                            (bar0_hi << 32) | ((bar0_lo & 0xffff_fff0) as u64)
                        } else {
                            0u64
                        };
                        report.record_candidate(HdaPciCandidate {
                            bdf,
                            vendor_id: vendor,
                            device_id: device,
                            base_class,
                            sub_class,
                            bar0_phys,
                            role,
                            priority: prio,
                            selected: false,
                        });
                        let beats_current = match best {
                            Some((cur_p, _)) => prio > cur_p,
                            None => true,
                        };
                        if beats_current && bar0_phys != 0 {
                            best = Some((
                                prio,
                                DiscoveredHda {
                                    bdf,
                                    vendor_id: vendor,
                                    device_id: device,
                                    bar0_phys,
                                    ecam_fn_phys: fn_phys,
                                },
                            ));
                        }
                    }
                }
                if func == 0 && (hdr_type & 0x80) == 0 {
                    break;
                }
            }
        }
    }
    if let Some((_, winner)) = best {
        report.mark_selected(winner.bdf, winner.bar0_phys);
        Some(winner)
    } else {
        None
    }
}

/// Scans `mcfg` across `[start_bus..=end_bus]` for the highest-priority Type-0
/// PCIe Intel/AMD HD Audio controller according to [`hda_pci_controller_priority`],
/// preferring analog PCH/FCH `0403` controllers over GPU HDMI/DP `0403` functions.
///
/// # Safety
/// `mcfg.ecam_base_phys` must point to the identity-mapped PCIe ECAM window.
pub unsafe fn scan_ecam_for_hda(mcfg: McfgRegion) -> Option<DiscoveredHda> {
    let mut unused = HdaPciScanReport::empty();
    // SAFETY: Forwarded from caller.
    unsafe { scan_ecam_for_hda_with_report(mcfg, &mut unused) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdaError {
    NoOutputStreams,
    ResetTimeout,
    NoCodecPresent,
    CorbRirbTimeout,
    NoDacFound,
}

// Initial AMD scope: Realtek analog HD Audio or the emulated QEMU output codec.
// Do not configure an unknown link partner or a failed vendor-ID read.
fn amd_codec(id: u32) -> bool {
    matches!(id, 0x10ec_0001..=0x10ec_fffe | 0x1af4_0012)
}

// Require an external line-out or headphone jack with a known analog route.
// Do not use an unconnected pin, internal speakers, a microphone or fallback index 0.
fn amd_output(config: u32, route: Option<(usize, u8, HdaMuxPathKind)>) -> bool {
    config != 0
        && config >> 30 == 0
        && matches!((config >> 20) & 15, 0 | 2)
        && matches!(
            route,
            Some((
                _,
                _,
                HdaMuxPathKind::DirectAnalogDac | HdaMuxPathKind::DacFedNode
            ))
        )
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
    afg_out_amp_cap: u32,
    afg_in_amp_cap: u32,
    topology: HdaTopologyReport,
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
    /// Stream Tag `1`, pre-zeros the cyclic `BDL` ring, and starts
    /// Output Stream `0` (`0x80 + ISS * 0x20`).
    ///
    /// # Safety
    /// `bar0` must point to the mapped 16 KiB HDA MMIO BAR with PCI Bus Master
    /// enabled, and `dma` must point to `HDA_DMA_PAGES` exclusively-owned
    /// 4 KiB physical pages mapped at `dma.dma_base`.
    pub unsafe fn init(
        bar0: usize,
        dma: HdaDmaLayout,
        delay_us: impl FnMut(u64),
    ) -> Result<Self, HdaError> {
        // SAFETY: same mapping and lifetime requirements as prepare().
        let mut ctl = unsafe { Self::prepare(bar0, dma, delay_us)? };
        ctl.start_output();
        Ok(ctl)
    }

    /// Configure the codec and prefill the silent ring. The USB tracker must
    /// finish slow firmware file operations before starting the playback clock.
    ///
    /// # Safety
    /// Same mapped BAR, bus mastering and exclusive DMA pages as init().
    pub unsafe fn prepare(
        bar0: usize,
        dma: HdaDmaLayout,
        delay_us: impl FnMut(u64),
    ) -> Result<Self, HdaError> {
        // SAFETY: forwarded from caller.
        unsafe { Self::prepare_for_controller(bar0, dma, None, delay_us) }
    }

    /// Apply controller-specific analog routing for a validated workstation lease.
    ///
    /// # Safety
    /// Same mapping and lifetime requirements as prepare(). The candidate must
    /// correspond to the claimed PCI function.
    pub unsafe fn prepare_for_controller(
        bar0: usize,
        dma: HdaDmaLayout,
        candidate: Option<&HdaPciCandidate>,
        mut delay_us: impl FnMut(u64),
    ) -> Result<Self, HdaError> {
        let amd = candidate.is_some_and(HdaPciCandidate::amd_analog);
        // Zero all DMA pages before touching hardware pointers.
        // SAFETY: Caller guarantees HDA_DMA_PAGES contiguous 4 KiB physical pages at `dma.phys_base`.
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
            afg_out_amp_cap: 0,
            afg_in_amp_cap: 0,
            topology: HdaTopologyReport::empty(),
        };
        ctl.topology.controller_bar0 = bar0 as u64;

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

        // 3. Probe all codecs present in STATESTS so `CODEC` / `HDA_DUMP` captures
        //    every link partner (both analog and HDMI), then configure the first valid
        //    analog/PCM codec before falling back to HDMI/DisplayPort codecs.
        ctl.topology.statests_mask = statests;
        for cad in 0..15u8 {
            if (statests & (1u16 << cad)) == 0 {
                continue;
            }
            // SAFETY: CORB/RIRB initialized and running; `0xF00_00` VendorId, `0xF00_02` RevisionId.
            let vd = unsafe { ctl.cmd(cad, 0, 0xf0000, &mut delay_us) }.unwrap_or(0);
            let rev = unsafe { ctl.cmd(cad, 0, 0xf0002, &mut delay_us) }.unwrap_or(0);
            let slot = ctl.topology.codec_count as usize;
            if slot < MAX_HDA_CODECS {
                ctl.topology.codecs[slot] = HdaCodecEntry {
                    cad,
                    vendor_device_id: vd,
                    revision_id: rev,
                    subsystem_id: 0,
                    afg_nid: 0,
                    is_hdmi: is_display_hdmi_codec_id(vd),
                    selected: false,
                };
                ctl.topology.codec_count += 1;
            }
        }

        let mut configured = false;
        for allow_hdmi in [false, true] {
            let n_cod = ctl.topology.codec_count as usize;
            for c_idx in 0..n_cod {
                let entry = ctl.topology.codecs[c_idx];
                if entry.is_hdmi != allow_hdmi || (amd && !amd_codec(entry.vendor_device_id)) {
                    continue;
                }
                // SAFETY: CORB/RIRB initialized and running.
                if unsafe {
                    ctl.configure_codec_afg(
                        entry.cad,
                        entry.vendor_device_id,
                        c_idx,
                        amd,
                        &mut delay_us,
                    )
                }
                .is_ok()
                {
                    ctl.codec_cad = entry.cad;
                    ctl.topology.codecs[c_idx].selected = true;
                    configured = true;
                    break;
                }
            }
            if configured {
                break;
            }
        }
        if !configured {
            return Err(HdaError::NoDacFound);
        }

        // 4. Populate the cyclic BDL in Page 1 pointing at PCM segments from Page 2 onward.
        let bdl_ptr = ctl.dma.bdl_phys() as *mut BdlEntry;
        for idx in 0..HDA_PERIOD_COUNT {
            let seg_dma = ctl.dma.period_dma(idx).unwrap_or(ctl.dma.pcm_ring_dma());
            // SAFETY: `bdl_ptr` points to Page 1 (`4096 B` >= `HDA_PERIOD_COUNT * 16 B`).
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

        // 5. Reset Output Stream 0 (`out_sd_base`), program CBL/LVI/FMT/BDPL/BDPU.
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
        }

        Ok(ctl)
    }

    /// Begin polling a freshly prepared output stream.
    pub fn start_output(&mut self) {
        // SAFETY: prepare validated the stream descriptor and DMA mapping.
        unsafe {
            self.clock = WalclkClock::new(self.r32(REG_WALCLK));
            self.w8(self.out_sd_base + SD_CTL_BYTE0, 0x02);
        }
    }

    /// Snapshot the hardware cursor and status before stopping the output.
    /// Keep the common buffer mapped until firmware shutdown.
    #[cfg(feature = "l14")]
    pub fn stop_output(&mut self) -> (u32, u8) {
        // SAFETY: the same output descriptor remains mapped for this session.
        unsafe {
            let sd = self.out_sd_base;
            let state = (self.r32(sd + SD_LPIB), self.r8(sd + SD_STS));
            self.w8(sd + SD_CTL_BYTE0, 0);
            state
        }
    }

    /// Pause a silent cyclic stream without resetting its buffer or cursor.
    #[cfg(feature = "l14")]
    pub fn pause_for_usb(&mut self) -> bool {
        self.stop_output();
        let ctl = self.out_sd_base + SD_CTL_BYTE0;
        let start = self.poll_clock_us();
        // SAFETY: same mapped stream descriptor as stop_output.
        for _ in 0..10_000 {
            if unsafe { self.r8(ctl) } & 2 == 0 {
                return true;
            }
            if self.poll_clock_us().saturating_sub(start) >= 1000 {
                return false;
            }
        }
        false
    }

    #[cfg(feature = "l14")]
    pub fn resume_after_usb(&mut self) {
        // WALCLK keeps running while DMA is stopped. Preserve elapsed wall time
        // but exclude the paused interval from the next ring wrap estimate.
        unsafe {
            self.clock.sample(self.r32(REG_WALCLK));
            self.w8(self.out_sd_base + SD_CTL_BYTE0, 2);
        }
    }

    /// Drive and verify the HP jack independently of stream RUN and PCM gain.
    #[cfg(feature = "l14")]
    pub fn hp15_output(&mut self, open: bool, mut delay: impl FnMut(u64)) -> Result<(), HdaError> {
        let t = &self.topology;
        if !hp15_headphones(t.active_vendor_device_id, t.active_subsystem_id) {
            return Err(HdaError::NoDacFound);
        }
        let slot = t.pins[..t.pin_len as usize]
            .iter()
            .position(|p| p.nid == 0x21)
            .ok_or(HdaError::NoDacFound)?;
        // SAFETY: command DMA remains running independently of playback DMA.
        let mut send = |nid, verb| unsafe { self.cmd(self.codec_cad, nid, verb, &mut delay) };
        if let Err(e) = hp15_gate(open, &mut send) {
            if open {
                let _ = hp15_gate(false, send);
            }
            return Err(e);
        }
        self.topology.pins[slot].pin_ctl = if open { 0xc0 } else { 0 };
        self.topology.pins[slot].out_amp_muted = !open;
        Ok(())
    }

    /// Select one of the two wired playback mixers while the tracker is stopped.
    #[cfg(feature = "l14")]
    pub fn hp15_select(
        &mut self,
        second: bool,
        mut delay: impl FnMut(u64),
    ) -> Result<(), HdaError> {
        let t = &self.topology;
        if !hp15_headphones(t.active_vendor_device_id, t.active_subsystem_id) {
            return Err(HdaError::NoDacFound);
        }
        let slot = t.pins[..t.pin_len as usize]
            .iter()
            .position(|p| p.nid == 0x21 && p.conn_len == 2 && p.conn[..2] == [0x0c, 0x0d])
            .ok_or(HdaError::NoDacFound)?;
        let index = u32::from(second);
        let cad = self.codec_cad;
        // SAFETY: codec command rings remain live. Mute before switching.
        unsafe {
            self.cmd(cad, 0x21, 0x3b080, &mut delay)?;
            self.cmd(cad, 0x21, 0x70100 | index, &mut delay)?;
            if self.cmd(cad, 0x21, 0xf0100, &mut delay)? != index {
                return Err(HdaError::NoDacFound);
            }
            // Stay muted until the monitor explicitly opens the jack.
        }
        let pin = &mut self.topology.pins[slot];
        pin.selected_idx = Some(index as u8);
        pin.selected_nid = Some(pin.conn[index as usize]);
        Ok(())
    }

    /// Read the HP headphone path after setup. Use only standard get
    /// verbs on the known codec. Bit 31 of pin sense indicates presence.
    #[cfg(feature = "l14")]
    pub fn hp15_readback(&mut self, mut delay: impl FnMut(u64)) -> Result<[u32; 12], HdaError> {
        let t = &self.topology;
        if !hp15_headphones(t.active_vendor_device_id, t.active_subsystem_id)
            || t.find_pin(0x21).and_then(|p| p.selected_nid) != Some(0x0c)
        {
            return Err(HdaError::NoDacFound);
        }
        let mut values = [0; 12];
        let verbs = [
            (0x21, 0xf0900),
            (0x21, 0xf0100),
            (0x21, 0xf0700),
            (0x14, 0xf0700),
            (0x02, 0xf0600),
            (0x02, 0xa0000),
            (0x02, 0xba000),
            (0x02, 0xb8000), // DAC L/R output
            (0x0c, 0xb2000),
            (0x0c, 0xb0000), // mixer input 0
            (0x21, 0xba000),
            (0x21, 0xb8000), // headphone L/R output
        ];
        for (value, (nid, verb)) in values.iter_mut().zip(verbs) {
            // SAFETY: command DMA remains live and the caller owns this codec.
            *value = unsafe { self.cmd(self.codec_cad, nid, verb, &mut delay)? };
        }
        Ok(values)
    }

    /// Read back the codec's output enables separately from the requested route.
    #[cfg(feature = "l14")]
    pub fn read_pin_enables(
        &mut self,
        pin: HdaPinRoute,
        mut delay: impl FnMut(u64),
    ) -> (Option<u8>, Option<u8>) {
        // SAFETY: prepare left the command and response rings running.
        unsafe {
            let ctl = self
                .cmd(self.codec_cad, pin.nid, 0xf0700, &mut delay)
                .ok()
                .map(|v| v as u8);
            let eapd = if pin.pin_cap & (1 << 16) != 0 {
                self.cmd(self.codec_cad, pin.nid, 0xf0c00, &mut delay)
                    .ok()
                    .map(|v| v as u8)
            } else {
                None
            };
            (ctl, eapd)
        }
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

    unsafe fn unity_in_amp_gain(
        &mut self,
        cad: u8,
        nid: u8,
        afg_in_amp_cap: u32,
        delay_us: &mut impl FnMut(u64),
    ) -> u32 {
        // HDA Spec §7.3.4.10: Input Amp Capabilities (0xF00_0D) bits 6:0 hold the exact 0.0 dB step index.
        // SAFETY: Forwarded from `configure_codec_afg`.
        let cap = unsafe { self.cmd(cad, nid, 0xf000d, delay_us) }.unwrap_or(0);
        let eff = if cap != 0 { cap } else { afg_in_amp_cap };
        eff & 0x7f
    }

    unsafe fn read_widget_conn_list(
        &mut self,
        cad: u8,
        nid: u8,
        out: &mut [u8; 16],
        delay_us: &mut impl FnMut(u64),
    ) -> usize {
        // HDA Spec §7.3.4.11 (`Connection List Length = 0xF00_0E`) & §7.3.3.3 (`Get Connection List Entry = 0xF02_xx`).
        // SAFETY: CORB/RIRB live.
        let clen = match unsafe { self.cmd(cad, nid, 0xf000e, delay_us) } {
            Ok(v) => v,
            Err(_) => return 0,
        };
        let long_form = (clen & 0x80) != 0;
        let raw_count = (clen & 0x7f) as usize;
        if raw_count == 0 {
            return 0;
        }
        let mut total = 0usize;
        if !long_form {
            let mut prev = None;
            let mut offset = 0usize;
            while offset < raw_count && total < out.len() {
                let dw = match unsafe { self.cmd(cad, nid, 0xf0200 | (offset as u32), delay_us) } {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let (n, next_prev) = unpack_short_conn_list_dword(dw, prev, &mut out[total..]);
                if n == 0 {
                    break;
                }
                total += n;
                prev = next_prev;
                offset += 4;
            }
        } else {
            let mut offset = 0usize;
            while offset < raw_count && total < out.len() {
                let dw = match unsafe { self.cmd(cad, nid, 0xf0200 | (offset as u32), delay_us) } {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let n0 = (dw & 0x00ff) as u8;
                let n1 = ((dw >> 16) & 0x00ff) as u8;
                if n0 != 0 {
                    out[total] = n0;
                    total += 1;
                }
                if offset + 1 < raw_count && total < out.len() && n1 != 0 {
                    out[total] = n1;
                    total += 1;
                }
                offset += 2;
            }
        }
        total
    }

    unsafe fn configure_codec_afg(
        &mut self,
        cad: u8,
        vendor_device_id: u32,
        codec_slot: usize,
        amd: bool,
        delay_us: &mut impl FnMut(u64),
    ) -> Result<(), HdaError> {
        #[derive(Clone, Copy)]
        struct WidgetInfo {
            nid: u8,
            wcap: u32,
        }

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
        let subsys_id = unsafe { self.cmd(cad, afg_nid, 0xf2000, delay_us) }.unwrap_or(0);
        if codec_slot < MAX_HDA_CODECS {
            self.topology.codecs[codec_slot].afg_nid = afg_nid;
            self.topology.codecs[codec_slot].subsystem_id = subsys_id;
        }

        let jack_only = hp15_headphones(vendor_device_id, subsys_id);
        if amd && jack_only {
            return Err(HdaError::NoDacFound);
        }
        // Power AFG to D0 (`SET_POWER_STATE = 0x705_00`), assert AFG-level external
        // amplifier power (`SET_EAPD_BTLENABLE = 0x70C_02`), and query default Output/Input Amp Caps.
        // SAFETY: CORB/RIRB live.
        let _ = unsafe { self.cmd(cad, afg_nid, 0x70500, delay_us) };
        if !jack_only && !amd {
            let _ = unsafe { self.cmd(cad, afg_nid, 0x70c02, delay_us) };
        }
        delay_us(if jack_only { 10_000 } else { 100 });
        let afg_amp_cap = unsafe { self.cmd(cad, afg_nid, 0xf0012, delay_us) }.unwrap_or(0);
        let afg_in_amp_cap = unsafe { self.cmd(cad, afg_nid, 0xf000d, delay_us) }.unwrap_or(0);
        let widgets = unsafe { self.cmd(cad, afg_nid, 0xf0004, delay_us)? };
        let w_start = ((widgets >> 16) & 0xff) as u8;
        let w_count = (widgets & 0xff) as u8;

        let mut discovered = [WidgetInfo { nid: 0, wcap: 0 }; 96];
        let mut disc_n = 0usize;
        let mut analog_dac_mask = [0u64; 4];
        let mut dac_fed_mask = [0u64; 4];
        let mut dacs = 0u8;
        let mut pins = 0u8;

        let mut dump_dacs = [HdaDacNode::empty(); MAX_HDA_DUMP_DACS];
        let mut dump_dac_len = 0usize;
        let mut dump_nodes = [HdaRouteNode::empty(); MAX_HDA_DUMP_NODES];
        let mut dump_node_len = 0usize;
        let mut dump_pins = [HdaPinRoute::empty(); MAX_HDA_DUMP_PINS];
        let mut dump_pin_len = 0usize;

        // Pass 1: Power all widgets to D0 and configure all Audio Output DACs (`wtype == 0x0`).
        for i in 0..w_count {
            let nid = w_start.wrapping_add(i);
            // SAFETY: Querying Audio Widget Capabilities (`0xF00_09`).
            let wcap = match unsafe { self.cmd(cad, nid, 0xf0009, delay_us) } {
                Ok(v) => v,
                Err(_) => continue,
            };
            if amd && (wcap & 0x0200 != 0 || (wcap >> 20 & 15 == 0 && wcap & 1 == 0)) {
                // Never include digital widgets or mono converters in the AMD route graph.
                continue;
            }
            if disc_n < discovered.len() {
                discovered[disc_n] = WidgetInfo { nid, wcap };
                disc_n += 1;
            }
            let wtype = ((wcap >> 20) & 0x0f) as u8;
            let out_amp = (wcap & 0x0004) != 0;
            let digital = (wcap & 0x0200) != 0;
            let pwr_cap = (wcap & 0x0400) != 0;

            if pwr_cap {
                let _ = unsafe { self.cmd(cad, nid, 0x70500, delay_us) };
            }
            if wtype == 0x0 {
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
                let amp_step = if out_amp {
                    let gain = unsafe { self.unity_out_amp_gain(cad, nid, afg_amp_cap, delay_us) };
                    let _ = unsafe { self.cmd(cad, nid, 0x3b000 | gain, delay_us) };
                    Some(gain as u8)
                } else {
                    None
                };
                if !digital {
                    nid_mask_set(&mut analog_dac_mask, nid);
                }
                nid_mask_set(&mut dac_fed_mask, nid);
                if dump_dac_len < MAX_HDA_DUMP_DACS {
                    dump_dacs[dump_dac_len] = HdaDacNode {
                        nid,
                        digital,
                        stream_tag: HDA_OUTPUT_STREAM_TAG,
                        format: HDA_FMT_48K_16BIT_STEREO,
                        out_amp_0db_step: amp_step,
                    };
                    dump_dac_len += 1;
                }
                dacs = dacs.saturating_add(1);
            }
        }

        if dacs == 0 {
            return Err(HdaError::NoDacFound);
        }

        // Pass 2 (2 hops for `DAC -> Selector -> Mixer` or `DAC -> Mixer -> Selector` topologies):
        // configure Audio Mixers (`0x2`) and Audio Selectors (`0x3`) and propagate `dac_fed_mask`.
        for hop in 0..2u8 {
            for item in &discovered[..disc_n] {
                let nid = item.nid;
                let wcap = item.wcap;
                let wtype = ((wcap >> 20) & 0x0f) as u8;
                if !matches!(wtype, 0x2 | 0x3) {
                    continue;
                }
                let out_amp = (wcap & 0x0004) != 0;
                let in_amp = (wcap & 0x0002) != 0;
                let has_conn = (wcap & 0x0100) != 0;

                let mut conn = [0u8; 16];
                let conn_len = if has_conn {
                    unsafe { self.read_widget_conn_list(cad, nid, &mut conn, delay_us) }
                } else {
                    0
                };
                let mut sel_pair: Option<(u8, u8)> = None;

                if wtype == 0x3 {
                    // Audio Selector (`0x3`): route mux to analog DAC or DAC-fed mixer!
                    if let Some((sel_idx, target_nid, _)) = choose_best_connection_route(
                        &conn[..conn_len],
                        &analog_dac_mask,
                        &dac_fed_mask,
                    ) {
                        if amd && !nid_mask_contains(&dac_fed_mask, target_nid) {
                            continue;
                        }
                        sel_pair = Some((sel_idx as u8, target_nid));
                        let _ = unsafe { self.cmd(cad, nid, 0x70100 | (sel_idx as u32), delay_us) };
                        if nid_mask_contains(&dac_fed_mask, target_nid) {
                            nid_mask_set(&mut dac_fed_mask, nid);
                        }
                        if hop == 1 && in_amp {
                            let in_gain = unsafe {
                                self.unity_in_amp_gain(cad, nid, afg_in_amp_cap, delay_us)
                            };
                            let _ = unsafe {
                                self.cmd(
                                    cad,
                                    nid,
                                    0x37000 | ((sel_idx as u32) << 8) | in_gain,
                                    delay_us,
                                )
                            };
                        }
                    } else if !amd && hop == 1 && in_amp {
                        let in_gain =
                            unsafe { self.unity_in_amp_gain(cad, nid, afg_in_amp_cap, delay_us) };
                        let _ = unsafe { self.cmd(cad, nid, 0x37000 | in_gain, delay_us) };
                    }
                } else {
                    // Audio Mixer (`0x2`): sums inputs; mark DAC-fed if any input reaches a DAC.
                    for &src_nid in &conn[..conn_len] {
                        if nid_mask_contains(&dac_fed_mask, src_nid) {
                            nid_mask_set(&mut dac_fed_mask, nid);
                        }
                    }
                    if hop == 1 && in_amp {
                        let in_gain =
                            unsafe { self.unity_in_amp_gain(cad, nid, afg_in_amp_cap, delay_us) };
                        let unmute_slots = if jack_only || amd {
                            conn_len.min(8)
                        } else {
                            conn_len.max(4).min(8)
                        } as u32;
                        for idx in 0..unmute_slots {
                            // Only unmute DAC-fed inputs when conn_list is known so analog mic/beep
                            // loopback inputs stay muted on laptop mixers!
                            if conn_len > 0 && (idx as usize) < conn_len {
                                let src = conn[idx as usize];
                                if !nid_mask_contains(&dac_fed_mask, src) {
                                    if jack_only {
                                        // Explicitly mute analog loopback inputs on this codec.
                                        let _ = unsafe {
                                            self.cmd(cad, nid, 0x37080 | (idx << 8), delay_us)
                                        };
                                    }
                                    continue;
                                }
                            }
                            let _ = unsafe {
                                self.cmd(cad, nid, 0x37000 | (idx << 8) | in_gain, delay_us)
                            };
                        }
                    }
                }

                if hop == 1 {
                    if out_amp {
                        let gain =
                            unsafe { self.unity_out_amp_gain(cad, nid, afg_amp_cap, delay_us) };
                        let _ = unsafe { self.cmd(cad, nid, 0x3b000 | gain, delay_us) };
                    }
                    if dump_node_len < MAX_HDA_DUMP_NODES {
                        let copy_n = conn_len.min(MAX_HDA_NODE_CONNS);
                        let mut c_arr = [0u8; MAX_HDA_NODE_CONNS];
                        c_arr[..copy_n].copy_from_slice(&conn[..copy_n]);
                        dump_nodes[dump_node_len] = HdaRouteNode {
                            nid,
                            is_selector: wtype == 0x3,
                            dac_fed: nid_mask_contains(&dac_fed_mask, nid),
                            selected_idx: sel_pair.map(|p| p.0),
                            selected_nid: sel_pair.map(|p| p.1),
                            conn_len: copy_n as u8,
                            conn: c_arr,
                        };
                        dump_node_len += 1;
                    }
                }
            }
        }

        // Pass 3: Configure output-capable Pin Complexes (`0x4`), programming their
        // `0x701` connection-select mux onto the analog DAC / DAC-fed mixer path before
        // asserting `EAPD` (`0x70C_02`) and `0xC0` (`OUT_EN | HP_EN`).
        for item in &discovered[..disc_n] {
            let nid = item.nid;
            let wcap = item.wcap;
            let wtype = ((wcap >> 20) & 0x0f) as u8;
            if wtype != 0x4 {
                continue;
            }
            let out_amp = (wcap & 0x0004) != 0;
            let in_amp = (wcap & 0x0002) != 0;
            let has_conn = (wcap & 0x0100) != 0;

            let pin_cap = unsafe { self.cmd(cad, nid, 0xf000c, delay_us) }.unwrap_or(0);
            if let Some(pin_ctl) = output_pin_widget_control(pin_cap) {
                let def_cfg = unsafe { self.cmd(cad, nid, 0xf1c00, delay_us) }.unwrap_or(0);
                if jack_only && !hp15_jack(nid, def_cfg) {
                    // Keep the fixed speaker (14) and NC outputs disabled,
                    // including during probe. Do not power the speaker amplifier.
                    unsafe {
                        self.cmd(cad, nid, 0x70700, delay_us)?;
                        if out_amp {
                            self.cmd(cad, nid, 0x3b080, delay_us)?;
                        }
                        if pin_cap & (1 << 16) != 0 {
                            self.cmd(cad, nid, 0x70c00, delay_us)?;
                        }
                    }
                    continue;
                }
                let mut conn = [0u8; 16];
                let conn_len = if has_conn {
                    unsafe { self.read_widget_conn_list(cad, nid, &mut conn, delay_us) }
                } else {
                    0
                };
                let route_opt = choose_best_connection_route(
                    &conn[..conn_len],
                    &analog_dac_mask,
                    &dac_fed_mask,
                );
                if amd && !amd_output(def_cfg, route_opt) {
                    continue;
                }
                if let Some((sel_idx, _, _)) = route_opt {
                    let _ = unsafe { self.cmd(cad, nid, 0x70100 | (sel_idx as u32), delay_us) };
                }
                if jack_only {
                    // Keep the speaker pin off and its amp muted. The codec-wide
                    // amplifier supply is controlled separately on node 14.
                    unsafe {
                        self.cmd(cad, 0x14, 0x70c02, delay_us)?;
                    }
                    // SAFETY: command DMA remains live throughout codec setup.
                    hp15_bias(
                        |node, verb, stall| unsafe { self.cmd(cad, node, verb, stall) },
                        delay_us,
                    )?;
                }
                // Bias initialization leaves the jack muted. Do not briefly
                // unmute it before the offline workstation is ready.
                let pin_ctl = if jack_only {
                    unsafe {
                        self.cmd(cad, nid, 0x70700, delay_us)?;
                        self.cmd(cad, 0x14, 0x70c00, delay_us)?;
                    }
                    0
                } else {
                    pin_ctl
                };
                let eapd = !jack_only && (!amd || pin_cap & (1 << 16) != 0);
                if eapd {
                    let _ = unsafe { self.cmd(cad, nid, 0x70c02, delay_us) };
                }
                let _ = unsafe { self.cmd(cad, nid, 0x70700 | u32::from(pin_ctl), delay_us) };
                if out_amp && !jack_only {
                    let gain = unsafe { self.unity_out_amp_gain(cad, nid, afg_amp_cap, delay_us) };
                    let _ = unsafe { self.cmd(cad, nid, 0x3b000 | gain, delay_us) };
                }
                if in_amp {
                    let in_gain =
                        unsafe { self.unity_in_amp_gain(cad, nid, afg_in_amp_cap, delay_us) };
                    match route_opt {
                        Some((sel_idx, _, _)) => {
                            let _ = unsafe {
                                self.cmd(
                                    cad,
                                    nid,
                                    0x37000 | ((sel_idx as u32) << 8) | in_gain,
                                    delay_us,
                                )
                            };
                        }
                        None => {
                            for idx in 0..2u32 {
                                let _ = unsafe {
                                    self.cmd(cad, nid, 0x37000 | (idx << 8) | in_gain, delay_us)
                                };
                            }
                        }
                    }
                }
                if dump_pin_len < MAX_HDA_DUMP_PINS {
                    let copy_n = conn_len.min(MAX_HDA_NODE_CONNS);
                    let mut c_arr = [0u8; MAX_HDA_NODE_CONNS];
                    c_arr[..copy_n].copy_from_slice(&conn[..copy_n]);
                    let (sel_i, sel_n, kind) = match route_opt {
                        Some((i, t, k)) => (Some(i as u8), Some(t), k),
                        None => (None, None, HdaMuxPathKind::FixedNoMux),
                    };
                    dump_pins[dump_pin_len] = HdaPinRoute {
                        nid,
                        def_cfg,
                        pin_cap,
                        pin_ctl,
                        eapd_byte: if eapd { HDA_EAPD_ENABLE } else { 0 },
                        out_amp_muted: jack_only,
                        overridden: false,
                        selected_idx: sel_i,
                        selected_nid: sel_n,
                        path_kind: kind,
                        conn_len: copy_n as u8,
                        conn: c_arr,
                    };
                    dump_pin_len += 1;
                }
                pins = pins.saturating_add(1);
            }
        }

        if amd && pins == 0 {
            return Err(HdaError::NoDacFound);
        }
        self.dac_count = dacs;
        self.pin_count = pins;
        self.afg_out_amp_cap = afg_amp_cap;
        self.afg_in_amp_cap = afg_in_amp_cap;
        self.topology.active_cad = cad;
        self.topology.active_afg_nid = afg_nid;
        self.topology.active_vendor_device_id = vendor_device_id;
        self.topology.active_subsystem_id = subsys_id;
        self.topology.dac_total = dacs;
        self.topology.pin_total = pins;
        self.topology.dacs = dump_dacs;
        self.topology.dac_len = dump_dac_len as u8;
        self.topology.nodes = dump_nodes;
        self.topology.node_len = dump_node_len as u8;
        self.topology.pins = dump_pins;
        self.topology.pin_len = dump_pin_len as u8;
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

    /// Attaches the boot PCI audio enumeration table (`0403` / `0401` BDFs) to this
    /// controller's [`HdaTopologyReport`] so `CODEC` / `HDA_DUMP` shows all discovered
    /// audio controllers alongside codec and pin-mux state.
    #[inline]
    pub fn set_pci_scan_report(&mut self, pci: HdaPciScanReport) {
        self.topology.pci = pci;
    }

    /// Returns the captured zero-heap PCI + codec + pin-mux topology report.
    #[inline]
    pub const fn topology(&self) -> &HdaTopologyReport {
        &self.topology
    }

    /// Programs a live [`HdaPinOverride`] onto `self.codec_cad` over `CORB`/`RIRB`
    /// (`0x705` D0 power, `0x701` mux select + `0.0 dB` selected input-amp unmute,
    /// `0x70C` EAPD/BTL latch, `0x707` Pin Widget Control, and `0x3B0xx` output-amp
    /// gain/mute) and synchronizes `self.topology`.
    ///
    /// Call right after [`Self::poll_and_fill`] when the cyclic DMA
    /// ring is full so the ~3–5 CORB verb round-trips never risk an audio underrun.
    ///
    /// # Safety
    /// `self.bar0` and `self.dma` must remain mapped and exclusively owned.
    pub unsafe fn apply_pin_override(
        &mut self,
        ov: HdaPinOverride,
        mut delay_us: impl FnMut(u64),
    ) -> Result<HdaPinRoute, HdaError> {
        let cad = self.codec_cad;
        let nid = ov.nid;

        // SAFETY: CORB/RIRB initialized and running on valid BAR0 + Page 0 DMA.
        let wcap = unsafe { self.cmd(cad, nid, 0xf0009, &mut delay_us) }.unwrap_or(0);
        let in_amp = (wcap & 0x0002) != 0;
        let out_amp = (wcap & 0x0004) != 0;
        let pwr_cap = (wcap & 0x0400) != 0;
        let wtype = ((wcap >> 20) & 0x0f) as u8;

        if pwr_cap || wcap == 0 {
            let _ = unsafe { self.cmd(cad, nid, 0x70500, &mut delay_us) };
        }

        // If targeting a previously unlisted Pin Complex, probe its `def_cfg`, `pin_cap`,
        // and `conn_list` once so subsequent `CODEC` / `HDA_DUMP` queries show real metadata!
        if wtype == 0x4
            && self.topology.find_pin(nid).is_none()
            && (self.topology.pin_len as usize) < MAX_HDA_DUMP_PINS
        {
            let pin_cap = unsafe { self.cmd(cad, nid, 0xf000c, &mut delay_us) }.unwrap_or(0);
            let def_cfg = unsafe { self.cmd(cad, nid, 0xf1c00, &mut delay_us) }.unwrap_or(0);
            let mut conn = [0u8; 16];
            let conn_len = if (wcap & 0x0100) != 0 {
                unsafe { self.read_widget_conn_list(cad, nid, &mut conn, &mut delay_us) }
            } else {
                0
            };
            let copy_n = conn_len.min(MAX_HDA_NODE_CONNS);
            let mut c_arr = [0u8; MAX_HDA_NODE_CONNS];
            c_arr[..copy_n].copy_from_slice(&conn[..copy_n]);
            let idx_slot = self.topology.pin_len as usize;
            self.topology.pins[idx_slot] = HdaPinRoute {
                nid,
                def_cfg,
                pin_cap,
                pin_ctl: ov.pin_ctl.unwrap_or(HDA_PIN_CTL_OUT_HP),
                eapd_byte: ov.eapd_byte.unwrap_or(HDA_EAPD_ENABLE),
                out_amp_muted: false,
                overridden: true,
                selected_idx: None,
                selected_nid: None,
                path_kind: HdaMuxPathKind::ManualOverride,
                conn_len: copy_n as u8,
                conn: c_arr,
            };
            self.topology.pin_len += 1;
            self.topology.pin_total = self.topology.pin_total.saturating_add(1);
        }

        if let Some(idx) = ov.mux_idx {
            let _ = unsafe { self.cmd(cad, nid, 0x70100 | u32::from(idx), &mut delay_us) };
            if in_amp {
                let in_gain =
                    unsafe { self.unity_in_amp_gain(cad, nid, self.afg_in_amp_cap, &mut delay_us) };
                let _ = unsafe {
                    self.cmd(
                        cad,
                        nid,
                        0x37000 | (u32::from(idx) << 8) | in_gain,
                        &mut delay_us,
                    )
                };
            }
        }

        if let Some(eapd) = ov.eapd_byte {
            let _ = unsafe { self.cmd(cad, nid, 0x70c00 | u32::from(eapd), &mut delay_us) };
        }

        if let Some(ctl) = ov.pin_ctl {
            let _ = unsafe { self.cmd(cad, nid, 0x70700 | u32::from(ctl), &mut delay_us) };
        }

        let eff_unmute = match ov.out_amp_unmute {
            Some(u) => Some(u),
            None => match ov.pin_ctl {
                Some(c) if (c & 0xc0) != 0 => Some(true),
                _ => None,
            },
        };
        if out_amp {
            if let Some(unmute) = eff_unmute {
                if unmute {
                    let gain = unsafe {
                        self.unity_out_amp_gain(cad, nid, self.afg_out_amp_cap, &mut delay_us)
                    };
                    let _ = unsafe { self.cmd(cad, nid, 0x3b000 | gain, &mut delay_us) };
                } else {
                    // Bit 7 (0x80) asserts output amplifier mute per HDA Rev 1.0a §7.3.3.7.
                    let _ = unsafe { self.cmd(cad, nid, 0x3b080, &mut delay_us) };
                }
            }
        }

        let forced = HdaPinOverride {
            force_mux: true,
            ..ov
        };
        Ok(self
            .topology
            .validate_and_apply_pin_override(forced)
            .unwrap_or_else(|_| HdaPinRoute::empty()))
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
                    // SAFETY: `dst_phys` points to a 256-byte period inside Page 2 onward (`4096 B`).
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
        assert_eq!(layout.page_mapping(HDA_DMA_PAGES - 1).2, DmaPerm::ReadOnly);
        assert_eq!(layout.page_mapping(HDA_DMA_PAGES).2, DmaPerm::None);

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

        // Wrap around from period 3 to period 1.
        let gap = HDA_PERIOD_COUNT - 2;
        assert_eq!(sched.observe_lpib(256, gap as u64), gap);
        assert_eq!(sched.xruns(), 0);
        for _ in 0..gap {
            sched.commit_one_period();
        }

        // One complete lap plus one additional period.
        let needed = sched.observe_lpib(512, HDA_PERIOD_COUNT as u64 + 1);
        assert_eq!(sched.xruns(), 1);
        assert_eq!(needed, HDA_PERIOD_COUNT);
    }

    #[test]
    fn network_timestamp_does_not_hide_a_dropped_dma_ring() {
        let mut clk = WalclkClock::new(0);
        let mut sched = LpibScheduler::new_prefilled();
        let ticks = (HDA_PERIOD_COUNT as u32 + 4) * 32_000;
        assert_eq!(clk.peek_us(ticks - 8), u64::from(ticks - 8) / 24);
        let (_, elapsed) = clk.sample(ticks);
        assert_eq!(elapsed, u64::from(ticks));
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

    #[cfg(feature = "l14")]
    #[test]
    fn hp15_verifies_stereo_mute_and_attempts_shutdown_after_timeout() {
        for open in [false, true] {
            let mut log = std::vec::Vec::new();
            hp15_gate(open, |n, v| {
                log.push((n, v));
                Ok(match (n, v) {
                    (0x21, 0xf0700) if open => 0xc0,
                    (0x21, 0xba000 | 0xb8000) if !open => 0x80,
                    _ => 0,
                })
            })
            .unwrap();
            let expected = if open {
                [(0x14, 0x70c02), (0x21, 0x707c0), (0x21, 0x3b000)]
            } else {
                [(0x21, 0x3b080), (0x21, 0x70700), (0x14, 0x70c00)]
            };
            assert!(log.starts_with(&expected));
        }
        for stuck in [0xba000, 0xb8000] {
            assert!(hp15_gate(false, |_, v| Ok(
                if matches!(v, 0xba000 | 0xb8000) && v != stuck {
                    0x80
                } else {
                    0
                }
            ))
            .is_err());
        }
        let mut attempted = std::vec::Vec::new();
        assert!(hp15_gate(false, |_, v| {
            attempted.push(v);
            Err(HdaError::CorbRirbTimeout)
        })
        .is_err());
        assert_eq!(attempted, [0x3b080, 0x70700, 0x70c00]);
    }

    #[test]
    fn hp15_restores_bias_before_unmuting_even_on_error() {
        for fail in [false, true] {
            let mut commands = std::vec::Vec::new();
            let mut elapsed = 0;
            let result = hp15_bias(
                |n, v, _| {
                    commands.push((n, v));
                    if fail && v == 0x70740 {
                        return Err(HdaError::CorbRirbTimeout);
                    }
                    Ok(if v == 0xc0000 { 0x1234 } else { 0 })
                },
                &mut |us| elapsed += us,
            );
            assert_eq!(result.is_err(), fail);
            assert!(commands.ends_with(&[(0x20, 0x50078), (0x20, 0x41234)]));
            assert!(commands.contains(&(0x21, 0x3b080)));
            assert_eq!(elapsed, if fail { 87_000 } else { 187_000 });
        }
    }

    #[test]
    fn hp15_route_excludes_speakers_and_nc() {
        assert_eq!(
            hp15_headphones(0x10ec0282, 0x103c21dd),
            cfg!(feature = "l14")
        );
        assert!(!hp15_headphones(0x10ec0282, 0x103c21de));
        assert!(hp15_jack(0x21, 0x03211040));
        for (n, d) in [
            (0x14, 0x90170110),
            (0x17, 0x40020008),
            (0x1b, 0x411111f0),
            (0x1e, 0x411111f0),
            (0x21, 0x43211040),
        ] {
            assert!(!hp15_jack(n, d));
        }
    }

    #[test]
    fn amd_lease_requires_exact_analog_identity() {
        let candidate = HdaPciCandidate {
            selected: true,
            vendor_id: 0x1022,
            device_id: 0x15e3,
            base_class: 4,
            sub_class: 3,
            ..HdaPciCandidate::empty()
        };
        assert!(candidate.matches_laptop_config(0x15e3_1022, 0x0403_00ff));
        for id in [0x15e3_8086, 0x15e3_1002, 0x1640_1022, 0x2668_8086] {
            assert!(!candidate.matches_laptop_config(id, 0x0403_0000));
        }
        for class in [0x0403_0100, 0x0401_0000, 0x0203_0000] {
            assert!(!candidate.matches_laptop_config(0x15e3_1022, class));
        }
        for id in [0x15e2, 0x1637, 0x1640, 0x780d, 0x2668] {
            assert!(!laptop_audio_supported(0x1022, id, 4, 3));
        }
        assert!(!laptop_audio_supported(0x1022, 0x15e3, 4, 1));
        assert!(!laptop_audio_supported(0x1002, 0x15de, 4, 3));
    }

    #[test]
    fn amd_requires_a_known_codec_and_routed_external_jack() {
        for id in [0x10ec_0256, 0x10ec_0897, 0x1af4_0012] {
            assert!(amd_codec(id));
        }
        for id in [
            0,
            u32::MAX,
            0x10ec_ffff,
            0x1002_aa01,
            0x8086_280b,
            0x10de_009a,
        ] {
            assert!(!amd_codec(id));
        }
        let direct = Some((0, 2, HdaMuxPathKind::DirectAnalogDac));
        assert!(amd_output(0x0000_4010, direct));
        assert!(amd_output(
            0x0221_4010,
            Some((0, 2, HdaMuxPathKind::DacFedNode))
        ));
        assert!(!amd_output(0x0221_4010, None));
        assert!(!amd_output(
            0x0221_4010,
            Some((0, 2, HdaMuxPathKind::FallbackIndex0))
        ));
        for config in [0, 0x4021_4010, 0x8021_4010, 0x0010_0010, 0x00a0_0010] {
            assert!(!amd_output(config, direct));
        }
    }

    #[test]
    fn usb_audio_probe_matches_hp_log_and_rejects_unrelated_devices() {
        assert!(laptop_audio_supported(0x8086, 0x0f04, 4, 3));
        assert_eq!(
            classify_hda_pci_role(0x8086, 0x0f04, 4, 3),
            Some(HdaPciRole::AnalogChipset0403)
        );
        assert!(laptop_audio_supported(0x8086, 0x2668, 4, 3));
        for id in [0x51c8, 0x51ca] {
            assert!(laptop_audio_supported(0x8086, id, 4, 1));
            assert!(laptop_audio_supported(0x8086, id, 4, 3));
        }
        assert!(!laptop_audio_supported(0x8086, 0x0f04, 4, 1));
        assert!(!laptop_audio_supported(0x8086, 0x0f04, 2, 3));
        assert!(!laptop_audio_supported(0x8086, 0x0f28, 4, 3));
        assert!(!laptop_audio_supported(0x1002, 0x0f04, 4, 3));
    }

    #[test]
    fn output_pin_control_enables_headphone_amp_0xc0_on_output_widgets() {
        // Input-only mic pin (`IN_CAP = 0x20`, `OUT_CAP = 0`): untouched.
        assert_eq!(output_pin_widget_control(0x0000_0020), None);
        // Line-out / speaker pin (`OUT_CAP = 0x10`, `HP_CAP = 0`): still drives `0xC0` (`OUT_EN | HP_EN`).
        assert_eq!(output_pin_widget_control(0x0000_0010), Some(0xc0));
        // Headphone + EAPD pin (`EAPD = 0x10000 | OUT_CAP = 0x10 | HP_CAP = 0x08`): drives `0xC0`.
        assert_eq!(
            output_pin_widget_control(0x0001_0018),
            Some(HDA_PIN_CTL_OUT_HP)
        );
        assert_eq!(
            encode_verb(0, 0x14, 0x70700 | u32::from(HDA_PIN_CTL_OUT_HP)),
            0x0147_07c0
        );
    }

    #[test]
    fn hda_pci_priority_ranks_analog_intel_and_amd_fch_above_gpu_hdmi_and_sst_fallback() {
        // Ryzen 2500U / 2700U laptop: Radeon HDMI 0403 (1002:15de) vs AMD Family 17h Analog 0403 (1022:15e3).
        let radeon_hdmi = hda_pci_controller_priority(0x1002, 0x15de, 0x04, 0x03).unwrap();
        let amd_analog = hda_pci_controller_priority(0x1022, 0x15e3, 0x04, 0x03).unwrap();
        let amd_igpu_hdmi = hda_pci_controller_priority(0x1022, 0x1640, 0x04, 0x03).unwrap();
        assert!(amd_analog > radeon_hdmi);
        assert!(amd_analog > amd_igpu_hdmi);

        // Intel Skylake/Kaby Lake PCH 0403 (8086:9d71) vs Intel SST 0401 (8086:54c8) vs NVIDIA/Arc HDMI 0403.
        let intel_pch = hda_pci_controller_priority(0x8086, 0x9d71, 0x04, 0x03).unwrap();
        let intel_sst = hda_pci_controller_priority(0x8086, 0x54c8, 0x04, 0x01).unwrap();
        let nvidia_hdmi = hda_pci_controller_priority(0x10de, 0x10f0, 0x04, 0x03).unwrap();
        let arc_hdmi = hda_pci_controller_priority(0x8086, 0x4f90, 0x04, 0x03).unwrap();
        assert!(intel_pch > intel_sst);
        assert!(intel_sst > nvidia_hdmi);
        assert_eq!(nvidia_hdmi, arc_hdmi);
        assert_eq!(
            hda_pci_controller_priority(0x8086, 0x156f, 0x02, 0x00),
            None
        );

        // Codec Vendor/Device ID HDMI vs analog classification.
        assert!(is_display_hdmi_codec_id(0x8086_280b)); // Kaby Lake HDMI
        assert!(is_display_hdmi_codec_id(0x1002_aa01)); // Radeon HDMI
        assert!(is_display_hdmi_codec_id(0x10de_0084)); // NVIDIA HDMI
        assert!(!is_display_hdmi_codec_id(0x10ec_0256)); // Realtek ALC256
        assert!(!is_display_hdmi_codec_id(0x14f1_5115)); // Conexant CX20751
        assert!(!is_display_hdmi_codec_id(0x1af4_0022)); // QEMU hda-output
    }

    #[test]
    fn connection_list_unpack_and_mux_selector_routes_pins_to_dac_fed_paths() {
        let mut unpacked = [0u8; 8];
        // Discrete short-form NIDs: [0x0b, 0x0c, 0x0d].
        let (n1, _) = unpack_short_conn_list_dword(0x000d_0c0b, None, &mut unpacked);
        assert_eq!(&unpacked[..n1], &[0x0b, 0x0c, 0x0d]);

        // Bit-7 range entry `0x02 ..= 0x05` (`0x0000_8502`).
        let (n2, _) = unpack_short_conn_list_dword(0x0000_8502, None, &mut unpacked);
        assert_eq!(&unpacked[..n2], &[0x02, 0x03, 0x04, 0x05]);

        // ThinkPad Realtek topology: NID 0x0b is Mic/Beep mixer (not DAC-fed),
        // NID 0x0c is DAC0 playback mixer (DAC-fed), NID 0x03 is direct Headphone DAC1.
        let mut analog_dacs = [0u64; 4];
        let mut dac_fed = [0u64; 4];
        nid_mask_set(&mut analog_dacs, 0x02);
        nid_mask_set(&mut analog_dacs, 0x03);
        nid_mask_set(&mut dac_fed, 0x02);
        nid_mask_set(&mut dac_fed, 0x03);
        nid_mask_set(&mut dac_fed, 0x0c);

        // Speaker pin with [0x0b (mic mixer), 0x0c (DAC0 mixer)] must skip 0x0b and pick index 1!
        assert_eq!(
            choose_best_connection_index(&[0x0b, 0x0c], &analog_dacs, &dac_fed),
            Some(1)
        );
        // Headphone pin with [0x0c (mixer), 0x03 (direct analog DAC1)] prefers direct DAC index 1!
        assert_eq!(
            choose_best_connection_index(&[0x0c, 0x03], &analog_dacs, &dac_fed),
            Some(1)
        );
        assert_eq!(encode_verb(0, 0x21, 0x70100 | 1), 0x0217_0101);
    }

    #[test]
    fn hda_topology_report_formats_multi_bdf_multi_codec_and_pin_mux_paths() {
        let mut pci = HdaPciScanReport::empty();
        let gpu_bdf = PciBdf::new(0, 0, 1, 1);
        let pch_bdf = PciBdf::new(0, 0, 31, 3);
        let gpu_role = classify_hda_pci_role(0x1002, 0x15de, 0x04, 0x03).unwrap();
        let pch_role = classify_hda_pci_role(0x8086, 0x9d71, 0x04, 0x03).unwrap();
        pci.record_candidate(HdaPciCandidate {
            bdf: gpu_bdf,
            vendor_id: 0x1002,
            device_id: 0x15de,
            base_class: 0x04,
            sub_class: 0x03,
            bar0_phys: 0xfebc_0000,
            role: gpu_role,
            priority: gpu_role.priority(),
            selected: false,
        });
        pci.record_candidate(HdaPciCandidate {
            bdf: pch_bdf,
            vendor_id: 0x8086,
            device_id: 0x9d71,
            base_class: 0x04,
            sub_class: 0x03,
            bar0_phys: 0xfebf_0000,
            role: pch_role,
            priority: pch_role.priority(),
            selected: false,
        });
        pci.mark_selected(pch_bdf, 0xfebf_0000);

        let mut topo = HdaTopologyReport::empty();
        topo.pci = pci;
        topo.controller_bar0 = 0xfebf_0000;
        topo.statests_mask = 0x0005;
        topo.active_cad = 0;
        topo.active_afg_nid = 0x01;
        topo.active_vendor_device_id = 0x10ec_0256;
        topo.active_subsystem_id = 0x17aa_225d;
        topo.dac_total = 2;
        topo.pin_total = 2;
        topo.codecs[0] = HdaCodecEntry {
            cad: 0,
            vendor_device_id: 0x10ec_0256,
            revision_id: 0x0010_0002,
            subsystem_id: 0x17aa_225d,
            afg_nid: 0x01,
            is_hdmi: false,
            selected: true,
        };
        topo.codecs[1] = HdaCodecEntry {
            cad: 2,
            vendor_device_id: 0x8086_280b,
            revision_id: 0x0010_0000,
            subsystem_id: 0x8086_0101,
            afg_nid: 0x01,
            is_hdmi: true,
            selected: false,
        };
        topo.codec_count = 2;
        topo.dacs[0] = HdaDacNode {
            nid: 0x02,
            digital: false,
            stream_tag: 1,
            format: HDA_FMT_48K_16BIT_STEREO,
            out_amp_0db_step: Some(0x57),
        };
        topo.dacs[1] = HdaDacNode {
            nid: 0x03,
            digital: false,
            stream_tag: 1,
            format: HDA_FMT_48K_16BIT_STEREO,
            out_amp_0db_step: Some(0x57),
        };
        topo.dac_len = 2;
        topo.nodes[0] = HdaRouteNode {
            nid: 0x0b,
            is_selector: false,
            dac_fed: false,
            selected_idx: None,
            selected_nid: None,
            conn_len: 2,
            conn: [0x18, 0x19, 0, 0, 0, 0, 0, 0],
        };
        topo.nodes[1] = HdaRouteNode {
            nid: 0x0c,
            is_selector: false,
            dac_fed: true,
            selected_idx: None,
            selected_nid: None,
            conn_len: 2,
            conn: [0x02, 0x0b, 0, 0, 0, 0, 0, 0],
        };
        topo.node_len = 2;
        topo.pins[0] = HdaPinRoute {
            nid: 0x14,
            def_cfg: 0x9017_0110, // fixed internal speaker
            pin_cap: 0x0001_0014,
            pin_ctl: HDA_PIN_CTL_OUT_HP,
            eapd_byte: HDA_EAPD_ENABLE,
            out_amp_muted: false,
            overridden: false,
            selected_idx: Some(1),
            selected_nid: Some(0x0c),
            path_kind: HdaMuxPathKind::DacFedNode,
            conn_len: 2,
            conn: [0x0b, 0x0c, 0, 0, 0, 0, 0, 0],
        };
        topo.pins[1] = HdaPinRoute {
            nid: 0x21,
            def_cfg: 0x0221_1020, // 3.5mm headphone jack
            pin_cap: 0x0001_001c,
            pin_ctl: HDA_PIN_CTL_OUT_HP,
            eapd_byte: HDA_EAPD_ENABLE,
            out_amp_muted: false,
            overridden: false,
            selected_idx: Some(1),
            selected_nid: Some(0x03),
            path_kind: HdaMuxPathKind::DirectAnalogDac,
            conn_len: 2,
            conn: [0x0c, 0x03, 0, 0, 0, 0, 0, 0],
        };
        topo.pin_len = 2;

        let mut dump = alloc::string::String::new();
        topo.format_dump(HdaDumpFilter::All, "HDA_DUMP", &mut dump);
        assert!(dump.contains("HDA_PCI idx=0 bdf=0000:00:01.1 id=1002:15de cls=0403 role=gpu_hdmi prio=10 bar0=0xfebc0000 sel=false"));
        assert!(dump.contains("HDA_PCI idx=1 bdf=0000:00:1f.3 id=8086:9d71 cls=0403 role=analog_pch prio=40 bar0=0xfebf0000 sel=true"));
        assert!(dump.contains("HDA_CODEC cad=0 id=10ec:0256 vendor=realtek rev=0x00100002 subsys=0x17aa225d afg=0x01 hdmi=false sel=true"));
        assert!(dump.contains("HDA_CODEC cad=2 id=8086:280b vendor=intel rev=0x00100000 subsys=0x80860101 afg=0x01 hdmi=true sel=false"));
        assert!(dump.contains("HDA_MIX nid=0x0b dac_fed=false conn=[0x18,0x19]"));
        assert!(dump.contains("HDA_MIX nid=0x0c dac_fed=true conn=[0x02,0x0b]"));
        assert!(dump.contains("HDA_PIN nid=0x14 dev=speaker port=fixed def=0x90170110 ctl=0xc0 eapd=0x02 mux=1->0x0c(dac_fed) conn=[0x0b,0x0c]"));
        assert!(dump.contains("HDA_PIN nid=0x21 dev=hp_out port=jack def=0x02211020 ctl=0xc0 eapd=0x02 mux=1->0x03(direct_dac) conn=[0x0c,0x03]"));
        assert!(dump.contains("OK HDA_DUMP pci=2/2 statests=0x0005 cad=0 id=10ec:0256 vendor=realtek afg=0x01 dacs=2 nodes=2 pins=2"));
        for line in dump.lines() {
            assert!(
                line.len() <= 112,
                "line exceeds 112-col GOP log width ({}): {}",
                line.len(),
                line
            );
        }

        let mut pins_only = alloc::string::String::new();
        topo.format_dump(HdaDumpFilter::Pins, "CODEC", &mut pins_only);
        assert!(!pins_only.contains("HDA_PCI "));
        assert!(pins_only.contains("HDA_PIN nid=0x21"));
        assert!(pins_only.contains("OK CODEC pci=2/2"));

        // Reject AFG root override and out-of-bounds mux index without FORCE, then apply override!
        assert!(topo
            .validate_and_apply_pin_override(HdaPinOverride {
                nid: 0x01,
                mux_idx: Some(0),
                force_mux: false,
                pin_ctl: None,
                eapd_byte: None,
                out_amp_unmute: None,
            })
            .is_err());
        assert!(topo
            .validate_and_apply_pin_override(HdaPinOverride {
                nid: 0x14,
                mux_idx: Some(3),
                force_mux: false,
                pin_ctl: None,
                eapd_byte: None,
                out_amp_unmute: None,
            })
            .is_err());

        let updated = topo
            .validate_and_apply_pin_override(HdaPinOverride {
                nid: 0x14,
                mux_idx: Some(0),
                force_mux: false,
                pin_ctl: Some(0x40),
                eapd_byte: Some(HDA_EAPD_BTL_ENABLE),
                out_amp_unmute: Some(true),
            })
            .unwrap();
        assert_eq!(updated.selected_idx, Some(0));
        assert_eq!(updated.selected_nid, Some(0x0b));
        assert_eq!(updated.pin_ctl, 0x40);
        assert_eq!(updated.eapd_byte, 0x03);
        assert_eq!(updated.path_kind, HdaMuxPathKind::ManualOverride);
        assert!(updated.overridden);
    }
}
