// EFI ABI definitions and variable lookup adapted from the supplied ThinkPad probe.
use core::{ffi::c_void, fmt, ptr::null_mut};
use fitcheck::*;
use rnet_efi::{
    acpi::*,
    uefi_ffi::{GopFbInfo, GopPixelFormat},
};
#[path = "abi.rs"]
mod abi;
use abi::*;

// The linked audio policy library references alloc. This app has no heap.
struct NoHeap;
unsafe impl core::alloc::GlobalAlloc for NoHeap {
    unsafe fn alloc(&self, _: core::alloc::Layout) -> *mut u8 {
        null_mut()
    }
    unsafe fn dealloc(&self, _: *mut u8, _: core::alloc::Layout) {}
}
#[global_allocator]
static HEAP: NoHeap = NoHeap;
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {
        core::hint::spin_loop()
    }
}

const PCI: EfiGuid = EfiGuid::new(
    0x4cf5b200,
    0x68b8,
    0x4ca5,
    [0x9e, 0xec, 0xb2, 0x3e, 0x3f, 0x50, 0x02, 0x9a],
);
#[repr(C)]
struct Pci {
    prefix: [usize; 6],
    read: unsafe extern "efiapi" fn(*mut Self, u32, u32, usize, *mut u32) -> usize,
    skip: [usize; 7],
    location: unsafe extern "efiapi" fn(
        *mut Self,
        *mut usize,
        *mut usize,
        *mut usize,
        *mut usize,
    ) -> usize,
}
unsafe fn protocol(bs: &EfiBootServices, h: EfiHandle, g: &EfiGuid) -> Option<*mut c_void> {
    let get: unsafe extern "efiapi" fn(EfiHandle, *const EfiGuid, *mut *mut c_void) -> usize =
        core::mem::transmute(bs._slots_0_to_27[16]);
    let mut p = null_mut();
    if h.is_null() || get(h, g, &mut p) != 0 || p.is_null() {
        None
    } else {
        Some(p)
    }
}
unsafe fn device(bs: &EfiBootServices, h: EfiHandle) -> Option<Device> {
    let p = protocol(bs, h, &PCI)?.cast::<Pci>();
    let (mut s, mut b, mut d, mut f) = (0, 0, 0, 0);
    let (mut id, mut class) = (0u32, 0u32);
    if ((*p).location)(p, &mut s, &mut b, &mut d, &mut f) != 0
        || s > 65535
        || b > 255
        || d > 31
        || f > 7
        || ((*p).read)(p, 2, 0, 1, &mut id) != 0
        || ((*p).read)(p, 2, 8, 1, &mut class) != 0
        || matches!(id as u16, 0 | 65535)
    {
        return None;
    }
    Some(Device {
        bdf: PciBdf::new(s as _, b as _, d as _, f as _),
        vendor: id as _,
        id: (id >> 16) as _,
        class: (class >> 24) as _,
        sub: (class >> 16) as _,
        interface: (class >> 8) as _,
    })
}
unsafe fn inventory(bs: &EfiBootServices, s: &mut Scan) {
    let locate: unsafe extern "efiapi" fn(
        u32,
        *const EfiGuid,
        *mut c_void,
        *mut usize,
        *mut EfiHandle,
    ) -> usize = core::mem::transmute(bs._slots_0_to_27[19]);
    let mut handles = [null_mut(); 256];
    let mut n = core::mem::size_of_val(&handles);
    if locate(2, &PCI, null_mut(), &mut n, handles.as_mut_ptr()) != 0
        || n == 0
        || n % 8 != 0
        || n / 8 > handles.len()
    {
        s.partial = true;
        return;
    }
    for &h in &handles[..n / 8] {
        if let Some(d) = device(bs, h) {
            s.add(d)
        } else {
            s.partial = true
        }
    }
}
unsafe fn display(bs: &EfiBootServices, h: EfiHandle) -> Option<(u32, u32, bool)> {
    let g =
        protocol(bs, h, &EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID)?.cast::<EfiGraphicsOutputProtocol>();
    let m = (*g).mode.as_ref()?;
    if m.size_of_info < core::mem::size_of::<EfiGraphicsOutputModeInformation>() {
        return None;
    }
    let i = m.info.as_ref()?;
    let (x, y) = (i.horizontal_resolution, i.vertical_resolution);
    let ok = i.pixel_format < 2
        && GopFbInfo::validate_new(
            m.frame_buffer_base,
            m.frame_buffer_size,
            x,
            y,
            i.pixels_per_scan_line,
            if i.pixel_format == 0 {
                GopPixelFormat::Rgbx8
            } else {
                GopPixelFormat::Bgrx8
            },
        )
        .is_some();
    Some((x, y, ok))
}

// Read ACPI only inside a single firmware-designated ACPI reclaim range.
// Never follow a table into device MMIO, reserved memory or NVS.
struct Map<'a>(&'a [u8], usize);
impl Map<'_> {
    unsafe fn read(&self, p: u64, n: usize) -> Option<&[u8]> {
        if !acpi_range(self.0, self.1, p, n) {
            return None;
        }
        Some(core::slice::from_raw_parts(p as *const u8, n))
    }
    unsafe fn table(&self, p: u64) -> Option<&[u8]> {
        let h = self.read(p, 36)?;
        let len = u32::from_le_bytes(h[4..8].try_into().ok()?) as usize;
        if len < 36 {
            return None;
        }
        let data = self.read(p, len)?;
        verify_checksum(data).then_some(data)
    }
}
unsafe fn tables<'a>(st: &EfiSystemTable, map: &'a Map) -> Option<Tables<'a>> {
    if st.configuration_table.is_null() || st.number_of_table_entries > 1024 {
        return None;
    }
    let cfg = core::slice::from_raw_parts(st.configuration_table, st.number_of_table_entries);
    let rsdp = cfg
        .iter()
        .find(|e| e.vendor_guid == EFI_ACPI_20_TABLE_GUID)?
        .vendor_table as u64;
    let root = map.table(parse_rsdp_xsdt_addr(map.read(rsdp, 36)?).ok()?)?;
    let mut entries = [0; 256];
    if root.len() > 36 + 8 * entries.len() {
        return None;
    }
    let count = parse_xsdt_entries(root, &mut entries).ok()?;
    let mut t = Tables::default();
    for &p in &entries[..count] {
        let Some(sig) = map.read(p, 4) else { continue };
        match sig {
            b"MCFG" => t.mcfg = map.table(p),
            b"DMAR" => t.dmar = map.table(p),
            b"IVRS" => t.ivrs = map.table(p),
            _ => {}
        }
    }
    Some(t)
}
struct Console(*mut EfiSimpleTextOutputProtocol);
impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for chunk in s.as_bytes().chunks(64) {
            let mut buf = [0u16; 129];
            let mut i = 0;
            for &b in chunk {
                if b == 10 {
                    buf[i] = 13;
                    i += 1
                }
                buf[i] = b as u16;
                i += 1
            }
            if unsafe { ((*self.0).output_string)(self.0, buf.as_ptr()) } != 0 {
                return Err(fmt::Error);
            }
        }
        Ok(())
    }
}

#[no_mangle]
pub unsafe extern "efiapi" fn efi_main(_: EfiHandle, system: *const EfiSystemTable) -> usize {
    let Some(st) = system.as_ref() else { return 0 };
    let Some(bs) = st.boot_services.as_ref() else {
        return 0;
    };
    if st.con_out.is_null() {
        return 0;
    }
    let mut scan = Scan::default();
    scan.secure = query_u8_global_var(st.runtime_services, UTF16_SECURE_BOOT.as_ptr()).ok();
    scan.setup = query_u8_global_var(st.runtime_services, UTF16_SETUP_MODE.as_ptr()).ok();
    scan.screen = display(bs, st.console_out_handle);
    inventory(bs, &mut scan);
    let mut buf = [0u64; 4096];
    let (mut size, mut key, mut stride, mut version) = (core::mem::size_of_val(&buf), 0, 0, 0);
    let get: unsafe extern "efiapi" fn(
        *mut usize,
        *mut u64,
        *mut usize,
        *mut usize,
        *mut u32,
    ) -> usize = core::mem::transmute(bs._slots_0_to_27[4]);
    let ok = get(
        &mut size,
        buf.as_mut_ptr(),
        &mut key,
        &mut stride,
        &mut version,
    ) == 0;
    let bytes = if ok
        && size <= core::mem::size_of_val(&buf)
        && stride >= 40
        && size % stride == 0
        && version == 1
    {
        core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), size)
    } else {
        &[]
    };
    let map = Map(bytes, stride);
    let t = tables(st, &map).unwrap_or_default();
    let _ = scan.report(&t, &mut Console(st.con_out));
    // Bound the wait without changing firmware watchdog settings.
    if !st.con_in.is_null() {
        for _ in 0..2400 {
            let mut k = EfiInputKey {
                scan_code: 0,
                unicode_char: 0,
            };
            if ((*st.con_in).read_key_stroke)(st.con_in, &mut k) == 0
                && (k.scan_code == 23 || matches!(k.unicode_char, 81 | 113))
            {
                break;
            }
            (bs.stall)(50_000);
        }
    }
    0
}
