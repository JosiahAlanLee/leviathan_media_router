// SPDX-License-Identifier: BSD-3-Clause
//! Firmware-managed USB interrupt input for machines without UsbMouseDxe.
//! No host-controller access. Only claim an unowned HID boot mouse interface.
use core::{
    ffi::c_void,
    mem::transmute,
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*},
};
use rnet_efi::uefi_ffi::{EfiBootServices, EfiGuid, EfiHandle, EfiStatus, EFI_SUCCESS};

const USB: EfiGuid = EfiGuid {
    data1: 0x2b2f68d6,
    data2: 0x0cd2,
    data3: 0x44cf,
    data4: [0x8e, 0x8b, 0xbb, 0xa2, 0x0b, 0x1b, 0x5b, 0x75],
};
type Callback = unsafe extern "win64" fn(*mut u8, usize, *mut c_void, u32) -> EfiStatus;
#[repr(C)]
struct Io {
    control: unsafe extern "win64" fn(
        *mut Io,
        *const [u8; 8],
        u32,
        u32,
        *mut u8,
        usize,
        *mut u32,
    ) -> EfiStatus,
    bulk: usize,
    interrupt: unsafe extern "win64" fn(
        *mut Io,
        u8,
        u8,
        usize,
        usize,
        Option<Callback>,
        *mut c_void,
    ) -> EfiStatus,
    unused: [usize; 5],
    interface: unsafe extern "win64" fn(*mut Io, *mut [u8; 9]) -> EfiStatus,
    endpoint: unsafe extern "win64" fn(*mut Io, u8, *mut [u8; 7]) -> EfiStatus,
}

// One firmware callback producer and one control-loop consumer. The callback
// cannot allocate, touch the score, or borrow anything from the app's stack.
const N: usize = 32;
static REPORTS: [AtomicU32; N] = [const { AtomicU32::new(0) }; N];
static LOST: AtomicBool = AtomicBool::new(false);
static HEAD: AtomicUsize = AtomicUsize::new(0);
static TAIL: AtomicUsize = AtomicUsize::new(0);
unsafe extern "win64" fn report(
    data: *mut u8,
    len: usize,
    _ctx: *mut c_void,
    status: u32,
) -> EfiStatus {
    if status == 0 && !data.is_null() && len >= 3 {
        // SAFETY: the firmware supplies len readable bytes for this callback.
        let v = unsafe { [data.read(), data.add(1).read(), data.add(2).read(), 0] };
        let head = HEAD.load(Relaxed);
        let next = (head + 1) % N;
        if next != TAIL.load(Acquire) {
            REPORTS[head].store(u32::from_le_bytes(v), Relaxed);
            HEAD.store(next, Release);
            return EFI_SUCCESS;
        }
    }
    LOST.store(true, Release);
    EFI_SUCCESS
}

pub(super) struct BootMouse<'a> {
    bs: &'a EfiBootServices,
    image: EfiHandle,
    handle: EfiHandle,
    io: *mut Io,
    index: u8,
    endpoint: u8,
    restore: bool,
}
fn is_mouse(d: &[u8; 9]) -> bool {
    d[0] == 9 && d[1] == 4 && d[3] == 0 && d[4] > 0 && d[5..8] == [3, 1, 2]
}
impl<'a> BootMouse<'a> {
    // SAFETY: live firmware boot services and the current image handle.
    pub(super) unsafe fn find(bs: &'a EfiBootServices, image: EfiHandle) -> Option<Self> {
        // SAFETY: These slots use the x64 EFI_BOOT_SERVICES ABI. Only use
        // typed USB interfaces returned for the USB I/O GUID.
        unsafe {
            let locate: unsafe extern "win64" fn(
                u32,
                *const EfiGuid,
                *mut c_void,
                *mut usize,
                *mut *mut EfiHandle,
            ) -> EfiStatus = transmute(bs.locate_handle_buffer);
            let get: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                *mut *mut Io,
            ) -> EfiStatus = transmute(bs.handle_protocol);
            let open: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                *mut *mut Io,
                EfiHandle,
                EfiHandle,
                u32,
            ) -> EfiStatus = transmute(bs.open_protocol);
            let free: unsafe extern "win64" fn(*mut c_void) -> EfiStatus = transmute(bs.free_pool);
            let mut list = null_mut();
            let mut count = 0;
            if locate(2, &USB, null_mut(), &mut count, &mut list) != 0 || list.is_null() {
                return None;
            }
            let mut result = None;
            for &handle in core::slice::from_raw_parts(list, count.min(128)) {
                let mut io = null_mut();
                let mut d = [0; 9];
                if get(handle, &USB, &mut io) != 0
                    || io.is_null()
                    || ((*io).interface)(io, &mut d) != 0
                    || !is_mouse(&d)
                {
                    continue;
                }
                // BY_DRIVER, without EXCLUSIVE. Never disconnect another driver.
                if open(handle, &USB, &mut io, image, handle, 0x10) != 0 || io.is_null() {
                    continue;
                }
                let mut mouse = Self {
                    bs,
                    image,
                    handle,
                    io,
                    index: d[2],
                    endpoint: 0,
                    restore: false,
                };
                if mouse.start(d[4]) {
                    result = Some(mouse);
                    break;
                }
                mouse.close();
            }
            free(list.cast());
            result
        }
    }

    // HID GET_PROTOCOL or SET_PROTOCOL for this interface only.
    fn protocol(&self, set: Option<u8>) -> Option<u8> {
        let mut value = 0xff;
        let mut status = 0;
        let mut request = [0xa1, 3, 0, 0, self.index, 0, 1, 0];
        let (dir, data, len) = if let Some(mode) = set {
            request = [0x21, 11, mode, 0, self.index, 0, 0, 0];
            (2, null_mut(), 0)
        } else {
            (0, &mut value as *mut u8, 1)
        };
        let rc =
            unsafe { ((*self.io).control)(self.io, &request, dir, 50, data, len, &mut status) };
        (rc == 0 && status == 0).then_some(value)
    }

    fn start(&mut self, count: u8) -> bool {
        for i in 0..count.min(16) {
            let mut ep = [0; 7];
            if unsafe { ((*self.io).endpoint)(self.io, i, &mut ep) } != 0
                || ep[..2] != [7, 5]
                || ep[2] & 0xf0 != 0x80
                || ep[2] == 0x80
                || ep[3] & 3 != 3
            {
                continue;
            }
            let size = u16::from_le_bytes([ep[4], ep[5]]) as usize;
            if !(3..=64).contains(&size) {
                continue;
            }
            self.endpoint = ep[2];
            match self.protocol(None) {
                Some(0) => {}
                Some(1) if self.protocol(Some(0)).is_some() => self.restore = true,
                _ => return false,
            }
            return unsafe {
                ((*self.io).interrupt)(self.io, self.endpoint, 1, 8, size, Some(report), null_mut())
                    == 0
            };
        }
        false
    }

    // A dropped button-up must never turn a later motion into a note edit.
    pub(super) fn lost_input(&self) -> bool {
        if !LOST.swap(false, AcqRel) {
            return false;
        }
        TAIL.store(HEAD.load(Acquire), Release);
        true
    }

    pub(super) fn poll(&self) -> Option<(i32, i32, bool, bool)> {
        let tail = TAIL.load(Relaxed);
        if tail == HEAD.load(Acquire) {
            return None;
        }
        let [buttons, x, y, _] = REPORTS[tail].load(Relaxed).to_le_bytes();
        TAIL.store((tail + 1) % N, Release);
        Some((
            x as i8 as i32,
            y as i8 as i32,
            buttons & 1 != 0,
            buttons & 2 != 0,
        ))
    }

    fn close(self) -> bool {
        let restored = !self.restore || self.protocol(Some(1)).is_some();
        unsafe {
            let close: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                EfiHandle,
                EfiHandle,
            ) -> EfiStatus = transmute(self.bs.close_protocol);
            close(self.handle, &USB, self.image, self.handle) == 0 && restored
        }
    }

    pub(super) fn stop(self) -> bool {
        // Avoid dereferencing a stale interface after device removal.
        let mut live = null_mut();
        unsafe {
            let get: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                *mut *mut Io,
            ) -> EfiStatus = transmute(self.bs.handle_protocol);
            if get(self.handle, &USB, &mut live) != EFI_SUCCESS || live != self.io {
                return false;
            }
        }
        // If firmware cannot cancel, retain the lease and static callback until ResetSystem.
        if unsafe { ((*self.io).interrupt)(self.io, self.endpoint, 0, 0, 0, None, null_mut()) } != 0
        {
            return false;
        }
        self.close()
    }
}

#[cfg(test)]
#[test]
fn filters_and_reports() {
    let mut desc = [9, 4, 0, 0, 1, 3, 1, 2, 0];
    assert!(is_mouse(&desc));
    desc[7] = 1;
    assert!(!is_mouse(&desc));
    desc[5] = 8;
    assert!(!is_mouse(&desc));
    let mut packet = [1, 255, 2];
    unsafe {
        report(packet.as_mut_ptr(), 2, null_mut(), 0);
        report(packet.as_mut_ptr(), 3, null_mut(), 1);
    }
    assert_eq!(HEAD.load(Relaxed), 0);
    assert!(LOST.swap(false, AcqRel));
}
