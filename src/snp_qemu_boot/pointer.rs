// SPDX-License-Identifier: BSD-3-Clause
//! Optional UEFI Simple Pointer input. Firmware retains ownership of the devices.
use core::ptr::null_mut;
use rnet_efi::uefi_ffi::{EfiBootServices, EfiGuid, EfiStatus, EFI_SUCCESS};

const SIMPLE_POINTER: EfiGuid = EfiGuid {
    data1: 0x31878c87,
    data2: 0x0b75,
    data3: 0x11d5,
    data4: [0x9a, 0x4f, 0, 0x90, 0x27, 0x3f, 0xc1, 0x4d],
};

#[repr(C)]
#[derive(Default)]
struct State {
    x: i32,
    y: i32,
    z: i32,
    left: u8,
    right: u8,
}
#[repr(C)]
struct Mode {
    x: u64,
    y: u64,
    z: u64,
    left: u8,
    right: u8,
}
#[repr(C)]
struct Protocol {
    reset: usize,
    get_state: unsafe extern "win64" fn(*mut Protocol, *mut State) -> EfiStatus,
    wait_for_input: usize,
    mode: *const Mode,
}

// Keep fractional counts across polls, including negative motion. OVMF can
// scale USB mouse reports to a much higher resolution on its virtual console.
#[derive(Default)]
struct Axis(i64);
impl Axis {
    fn pixels(&mut self, delta: i32, res: u64) -> i32 {
        let res = if res == 0 {
            8
        } else {
            res.min(u32::MAX as u64) as i64
        };
        self.0 += i64::from(delta) * 8;
        let pixels = self.0 / res;
        self.0 %= res;
        pixels.clamp(-2048, 2048) as i32
    }
}

pub(super) struct Mouse<'a> {
    usb: Option<super::usb_mouse::BootMouse<'a>>,
    protocol: *mut Protocol,
    x: Axis,
    y: Axis,
    next: u64,
}
impl<'a> Mouse<'a> {
    // SAFETY: boot services and their console protocols must remain live throughout use.
    pub(super) unsafe fn new(
        bs: &'a EfiBootServices,
        image: rnet_efi::uefi_ffi::EfiHandle,
        sink: &mut super::Sink,
    ) -> Self {
        let usb = unsafe { super::usb_mouse::BootMouse::find(bs, image) };
        if usb.is_some() {
            sink.log(format_args!("USB boot mouse active"));
        }
        let mut raw = null_mut();
        let status = unsafe { (bs.locate_protocol)(&SIMPLE_POINTER, null_mut(), &mut raw) };
        Self {
            usb,
            protocol: if status == EFI_SUCCESS {
                raw.cast()
            } else {
                null_mut()
            },
            x: Axis::default(),
            y: Axis::default(),
            next: 0,
        }
    }

    pub(super) fn stop(self, sink: &mut super::Sink) -> bool {
        if let Some(device) = self.usb {
            let released = device.stop();
            sink.log(format_args!("USB mouse released={released}"));
            released
        } else {
            true
        }
    }

    pub(super) fn poll(
        &mut self,
        now: u64,
        tracker: &mut leviathan_efi::console::tracker::Editor,
    ) -> Option<(i32, i32, bool, bool)> {
        if let Some(device) = &self.usb {
            if device.lost_input() {
                tracker.suppress_pointer(true, true);
            }
            return device.poll();
        }
        if self.protocol.is_null() || now < self.next {
            return None;
        }
        self.next = now.saturating_add(4000);
        let mut state = State::default();
        // SAFETY: firmware owns this session's interface. GetState is nonblocking,
        // and the output and mode are read only following a successful poll.
        unsafe {
            if ((*self.protocol).get_state)(self.protocol, &mut state) != EFI_SUCCESS {
                return None;
            }
            let mode = (*self.protocol).mode.as_ref()?;
            Some((
                self.x.pixels(state.x, mode.x),
                self.y.pixels(state.y, mode.y),
                state.left != 0,
                state.right != 0,
            ))
        }
    }
}

#[cfg(test)]
#[test]
fn relative_counts_preserve_small_movements() {
    let mut axis = Axis::default();
    assert_eq!(axis.pixels(1, 16), 0);
    assert_eq!(axis.pixels(1, 16), 1);
    assert_eq!(axis.pixels(-2, 16), -1);
    assert_eq!(axis.pixels(-8192, 65536), -1);
    assert_eq!(axis.pixels(1, 0), 1);
    assert_eq!(axis.pixels(i32::MIN, 1), -2048);
}
