//! Inventory only. Use the production device policies directly.
#![no_std]
#![forbid(unsafe_code)]
use core::fmt::{self, Write};
use leviathan_efi::hda::{classify_hda_pci_role, laptop_audio_supported, HdaPciRole};
use rnet_efi::{acpi::*, pci::classify_nic};

#[derive(Clone, Copy, Debug)]
pub struct Device {
    pub bdf: PciBdf,
    pub vendor: u16,
    pub id: u16,
    pub class: u8,
    pub sub: u8,
    pub interface: u8,
}
impl Device {
    fn role(self) -> Option<HdaPciRole> {
        classify_hda_pci_role(self.vendor, self.id, self.class, self.sub)
    }
    fn audio(self) -> bool {
        laptop_audio_supported(self.vendor, self.id, self.class, self.sub)
    }
    fn nic(self) -> bool {
        self.class == 2 && self.sub == 0 && classify_nic(self.vendor, self.id).is_some()
    }
    fn usb(self) -> bool {
        (self.class, self.sub, self.interface) == (12, 3, 48)
    }
}
#[derive(Default)]
pub struct Scan {
    pub partial: bool,
    pub count: usize,
    pub screen: Option<(u32, u32, bool)>,
    pub secure: Option<u8>,
    pub setup: Option<u8>,
    audio: Option<Device>,
    workstation: Option<Device>,
    nics: [Option<Device>; 2],
    other: Option<Device>,
    usb: Option<Device>,
    pub nic_count: usize,
}
#[derive(Default)]
pub struct Tables<'a> {
    pub mcfg: Option<&'a [u8]>,
    pub dmar: Option<&'a [u8]>,
    pub ivrs: Option<&'a [u8]>,
}
impl Tables<'_> {
    fn bus(&self) -> Option<McfgRegion> {
        parse_mcfg_for_segment(self.mcfg?, 0)
            .ok()
            .filter(|m| m.ecam_base_phys != 0)
    }
    fn unit(&self, b: PciBdf) -> Option<u64> {
        self.bus()?.config_phys(b)?;
        if let Some(d) = self.dmar {
            parse_dmar_for_bdf(d, b)
                .ok()
                .map(|v| v.register_base_phys)
                .filter(|&x| x != 0)
        } else {
            parse_ivrs_for_bdf(self.ivrs?, b)
                .ok()
                .map(|v| v.register_base_phys)
        }
    }
}
impl Scan {
    pub fn add(&mut self, d: Device) {
        self.count += 1;
        if d.audio() {
            self.workstation = Some(d)
        }
        if let Some(role) = d.role() {
            if self
                .audio
                .and_then(Device::role)
                .is_none_or(|old| role.priority() > old.priority())
            {
                self.audio = Some(d)
            }
        }
        if d.nic() {
            if self.nic_count < 2 {
                self.nics[self.nic_count] = Some(d)
            }
            self.nic_count += 1;
        } else if d.class == 2 && d.sub == 0 {
            self.other = Some(d)
        }
        if d.usb() {
            self.usb = Some(d)
        }
    }
    pub fn report(&self, t: &Tables, w: &mut impl Write) -> fmt::Result {
        let state = |x| match x {
            Some(1) => "on",
            Some(0) => "off",
            _ => "unknown",
        };
        writeln!(
            w,
            "LEVIATHAN  /  arr_net     HARDWARE CHECK     x64 UEFI   v0.1"
        )?;
        writeln!(
            w,
            "Secure Boot {}    Setup Mode {}    PCI functions {}{}",
            state(self.secure),
            state(self.setup),
            self.count,
            if self.partial { " (partial)" } else { "" }
        )?;
        let gop = match self.screen {
            Some((x, y, ok)) => {
                writeln!(
                    w,
                    "Console GOP   {x} x {y}   {}",
                    if ok {
                        "RGB/BGR usable"
                    } else {
                        "format or size mismatch"
                    }
                )?;
                ok
            }
            None => {
                writeln!(w, "Console GOP   unknown")?;
                false
            }
        };
        let line = |w: &mut dyn Write, label: &str, d: Option<Device>, note: &str| match d {
            Some(d) => writeln!(
                w,
                "{label:<12}  {:04x}:{:02x}:{:02x}.{}   {:04x}:{:04x}   {note}",
                d.bdf.segment, d.bdf.bus, d.bdf.device, d.bdf.function, d.vendor, d.id
            ),
            None => writeln!(w, "{label:<12}  none seen"),
        };
        let role = self.audio.and_then(Device::role);
        line(
            w,
            "Audio",
            self.audio,
            match role {
                Some(HdaPciRole::GpuDisplay0403) => "display audio only",
                Some(HdaPciRole::IntelSst0401) => "Intel SST",
                _ => "HDA candidate",
            },
        )?;
        line(w, "Tracker ID", self.workstation, "allowlisted")?;
        line(w, "Ethernet 1", self.nics[0], "arr_net ID match")?;
        if self.nic_count > 1 {
            line(w, "Ethernet 2", self.nics[1], "arr_net ID match")?;
        }
        if self.other.is_some() {
            line(w, "Other LAN", self.other, "no native driver match")?;
        }
        line(w, "USB xHCI", self.usb, "presence only")?;
        writeln!(
            w,
            "ACPI          MCFG {}    DMAR {}    IVRS {}",
            if t.bus().is_some() {
                "seg 0"
            } else {
                "unknown"
            },
            seen(t.dmar),
            seen(t.ivrs)
        )?;
        writeln!(w, " ")?;
        let tracker = if self.partial {
            "UNKNOWN - incomplete scan"
        } else if self.workstation.is_none() {
            "NO MATCH - audio allowlist"
        } else if !gop {
            "CHECK DISPLAY - audio ID matches"
        } else {
            "CANDIDATE - verify actual playback"
        };
        writeln!(w, "Leviathan workstation   {tracker}")?;
        let unit = self.nics[0].and_then(|d| t.unit(d.bdf));
        let common = unit.is_some() && self.nics.iter().flatten().all(|n| t.unit(n.bdf) == unit);
        let net = if self.partial {
            "UNKNOWN - incomplete scan"
        } else if self.nic_count == 0 {
            "NO MATCH - Ethernet ID"
        } else if !common || self.nic_count > 2 {
            "CHECK - verify ACPI and NIC paths"
        } else {
            "CANDIDATE - verify DMA on bench"
        };
        writeln!(w, "arr_net native NIC      {net}")?;
        let router = if self.partial || self.nic_count > 2 {
            "UNKNOWN - check topology"
        } else if self.nic_count == 0 || role.is_none() {
            "NO MATCH - needs LAN and audio"
        } else if role == Some(HdaPciRole::GpuDisplay0403) {
            "CHECK - display audio only"
        } else if !common || self.audio.and_then(|a| t.unit(a.bdf)) != unit {
            "CHECK - common IOMMU unconfirmed"
        } else {
            "CANDIDATE - shared unit indicated"
        };
        writeln!(w, "Leviathan router        {router}")?;
        writeln!(w, " ")?;
        writeln!(
            w,
            "IDs and firmware tables only. No codec, DMA or USB handoff test."
        )?;
        writeln!(
            w,
            "Before buying, verify sound and boot trust on the exact unit."
        )?;
        writeln!(w, "Q, Esc or 120s returns to firmware. No files saved.")
    }
}
fn seen(v: Option<&[u8]>) -> &'static str {
    if v.is_some() {
        "seen"
    } else {
        "unknown"
    }
}

pub fn acpi_range(map: &[u8], stride: usize, addr: u64, len: usize) -> bool {
    if stride < 40 || addr == 0 || len == 0 || len > 1024 * 1024 {
        return false;
    }
    let Some(end) = addr.checked_add(len as u64) else {
        return false;
    };
    map.chunks_exact(stride).any(|d| {
        let kind = u32::from_le_bytes(d[..4].try_into().unwrap());
        let base = u64::from_le_bytes(d[8..16].try_into().unwrap());
        let pages = u64::from_le_bytes(d[24..32].try_into().unwrap());
        kind == 9
            && base <= addr
            && pages
                .checked_mul(4096)
                .and_then(|size| base.checked_add(size))
                .is_some_and(|stop| end <= stop)
    })
}
