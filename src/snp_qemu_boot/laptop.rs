// SPDX-License-Identifier: BSD-3-Clause
// Offline UEFI workstation for supported Intel laptops. Services and the boot volume
// remain owned by firmware. No SNP, ECAM walk, or IOMMU takeover.
use super::*;
use leviathan_efi::console::{tracker::Editor, ConsoleKey};

use leviathan_efi::hda::{HdaDumpFilter, HDA_QUANTUM_FRAMES};
use rnet_efi::uefi_ffi::{EfiBootServices, GopFbInfo};

unsafe fn map_audio(pci: *mut EfiPciIo, sink: &mut Sink) -> Option<HdaDmaLayout> {
    // EFI_PCI_IO_PROTOCOL, common buffer. Retain this allocation and mapping
    // for the life of the guest, including a failed codec probe. The laptop
    // session ends with ResetSystem, never returns a live DMA buffer to EFI.
    let mut cpu = null_mut();
    let mut device = 0;
    let mut token = null_mut();
    let mut bytes = HDA_DMA_PAGES * PAGE_SIZE;
    let status = unsafe { ((*pci).allocate_buffer)(pci, 0, 4, HDA_DMA_PAGES, &mut cpu, 0) };
    if status != EFI_SUCCESS || cpu.is_null() {
        sink.log(format_args!("DMA AllocateBuffer failed {status:#x}"));
        return None;
    }
    let status = unsafe { ((*pci).map)(pci, 2, cpu, &mut bytes, &mut device, &mut token) };
    if status != EFI_SUCCESS || bytes != HDA_DMA_PAGES * PAGE_SIZE {
        sink.log(format_args!(
            "DMA common mapping failed {status:#x} length={bytes}"
        ));
        return None;
    }
    let layout = HdaDmaLayout::with_dma_base(cpu as u64, device)?;
    let status = unsafe { ((*pci).attributes)(pci, 2, 0x0200 | 0x0400, null_mut()) };
    sink.log(format_args!(
        "HDA common buffer {bytes} bytes, translated={} PCI enable={status:#x}",
        cpu as u64 != device
    ));
    (status == EFI_SUCCESS).then_some(layout)
}

unsafe fn audio(bs: &EfiBootServices, sink: &mut Sink) -> Option<HdaController> {
    sink.log(format_args!("USB PCI audio scan"));
    let (bar, scan, _, _, pci) = unsafe { discover_qemu_pci_devices(bs, sink, false) }?;
    let dma = unsafe { map_audio(pci, sink) }?;
    sink.log(format_args!("HDA starting codec probe"));
    let mut hda = match unsafe {
        HdaController::prepare(bar as usize, dma, |us| {
            let _ = (bs.stall)(us as usize);
        })
    } {
        Ok(v) => v,
        Err(e) => {
            sink.log(format_args!("HDA init failed {e:?}"));
            return None;
        }
    };
    hda.set_pci_scan_report(scan);
    let mut report = alloc::string::String::new();
    hda.topology()
        .format_dump(HdaDumpFilter::All, "HDA_DUMP", &mut report);
    for line in report.lines() {
        sink.log(format_args!("{line}"));
    }
    for i in 0..usize::from(hda.topology().pin_len) {
        let pin = hda.topology().pins[i];
        let (ctl, eapd) = hda.read_pin_enables(pin, |us| unsafe {
            let _ = (bs.stall)(us as usize);
        });
        sink.log(format_args!(
            "HDA readback nid={:#04x} ctl={ctl:x?} eapd={eapd:x?}",
            pin.nid
        ));
    }
    Some(hda)
}

fn stop_audio(card: &mut HdaController, sink: &mut Sink, peak: u16) {
    let (lpib, status) = card.stop_output();
    sink.log(format_args!(
        "HDA stop lpib={lpib} status={status:#04x} monitor_peak={peak} xruns={}",
        card.xruns()
    ));
}

pub(super) unsafe fn run(
    system: *mut EfiSystemTable,
    sink: &mut Sink,
    fb: GopFbInfo,
    vol: &mut UefiFatVolume,
) -> ! {
    let bs = unsafe { &*(*system).boot_services };
    let input = unsafe { (*system).con_in };
    let rt = unsafe { (*system).runtime_services as *mut EfiRuntimeServices };
    let mut entries = [FatDirEntry::empty(); MAX_DIR_ENTRIES];
    let skip = vol
        .list_dir("/", &mut entries)
        .map(|n| {
            entries[..n]
                .iter()
                .any(|e| e.name().eq_ignore_ascii_case("SILENT.TXT"))
        })
        .unwrap_or(true);
    let mut hda = if skip {
        sink.log(format_args!("Skipping audio probe"));
        None
    } else {
        unsafe { audio(bs, sink) }
    };
    let mut dsp = BareMetalDspEngine::new_boot_demo();
    let mut tracker = Editor::default();
    let mut console = WorkstationConsole::new(Some(fb));
    let mut router = DualFabricRouter::new(RouterConfig {
        control_ip: CoreIpv4::from(CTRL_VM_IP),
        bytebus_port: DEFAULT_BYTEBUS_PORT,
        control_peer: SocketAddrV4::new(CoreIpv4::from(CTRL_PEER_IP), DEFAULT_RELAY_PORT),
        synth_fabric: None,
        tx_stream: 1,
        rx_stream: 3,
        receive_selected: false,
        session_entropy: 1,
        control_prf_secret: [0; 16],
    })
    .expect("offline router defaults");
    router.set_offline(true);
    if let Some(card) = &hda {
        router.set_hda_topology(*card.topology())
    }
    console.reload_browser(vol);
    tracker.start_workstation(&mut dsp, vol);
    let mut gain = 12u8;
    let mut off = false;
    let mut last_ui = 0;
    let mut soft_us = 0u64;
    let mut no_progress = 0usize;
    let mut monitor_peak = 0u16;
    sink.log(format_args!(
        "USB TRACKER READY audio={} ports=0 score_bpm_tenths={} stopped=true",
        hda.is_some(),
        dsp.bpm_tenths()
    ));
    if let Some(card) = &mut hda {
        card.start_output();
    }
    loop {
        let mut render = |pcm: &mut [[i16; 2]; HDA_QUANTUM_FRAMES]| {
            dsp.render_quantum(None, pcm, None);
            tracker.capture(pcm, dsp.playing());
            // Monitor level is independent of tracker mix and recorded take.
            for sample in pcm.iter_mut().flatten() {
                *sample = (i32::from(*sample) * i32::from(gain) / 100) as i16;
                monitor_peak = monitor_peak.max(sample.unsigned_abs());
            }
        };
        let mut durations = [0; 8];
        let mut n = 0;
        let now = if let Some(card) = &mut hda {
            let us = card.poll_clock_us();
            let count = card.poll_and_fill(8, &mut render, |d| {
                durations[n] = d;
                n += 1;
            });
            if count > 0 {
                no_progress = 0;
            } else {
                no_progress += 1;
            }
            soft_us = us;
            us
        } else {
            render(&mut [[0; 2]; HDA_QUANTUM_FRAMES]);
            soft_us += 1333;
            soft_us
        };
        if no_progress >= 4000 {
            if let Some(card) = &mut hda {
                stop_audio(card, sink, monitor_peak);
            }
            sink.log(format_args!(
                "HDA stream stalled, switching to silent editing"
            ));
            hda = None;
            no_progress = 0;
        }
        for &us in &durations[..n] {
            dsp.record_quantum_duration_us(us);
        }
        tracker.finish_take(vol);
        let xruns = hda.as_ref().map_or(0, HdaController::xruns);
        let timing = dsp.audio_timing(xruns);
        let word = dsp.local_word();
        let stats = QEMU_HEAP.stats();
        if let Some(key) = unsafe { poll_con_in_key(input) } {
            if console.key_activity(&mut router, now) {
                tracker.cancel_confirmation();
                off = false;
            } else if !tracker.visible() && key == ConsoleKey::F10 {
                if off {
                    break;
                }
                off = true;
                console.push_log_line("F10 again to power off. Save first. Any other key cancels.");
            } else {
                off = false;
                match key {
                    ConsoleKey::Char(b';') if tracker.visible() => {
                        gain = gain.saturating_sub(4);
                        tracker.cancel_confirmation();
                    }
                    ConsoleKey::Char(b'\'') if tracker.visible() => {
                        gain = (gain + 4).min(100);
                        tracker.cancel_confirmation();
                    }
                    _ if tracker.input(key, &mut dsp, vol, &mut console) => {}
                    _ => console.handle_key(
                        key,
                        &mut router,
                        &mut dsp,
                        vol,
                        word,
                        timing,
                        stats,
                        now,
                    ),
                }
            }
        }
        if let (Some(card), Some(ov)) = (&mut hda, router.pop_pending_hda_override()) {
            let _ = unsafe {
                card.apply_pin_override(ov, |us| {
                    let _ = (bs.stall)(us as usize);
                })
            };
            if !router.has_pending_hda_overrides() {
                router.set_hda_topology(*card.topology());
            }
        }
        let _ = console.poll_idle_blank(&mut router, now);
        if !console.is_screen_blanked()
            && (console.is_ui_dirty() || now.saturating_sub(last_ui) >= 100_000)
        {
            if tracker.visible() {
                tracker.draw(&mut console, &dsp, timing);
                console.laptop_status(hda.is_some(), gain);
            } else {
                console.refresh_shadow_grid(&router, &dsp, 0, word, timing, stats, now);
            }
            last_ui = now;
        }
        console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET);
        unsafe {
            let _ = (bs.stall)(if hda.is_some() { 250 } else { 1333 });
        }
    }
    if let Some(card) = &mut hda {
        stop_audio(card, sink, monitor_peak);
    }
    sink.log(format_args!(
        "USB power off frames={} xruns={} misses={:?}",
        dsp.rendered_frames(),
        hda.as_ref().map_or(0, HdaController::xruns),
        dsp.audio_timing(0).deadline_misses
    ));
    unsafe {
        if !sink.usb_file.is_null() {
            let _ = ((*sink.usb_file).close)(sink.usb_file);
        }
        ((*rt).reset_system)(2, EFI_SUCCESS, 0, null());
    }
    loop {
        core::hint::spin_loop()
    }
}

// Prefer the firmware's boot console when the dock exposes several GOP handles.
// A console splitter may not expose a linear buffer. In that case use normal GOP discovery.
pub(super) unsafe fn boot_display(st: *mut EfiSystemTable) -> Option<GopFbInfo> {
    use rnet_efi::uefi_ffi::{
        EfiGraphicsOutputProtocol, GopPixelFormat, EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID,
    };
    unsafe {
        let bs = &*(*st).boot_services;
        let handle: unsafe extern "win64" fn(
            EfiHandle,
            *const EfiGuid,
            *mut *mut c_void,
        ) -> EfiStatus = core::mem::transmute(bs.handle_protocol);
        let mut gop = null_mut();
        if handle(
            (*st).console_out_handle,
            &EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID,
            &mut gop,
        ) != EFI_SUCCESS
        {
            return None;
        }
        let mode = (*gop.cast::<EfiGraphicsOutputProtocol>().as_ref()?)
            .mode
            .as_ref()?;
        let info = mode.info.as_ref()?;
        let format = match info.pixel_format {
            0 => GopPixelFormat::Rgbx8,
            1 => GopPixelFormat::Bgrx8,
            _ => return None,
        };
        GopFbInfo::validate_new(
            mode.frame_buffer_base,
            mode.frame_buffer_size,
            info.horizontal_resolution,
            info.vertical_resolution,
            info.pixels_per_scan_line,
            format,
        )
    }
}
