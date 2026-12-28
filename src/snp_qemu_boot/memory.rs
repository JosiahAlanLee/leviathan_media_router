// SPDX-License-Identifier: BSD-3-Clause
//! Read-only startup samples. Never touch address zero or change page permissions.
use super::*;
use rnet_efi::uefi_ffi::EfiBootServices;

const ATTRIBUTE_PROTOCOL: EfiGuid = EfiGuid {
    data1: 0xf4560cf6,
    data2: 0x40ec,
    data3: 0x4b4a,
    data4: [0xa1, 0x92, 0xbf, 0x1d, 0x57, 0xd0, 0xb1, 0x89],
};
const RP: u64 = 0x2000;
const XP: u64 = 0x4000;
const RO: u64 = 0x20000;

#[repr(C)]
struct Attributes {
    get: unsafe extern "win64" fn(*mut Attributes, u64, u64, *mut u64) -> EfiStatus,
}

pub(super) fn report(bs: &EfiBootServices, heap: u64, sink: &mut Sink) {
    let mut raw = null_mut();
    // EFI_MEMORY_ATTRIBUTE_PROTOCOL is optional. Only use its first method.
    if unsafe { (bs.locate_protocol)(&ATTRIBUTE_PROTOCOL, null_mut(), &mut raw) } != EFI_SUCCESS
        || raw.is_null()
    {
        sink.log(format_args!("MEM attributes unavailable"));
        return;
    }
    let interface = raw.cast::<Attributes>();
    let query = |base: u64, pages: usize| {
        let mut flags = 0;
        let start = base & !(PAGE_SIZE as u64 - 1);
        let status =
            unsafe { ((*interface).get)(interface, start, (pages * PAGE_SIZE) as u64, &mut flags) };
        if status == EFI_SUCCESS {
            Some(flags & (RP | XP | RO))
        } else {
            None
        }
    };
    let stack = query(core::ptr::addr_of!(raw) as u64, 1);
    let code = query(efi_main as *const () as u64, 1);
    let data = query(core::ptr::addr_of!(QEMU_HEAP) as u64, 1);
    let arena = query(heap, HEAP_PAGES);
    let zero = query(0, 1);
    sink.log(format_args!("MEM attributes code={code:x?} data={data:x?} heap={arena:x?} stack={stack:x?} zero={zero:x?}"));
    sink.log(format_args!(
        "MEM code_rx={} data_nx={} heap_nx={} stack_nx={} zero_rp={}",
        code == Some(RO),
        data == Some(XP),
        arena == Some(XP),
        stack == Some(XP),
        zero.is_some_and(|flags| flags & RP != 0)
    ));
}
