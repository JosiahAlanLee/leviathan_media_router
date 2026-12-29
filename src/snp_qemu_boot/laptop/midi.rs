// SPDX-License-Identifier: BSD-3-Clause
//! Receive USB-MIDI 1.0 on the first available MIDIStreaming interface.
//! Firmware owns the bus. We never select configurations, reset endpoints,
//! install callbacks or submit OUT transfers.
use core::{ffi::c_void, mem::transmute, ptr::null_mut};
use rnet_efi::uefi_ffi::{EfiBootServices, EfiGuid, EfiHandle, EfiStatus, EFI_SUCCESS};

const USB_IO: EfiGuid = EfiGuid {
    data1: 0x2b2f68d6,
    data2: 0x0cd2,
    data3: 0x44cf,
    data4: [0x8e, 0x8b, 0xbb, 0xa2, 0x0b, 0x1b, 0x5b, 0x75],
};
const EFI_TIMEOUT: EfiStatus = (1usize << (usize::BITS - 1)) | 18;
const MAX_PACKET: usize = 512;
const POLL_US: u64 = 4_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Event {
    NoteOn { channel: u8, note: u8, velocity: u8 },
    NoteOff { channel: u8, note: u8 },
    AllOff,
}

// USB-MIDI 1.0 §4. Only cable 0, parsed Note On/Off and panic messages.
// Require the Code Index Number to agree with the channel status byte.
pub(super) fn decode([header, status, key, value]: [u8; 4]) -> Option<Event> {
    if header != status >> 4 || key > 127 || value > 127 {
        return None;
    }
    let channel = status & 15;
    match (header, key, value) {
        (8, _, _) | (9, _, 0) => Some(Event::NoteOff { channel, note: key }),
        (9, _, _) => Some(Event::NoteOn {
            channel,
            note: key,
            velocity: value,
        }),
        (11, 120 | 123, 0) => Some(Event::AllOff),
        (15, 0, 0) if status == 0xff => Some(Event::AllOff),
        _ => None,
    }
}

fn midi_streaming(d: [u8; 9]) -> bool {
    d[0..2] == [9, 4] && d[3] == 0 && (1..=30).contains(&d[4]) && d[5..8] == [1, 3, 0]
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    address: u8,
    size: usize,
}

fn bulk_in(d: [u8; 7]) -> Option<Endpoint> {
    let size = u16::from_le_bytes([d[4], d[5]]) as usize;
    // Audio descriptors can include two trailing audio-specific fields.
    // USB bulk endpoints are full- or high-speed, never low-speed.
    if matches!(d[0], 7 | 9)
        && d[1] == 5
        && (0x81..=0x8f).contains(&d[2])
        && d[3] == 2
        && matches!(size, 8 | 16 | 32 | 64 | 512)
    {
        Some(Endpoint {
            address: d[2],
            size,
        })
    } else {
        None
    }
}

// EFI_USB_IO_PROTOCOL prefix, UEFI 2.11 §17.2.5.
#[repr(C)]
struct Io {
    control: usize,
    bulk: unsafe extern "win64" fn(*mut Io, u8, *mut u8, *mut usize, usize, *mut u32) -> EfiStatus,
    unused: [usize; 6],
    interface: unsafe extern "win64" fn(*mut Io, *mut [u8; 9]) -> EfiStatus,
    endpoint: unsafe extern "win64" fn(*mut Io, u8, *mut [u8; 7]) -> EfiStatus,
}
type Get = unsafe extern "win64" fn(EfiHandle, *const EfiGuid, *mut *mut Io) -> EfiStatus;
type Close = unsafe extern "win64" fn(EfiHandle, *const EfiGuid, EfiHandle, EfiHandle) -> EfiStatus;

struct Lease<'a> {
    bs: &'a EfiBootServices,
    handle: EfiHandle,
    image: EfiHandle,
    io: *mut Io,
    ep: Endpoint,
}

impl<'a> Lease<'a> {
    // SAFETY: the caller supplies live boot services and the running image.
    unsafe fn find(bs: &'a EfiBootServices, image: EfiHandle) -> Option<Self> {
        // SAFETY: these slots follow the x64 EFI_BOOT_SERVICES ABI. Only handles
        // advertising USB_IO are examined. Free the handle array on every exit.
        unsafe {
            let locate: unsafe extern "win64" fn(
                u32,
                *const EfiGuid,
                *mut c_void,
                *mut usize,
                *mut *mut EfiHandle,
            ) -> EfiStatus = transmute(bs.locate_handle_buffer);
            let get: Get = transmute(bs.handle_protocol);
            let open: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                *mut *mut Io,
                EfiHandle,
                EfiHandle,
                u32,
            ) -> EfiStatus = transmute(bs.open_protocol);
            let close: Close = transmute(bs.close_protocol);
            let free: unsafe extern "win64" fn(*mut c_void) -> EfiStatus = transmute(bs.free_pool);
            let mut handles = null_mut();
            let mut count = 0;
            if locate(2, &USB_IO, null_mut(), &mut count, &mut handles) != EFI_SUCCESS
                || handles.is_null()
            {
                return None;
            }
            let mut found = None;
            for &handle in core::slice::from_raw_parts(handles, count.min(128)) {
                let mut io = null_mut();
                let mut d = [0; 9];
                if get(handle, &USB_IO, &mut io) != EFI_SUCCESS
                    || io.is_null()
                    || ((*io).interface)(io, &mut d) != EFI_SUCCESS
                    || !midi_streaming(d)
                {
                    continue;
                }
                // BY_DRIVER only. An existing driver keeps its ownership.
                let mut claimed = null_mut();
                if open(handle, &USB_IO, &mut claimed, image, handle, 0x10) != EFI_SUCCESS {
                    continue;
                }
                if claimed == io {
                    for index in 0..d[4] {
                        let mut desc = [0; 7];
                        if ((*io).endpoint)(io, index, &mut desc) == EFI_SUCCESS {
                            if let Some(ep) = bulk_in(desc) {
                                found = Some(Self {
                                    bs,
                                    handle,
                                    image,
                                    io,
                                    ep,
                                });
                                break;
                            }
                        }
                    }
                }
                if found.is_some() {
                    break;
                }
                if close(handle, &USB_IO, image, handle) != EFI_SUCCESS {
                    break;
                }
            }
            free(handles.cast());
            found
        }
    }

    fn read(&self, packet: &mut [u8; MAX_PACKET]) -> Result<Option<usize>, ()> {
        let mut len = self.ep.size;
        let mut result = 0;
        let mut live = null_mut();
        // SAFETY: check that this claimed interface remains installed before
        // dereferencing it. One synchronous IN into a full max-packet buffer.
        // Timeout zero would wait forever. The 1 ms request is a firmware
        // deadline, not a hard bound on wall-clock latency.
        let status = unsafe {
            let get: Get = transmute(self.bs.handle_protocol);
            if get(self.handle, &USB_IO, &mut live) != EFI_SUCCESS || live != self.io {
                return Err(());
            }
            ((*live).bulk)(
                live,
                self.ep.address,
                packet.as_mut_ptr(),
                &mut len,
                1,
                &mut result,
            )
        };
        match status {
            EFI_TIMEOUT => Ok(None),
            EFI_SUCCESS if result == 0 && len <= self.ep.size => Ok(Some(len)),
            _ => Err(()),
        }
    }

    fn close(self) -> bool {
        // SAFETY: exactly the successful BY_DRIVER tuple. No device protocol
        // dereference or asynchronous callback survives a transfer.
        unsafe {
            let close: Close = transmute(self.bs.close_protocol);
            close(self.handle, &USB_IO, self.image, self.handle) == EFI_SUCCESS
        }
    }
}

#[derive(Default)]
struct State {
    next: u64,
    pos: usize,
    end: usize,
    polls: u64,
    timeouts: u64,
    ignored: u64,
    events: u64,
    failed: bool,
}

impl State {
    // Drain a complete packet before another transfer. Bound work to one
    // transfer and at most 128 four-byte events, delivering one per turn.
    fn poll(
        &mut self,
        now: u64,
        packet: &mut [u8; MAX_PACKET],
        read: impl FnOnce(&mut [u8; MAX_PACKET]) -> Result<Option<usize>, ()>,
    ) -> Option<Event> {
        if self.failed {
            return None;
        }
        if self.pos == self.end {
            if now < self.next {
                return None;
            }
            self.next = now.saturating_add(POLL_US);
            self.polls += 1;
            match read(packet) {
                Ok(None) => {
                    self.timeouts += 1;
                    return None;
                }
                Ok(Some(n)) if n <= packet.len() && n % 4 == 0 => {
                    self.pos = 0;
                    self.end = n;
                }
                _ => {
                    self.failed = true;
                    return Some(Event::AllOff);
                }
            }
        }
        while self.pos < self.end {
            let i = self.pos;
            self.pos += 4;
            if let Some(e) = decode([packet[i], packet[i + 1], packet[i + 2], packet[i + 3]]) {
                self.events += 1;
                return Some(e);
            }
            self.ignored += 1;
        }
        None
    }
}

pub(super) struct Input<'a> {
    device: Option<Lease<'a>>,
    state: State,
    packet: [u8; MAX_PACKET],
}

impl<'a> Input<'a> {
    // SAFETY: live boot services throughout this session.
    pub(super) unsafe fn new(
        bs: &'a EfiBootServices,
        image: EfiHandle,
        sink: &mut super::Sink,
    ) -> Self {
        let device = unsafe { Lease::find(bs, image) };
        if let Some(d) = &device {
            sink.log(format_args!(
                "USB MIDI active ep={:#04x} packet={} cable=0",
                d.ep.address, d.ep.size
            ));
        } else {
            sink.log(format_args!("USB MIDI unavailable"));
        }
        Self {
            device,
            state: State::default(),
            packet: [0; MAX_PACKET],
        }
    }

    pub(super) fn active(&self) -> bool {
        self.device.is_some() && !self.state.failed
    }

    pub(super) fn poll(&mut self, now: u64) -> Option<Event> {
        let device = self.device.as_ref()?;
        self.state
            .poll(now, &mut self.packet, |bytes| device.read(bytes))
    }

    pub(super) fn stop(self, sink: &mut super::Sink) -> bool {
        let Some(device) = self.device else {
            return true;
        };
        let released = device.close();
        let s = self.state;
        sink.log(format_args!(
            "USB MIDI released={released} polls={} events={} ignored={} timeouts={} errors={}",
            s.polls,
            s.events,
            s.ignored,
            s.timeouts,
            u8::from(s.failed)
        ));
        released
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_only_midi_streaming_and_bulk_input() {
        let interface = [9, 4, 2, 0, 2, 1, 3, 0, 0];
        assert!(midi_streaming(interface));
        for (i, v) in [
            (0, 10),
            (1, 5),
            (3, 1),
            (4, 0),
            (4, 31),
            (5, 3),
            (6, 2),
            (7, 2),
        ] {
            let mut bad = interface;
            bad[i] = v;
            assert!(!midi_streaming(bad));
        }
        let endpoint = [9, 5, 0x81, 2, 64, 0, 0];
        assert_eq!(
            bulk_in(endpoint),
            Some(Endpoint {
                address: 0x81,
                size: 64
            })
        );
        assert_eq!(
            bulk_in([7, 5, 0x8f, 2, 0, 2, 0]),
            Some(Endpoint {
                address: 0x8f,
                size: 512
            })
        );
        for (i, v) in [
            (0, 6),
            (1, 4),
            (2, 0x80),
            (2, 0x90),
            (2, 1),
            (3, 3),
            (4, 0),
            (4, 255),
            (5, 4),
        ] {
            let mut bad = endpoint;
            bad[i] = v;
            assert!(bulk_in(bad).is_none());
        }
    }

    #[test]
    fn validates_cable_cin_status_channel_and_data() {
        assert_eq!(
            decode([9, 0x9f, 127, 127]),
            Some(Event::NoteOn {
                channel: 15,
                note: 127,
                velocity: 127
            })
        );
        for p in [[9, 0x93, 0, 0], [8, 0x83, 0, 71]] {
            assert_eq!(
                decode(p),
                Some(Event::NoteOff {
                    channel: 3,
                    note: 0
                })
            );
        }
        for p in [[11, 0xb1, 120, 0], [11, 0xb0, 123, 0], [15, 0xff, 0, 0]] {
            assert_eq!(decode(p), Some(Event::AllOff));
        }
        for p in [
            [0x19, 0x90, 60, 90],
            [8, 0x90, 42, 100],
            [9, 0x80, 42, 100],
            [9, 0x90, 128, 60],
            [9, 0x90, 60, 128],
            [11, 0xb0, 64, 127],
            [15, 0xf8, 0, 0],
            [0, 0, 0, 0],
        ] {
            assert_eq!(decode(p), None);
        }
    }

    #[test]
    fn rate_limits_empty_reads_and_drains_pending_events_in_order() {
        let mut state = State::default();
        let mut bytes = [0; MAX_PACKET];
        assert_eq!(state.poll(0, &mut bytes, |_| Ok(None)), None);
        assert_eq!(state.poll(3999, &mut bytes, |_| panic!()), None);
        assert_eq!(
            state.poll(4000, &mut bytes, |p| {
                p[..12].copy_from_slice(&[15, 0xf8, 0, 0, 9, 0x92, 60, 77, 8, 0x82, 60, 100]);
                Ok(Some(12))
            }),
            Some(Event::NoteOn {
                channel: 2,
                note: 60,
                velocity: 77
            })
        );
        assert_eq!(
            state.poll(5000, &mut bytes, |_| panic!()),
            Some(Event::NoteOff {
                channel: 2,
                note: 60
            })
        );
        assert_eq!(state.poll(7999, &mut bytes, |_| panic!()), None);
        assert_eq!(
            (state.polls, state.timeouts, state.events, state.ignored),
            (2, 1, 2, 1)
        );
        assert_eq!(state.poll(8000, &mut bytes, |_| Ok(Some(0))), None);
        assert_eq!(
            state.poll(12000, &mut bytes, |p| {
                p.fill(0);
                p[508..].copy_from_slice(&[8, 0x80, 0, 0]);
                Ok(Some(MAX_PACKET))
            }),
            Some(Event::NoteOff {
                channel: 0,
                note: 0
            })
        );
    }

    #[test]
    fn bad_transfers_fail_closed_once() {
        for result in [Err(()), Ok(Some(3)), Ok(Some(MAX_PACKET + 4))] {
            let mut state = State::default();
            let mut bytes = [0; MAX_PACKET];
            assert_eq!(state.poll(0, &mut bytes, |_| result), Some(Event::AllOff));
            assert_eq!(state.poll(8000, &mut bytes, |_| panic!()), None);
            assert_eq!(state.polls, 1);
            assert!(state.failed);
        }
    }
}
