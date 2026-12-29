// SPDX-License-Identifier: BSD-3-Clause
//! One EFI PCI I/O ownership interval. The common buffer never outlives
//! the protocol unless a failed shutdown deliberately pins it until reset.
use super::*;
use core::sync::atomic::{AtomicUsize, Ordering};
use leviathan_efi::hda::quiesce_hda;

// EFI_PCI_IO_PROTOCOL_ATTRIBUTES operations and PCI command masks.
const ENABLE: u32 = 2;
const DISABLE: u32 = 3;
const CMD_MEMORY: u32 = 1 << 1;
const CMD_MASTER: u32 = 1 << 2;
const MEMORY: u64 = 0x200;
const MASTER: u64 = 0x400;
const BYTES: usize = HDA_DMA_PAGES * PAGE_SIZE;
static EMERGENCY_BAR: AtomicUsize = AtomicUsize::new(0);

#[cfg(target_os = "uefi")]
pub(crate) fn panic_stop() {
    let bar = EMERGENCY_BAR.swap(0, Ordering::SeqCst);
    if bar != 0 {
        // The single polling thread will never resume. No EFI callbacks,
        // allocation or buffer release in a panic handler.
        unsafe {
            let _ = quiesce_hda(bar, |_| core::hint::spin_loop());
        }
    }
}

pub(super) struct Lease<'a> {
    bs: &'a EfiBootServices,
    image: EfiHandle,
    handle: EfiHandle,
    pci: *mut EfiPciIo,
    bar: usize,
    cpu: *mut c_void,
    mapping: Option<*mut c_void>,
    original_devctl: Option<u32>,
    restore_memory: bool,
    touched: bool,
    armed: bool,
}

// ACPI QWord memory descriptor returned by GetBarAttributes. The workstation
// directly addresses BAR0, so decline translated host windows.
fn valid_region(desc: &[u8], bar: u64) -> bool {
    if desc.len() < 46 || desc[..4] != [0x8a, 0x2b, 0, 0] {
        return false;
    }
    let field = |pos| u64::from_le_bytes(desc[pos..pos + 8].try_into().unwrap());
    bar >= 4096
        && bar & 4095 == 0
        && field(14) == bar
        && field(30) == 0
        && field(38) >= 16384
        && bar.checked_add(field(38)).is_some()
}

impl<'a> Lease<'a> {
    // SAFETY: handles, PCI I/O protocol and boot services remain valid until ResetSystem.
    pub(super) unsafe fn claim(
        bs: &'a EfiBootServices,
        image: EfiHandle,
        handle: EfiHandle,
    ) -> Option<Self> {
        let open: unsafe extern "win64" fn(
            EfiHandle,
            *const EfiGuid,
            *mut *mut c_void,
            EfiHandle,
            EfiHandle,
            u32,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.open_protocol) };
        let mut interface = null_mut();
        // BY_DRIVER refuses contention without evicting a firmware driver.
        if unsafe { open(handle, &GUID_PCI_IO, &mut interface, image, handle, 0x10) } != EFI_SUCCESS
            || interface.is_null()
        {
            return None;
        }
        Some(Self {
            bs,
            image,
            handle,
            pci: interface.cast(),
            bar: 0,
            cpu: null_mut(),
            mapping: None,
            original_devctl: None,
            restore_memory: false,
            touched: false,
            armed: false,
        })
    }

    fn read(&self, width: u32, offset: u32) -> Option<u32> {
        let mut word = 0;
        (unsafe { ((*self.pci).pci_read)(self.pci, width, offset, 1, &mut word) } == EFI_SUCCESS)
            .then_some(word)
    }
    fn attr(&self, op: u32, mask: u64) -> bool {
        unsafe { ((*self.pci).attributes)(self.pci, op, mask, null_mut()) == EFI_SUCCESS }
    }
    fn master_off(&self) -> bool {
        let disabled = self.attr(DISABLE, MASTER);
        let clear = self.read(1, 4).is_some_and(|x| x & CMD_MASTER == 0);
        disabled && clear
    }
    fn idle(&self) -> bool {
        // Only called after the resource descriptor and PCI command were checked.
        unsafe {
            quiesce_hda(self.bar, |us| {
                (self.bs.stall)(us as usize);
            })
        }
    }

    pub(super) fn configure(
        &mut self,
        bar: u64,
        expected: &leviathan_efi::hda::HdaPciCandidate,
        sink: &mut Sink,
    ) -> Option<HdaDmaLayout> {
        let id = self.read(2, 0)?;
        let class = self.read(2, 8)?;
        if !expected.matches_laptop_config(id, class) || expected.bar0_phys != bar {
            return None;
        }
        // Linux's HDA denylist includes this MSI board despite a matching AMD ID.
        if expected.amd_analog() && self.read(2, 0x2c)? == 0xee59_1462 {
            return None;
        }
        let pci = self.pci;
        let mut resource: *mut c_void = null_mut();
        let free: unsafe extern "win64" fn(*mut c_void) -> EfiStatus =
            unsafe { core::mem::transmute(self.bs.free_pool) };
        if unsafe { ((*pci).get_bar_attributes)(pci, 0, null_mut(), &mut resource) } != EFI_SUCCESS
            || resource.is_null()
        {
            return None;
        }
        // EFI returns a descriptor list terminated by an end tag. Check the
        // tag and length before reading the remaining QWord descriptor.
        let valid = unsafe {
            let raw = resource.cast::<u8>();
            *raw == 0x8a
                && *raw.add(1) == 43
                && *raw.add(2) == 0
                && valid_region(slice::from_raw_parts(raw, 46), bar)
        };
        if unsafe { free(resource) } != EFI_SUCCESS || !valid {
            return None;
        }
        let command = self.read(1, 4)?;
        if command == 0xffff {
            return None;
        }
        self.touched = true;
        self.restore_memory = command & CMD_MEMORY == 0;
        if !self.master_off()
            || !self.attr(ENABLE, MEMORY)
            || self.read(1, 4)? & (CMD_MEMORY | CMD_MASTER) != CMD_MEMORY
        {
            return None;
        }
        self.bar = bar as usize;
        EMERGENCY_BAR.store(self.bar, Ordering::SeqCst);
        if !self.idle() {
            return None;
        }
        if id == 0x0f04_8086 {
            let old = self.read(1, 0x78)?;
            if old == 0xffff {
                return None;
            }
            let coherent = old & !0x0800;
            if old != coherent {
                self.original_devctl = Some(old);
                if unsafe { ((*pci).pci_write)(pci, 1, 0x78, 1, &coherent) } != EFI_SUCCESS {
                    return None;
                }
            }
            let new = self.read(1, 0x78);
            sink.log(format_args!(
                "HDA PCI DEVCTL before={old:#06x} after={new:x?}"
            ));
            if new != Some(coherent) {
                return None;
            }
        }
        let mut cpu = null_mut();
        if unsafe { ((*pci).allocate_buffer)(pci, 0, 4, HDA_DMA_PAGES, &mut cpu, 0) } != EFI_SUCCESS
            || cpu.is_null()
        {
            return None;
        }
        self.cpu = cpu;
        let (mut device, mut token, mut bytes) = (0, null_mut(), BYTES);
        if unsafe { ((*pci).map)(pci, 2, cpu, &mut bytes, &mut device, &mut token) } != EFI_SUCCESS
        {
            return None;
        }
        // A successful identity map may have a null token. Still pair it with Unmap.
        self.mapping = Some(token);
        // EFI common buffer (non-DAC). Require the complete device range
        // below 4 GiB and a non-wrapping CPU window.
        if bytes != BYTES
            || (cpu as usize).checked_add(BYTES).is_none()
            || device.checked_add(BYTES as u64)? > 1u64 << 32
        {
            return None;
        }
        let layout = HdaDmaLayout::with_dma_base(cpu as u64, device)?;
        self.armed = true;
        if !self.attr(ENABLE, MASTER)
            || !self.read(1, 4).is_some_and(|v| {
                v != 0xffff && v & (CMD_MEMORY | CMD_MASTER) == (CMD_MEMORY | CMD_MASTER)
            })
        {
            return None;
        }
        sink.log(format_args!(
            "HDA owned BAR0 verified DMA bytes={bytes} translated={}",
            cpu as u64 != device
        ));
        Some(layout)
    }

    pub(super) fn finish(self, sink: &mut Sink) {
        let pci = self.pci;
        let idle = self.bar == 0 || self.idle();
        let off = !self.touched || self.master_off();
        let flushed = !self.armed || unsafe { ((*pci).flush)(pci) } == EFI_SUCCESS;
        // Never return pages merely because a timeout elapsed. Keep the PCI
        // claim as well if the device or mapping could still refer to them.
        let safe = idle && off && flushed;
        let mut restored = safe;
        if safe {
            if let Some(old) = self.original_devctl {
                restored = unsafe { ((*pci).pci_write)(pci, 1, 0x78, 1, &old) } == EFI_SUCCESS
                    && self.read(1, 0x78) == Some(old);
            }
        }
        let released = release_buffer(
            safe,
            self.mapping,
            !self.cpu.is_null(),
            |token| unsafe { ((*pci).unmap)(pci, token) == EFI_SUCCESS },
            || unsafe { ((*pci).free_buffer)(pci, HDA_DMA_PAGES, self.cpu) == EFI_SUCCESS },
        );
        let mut closed = false;
        if released {
            EMERGENCY_BAR.store(0, Ordering::SeqCst);
            if self.restore_memory {
                restored &= self.attr(DISABLE, MEMORY)
                    && self
                        .read(1, 4)
                        .is_some_and(|v| v & (CMD_MEMORY | CMD_MASTER) == 0);
            }
            let close: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                EfiHandle,
                EfiHandle,
            ) -> EfiStatus = unsafe { core::mem::transmute(self.bs.close_protocol) };
            closed =
                unsafe { close(self.handle, &GUID_PCI_IO, self.image, self.handle) } == EFI_SUCCESS;
        }
        if self.bar == 0 {
            sink.log(format_args!(
                "HDA claim ended before MMIO touched={} closed={closed}",
                self.touched
            ));
            return;
        }
        sink.log(format_args!("HDA teardown idle={idle} master_off={off} flushed={flushed} released={released} restored={restored} closed={closed}"));
    }
}

fn release_buffer<T>(
    safe: bool,
    mapping: Option<T>,
    allocated: bool,
    unmap: impl FnOnce(T) -> bool,
    free: impl FnOnce() -> bool,
) -> bool {
    safe && mapping.is_none_or(unmap) && (!allocated || free())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn memory_is_never_freed_before_verified_stop_and_unmap() {
        for safe in [false, true] {
            for mapped in [false, true] {
                for ok in [false, true] {
                    let calls = core::cell::Cell::new(0);
                    let result = release_buffer(
                        safe,
                        mapped.then_some(7),
                        true,
                        |t| {
                            assert_eq!(t, 7);
                            calls.set(1);
                            ok
                        },
                        || {
                            assert_eq!(calls.get(), u8::from(mapped));
                            calls.set(2);
                            true
                        },
                    );
                    assert_eq!(result, safe && (!mapped || ok));
                    assert_eq!(
                        calls.get(),
                        if result { 2 } else { u8::from(safe && mapped) }
                    );
                }
            }
        }
        assert!(!release_buffer(true, Some(0), true, |_| true, || false));
        assert!(release_buffer::<usize>(
            true,
            None,
            false,
            |_| panic!(),
            || panic!()
        ));
    }
    #[test]
    fn only_matching_memory_window_is_accepted() {
        let mut d = [0u8; 46];
        d[..4].copy_from_slice(&[0x8a, 43, 0, 0]);
        d[14..22].copy_from_slice(&0x80000000u64.to_le_bytes());
        d[38..46].copy_from_slice(&16384u64.to_le_bytes());
        assert!(valid_region(&d, 0x80000000));
        assert!(!valid_region(&d, 0x90000000));
        d[30] = 1;
        assert!(!valid_region(&d, 0x80000000));
        d[30] = 0;
        d[39] = 1;
        assert!(!valid_region(&d, 0x80000000));
    }
}
