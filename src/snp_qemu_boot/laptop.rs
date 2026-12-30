// SPDX-License-Identifier: BSD-3-Clause
// Offline UEFI workstation for supported Intel and AMD systems. Services and the boot volume
// remain owned by firmware. No SNP, ECAM walk, or IOMMU takeover.
use super::*;
use leviathan_efi::console::{tracker::Editor, ConsoleKey};

#[cfg(not(feature = "workstation-release"))]
use leviathan_efi::hda::HdaDumpFilter;
use leviathan_efi::hda::HDA_QUANTUM_FRAMES;
const RELEASE: bool = cfg!(feature = "workstation-release");
use rnet_efi::uefi_ffi::{EfiBootServices, GopFbInfo};

use leviathan_efi::fat_fs::FatFsError;

// One pause for an entire operation (including verification and directory refresh).
struct SessionVolume<'a> {
    disk: &'a mut dyn FatVolume,
    card: Option<&'a mut HdaController>,
    busy: bool,
    blocked: bool,
    paused: bool,
    failed: bool,
}

impl SessionVolume<'_> {
    fn access(&mut self) -> Result<&mut dyn FatVolume, FatFsError> {
        if self.busy {
            self.blocked = true;
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        if let Some(card) = &mut self.card {
            if !self.paused {
                self.paused = true;
                self.failed = !card.pause_for_usb();
            }
            if self.failed {
                return Err(FatFsError::IoFailure);
            }
        }
        Ok(self.disk)
    }
}

// Only fixed tracker slots and recorder-generated take names are session files.
fn project_path(path: &str) -> bool {
    path.strip_prefix('/')
        .is_some_and(leviathan_efi::fat_fs::tracker_file)
}
#[cfg(all(test, feature = "workstation-release"))]
#[test]
fn restricted_disk() {
    let mut disk = MemFatVolume::new();
    let mut diag = Diagnostics::default();
    let mut turn = Turn::default();
    with_disk(None, &mut disk, false, &mut diag, &mut turn, |v| {
        for path in [
            "/SCOREA.LVT",
            "/SCOREB.LVT",
            "/SONG09.LVT",
            "/TAKE00.WAV",
            "/TAKE99.WAV",
        ] {
            v.write_file(path, b"x").unwrap();
            assert_eq!(v.read_file(path, &mut [0]), Ok(1));
            assert!(v.delete_path(path).is_err());
        }
        for path in [
            "/SONG9.LVT",
            "/SONGAA.LVT",
            "/SONG01.LVT/..",
            "/LIVE.CFG",
            "/LEV0008.TXT",
            "/EFI/BOOT/BOOTX64.EFI",
            "/TAKE0X.WAV",
            "/TAKE00.WAV/../X",
        ] {
            assert!(v.write_file(path, b"x").is_err());
            assert!(v.read_file(path, &mut [0]).is_err());
        }
        assert_eq!(v.tracker_files().unwrap().0.len(), 5);
        assert!(v.mkdir("/X").is_err());
        assert!(v
            .list_dir("/", &mut [FatDirEntry::empty(); MAX_DIR_ENTRIES])
            .is_err());
    });
    assert!(leviathan_efi::fat_fs::is_protected_boot_path(
        "/lev0008.txt"
    ));
}

impl FatVolume for SessionVolume<'_> {
    fn available(&self) -> bool {
        !self.busy
    }
    fn volatile(&self) -> bool {
        self.disk.volatile()
    }
    fn tracker_files(&mut self) -> Result<(alloc::vec::Vec<FatDirEntry>, bool), FatFsError> {
        self.access()?.tracker_files()
    }
    fn list_dir(
        &mut self,
        path: &str,
        out: &mut [FatDirEntry; MAX_DIR_ENTRIES],
    ) -> Result<usize, FatFsError> {
        if RELEASE {
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        self.access()?.list_dir(path, out)
    }
    fn read_file(&mut self, path: &str, out: &mut [u8]) -> Result<usize, FatFsError> {
        if RELEASE && !project_path(path) {
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        self.access()?.read_file(path, out)
    }
    fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), FatFsError> {
        if RELEASE && !project_path(path) {
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        self.access()?.write_file(path, data)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), FatFsError> {
        if RELEASE {
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        self.access()?.mkdir(path)
    }
    fn delete_path(&mut self, path: &str) -> Result<(), FatFsError> {
        if RELEASE {
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        self.access()?.delete_path(path)
    }
}

#[derive(Default, Clone, Copy)]
struct Turn {
    start: u64,
    audio: u64,
    controls: u64,
    display: u64,
    usb: u64,
    playing: bool,
    check: bool,
}

#[derive(Default)]
struct Diagnostics {
    events: [(u64, Turn); 16],
    count: usize,
    max_display: u64,
    max_usb: u64,
    pauses: u32,
    blocked: u32,
    failures: u32,
}
impl Diagnostics {
    fn xrun(&mut self, now: u64, previous: Turn) {
        if let Some(slot) = self.events.get_mut(self.count) {
            *slot = (now, previous);
        }
        self.count += 1;
    }
    fn log(&self, sink: &mut Sink) {
        sink.log(format_args!("USB timing pauses={} blocked={} pause_failures={} max_usb_us={} max_display_us={} xrun_events={} omitted={}",self.pauses,self.blocked,self.failures,self.max_usb,self.max_display,self.count,self.count.saturating_sub(self.events.len())));
        for &(at, t) in self.events.iter().take(self.count) {
            sink.log(format_args!("HDA xrun at_us={at} gap_us={} audio_us={} controls_us={} usb_us={} display_us={} playing={} check={}",at.saturating_sub(t.start),t.audio,t.controls,t.usb,t.display,t.playing,t.check));
        }
    }
}

// Pause lazily so ordinary editing and polling never interrupt the stream.
fn with_disk(
    card: Option<&mut HdaController>,
    disk: &mut dyn FatVolume,
    busy: bool,
    diag: &mut Diagnostics,
    turn: &mut Turn,
    action: impl FnOnce(&mut dyn FatVolume),
) -> bool {
    let mut io = SessionVolume {
        disk,
        card,
        busy,
        blocked: false,
        paused: false,
        failed: false,
    };
    let start = io.card.as_mut().map_or(0, |c| c.poll_clock_us());
    action(&mut io);
    if io.paused {
        if let Some(card) = io.card {
            if !io.failed {
                card.resume_after_usb();
            }
            let elapsed = card.poll_clock_us().saturating_sub(start);
            turn.usb += elapsed;
            diag.max_usb = diag.max_usb.max(elapsed);
            diag.pauses += 1;
            diag.failures += u32::from(io.failed);
        }
    }
    diag.blocked += u32::from(io.blocked);
    io.blocked
}

mod dma;
mod midi;
#[cfg(target_os = "uefi")]
pub(super) use dma::panic_stop;

// Keep the controller and its EFI resources together until terminal teardown.
struct Audio<'a> {
    card: HdaController,
    lease: dma::Lease<'a>,
}
impl core::ops::Deref for Audio<'_> {
    type Target = HdaController;
    fn deref(&self) -> &HdaController {
        &self.card
    }
}
impl core::ops::DerefMut for Audio<'_> {
    fn deref_mut(&mut self) -> &mut HdaController {
        &mut self.card
    }
}

unsafe fn audio<'a>(
    bs: &'a EfiBootServices,
    image: EfiHandle,
    sink: &mut Sink,
) -> Option<Audio<'a>> {
    sink.log(format_args!("USB PCI audio scan"));
    let (bar, scan, _, _, handle) = unsafe { discover_qemu_pci_devices(bs, sink, false) }?;
    let expected = scan
        .candidates
        .iter()
        .find(|c| c.selected && c.bar0_phys == bar)?;
    let Some(mut lease) = (unsafe { dma::Lease::claim(bs, image, handle) }) else {
        sink.log(format_args!("HDA PCI claim unavailable, staying silent"));
        return None;
    };
    let card = lease
        .configure(bar, expected, sink)
        .and_then(|layout| unsafe { prepare_audio(bs, sink, expected, scan, layout) });
    match card {
        Some(card) => Some(Audio { card, lease }),
        None => {
            lease.finish(sink);
            sink.log(format_args!("HDA setup declined, staying silent"));
            None
        }
    }
}

unsafe fn prepare_audio(
    bs: &EfiBootServices,
    sink: &mut Sink,
    expected: &leviathan_efi::hda::HdaPciCandidate,
    scan: HdaPciScanReport,
    dma: HdaDmaLayout,
) -> Option<HdaController> {
    sink.log(format_args!("HDA starting codec probe"));
    let mut hda = match unsafe {
        HdaController::prepare_for_controller(
            expected.bar0_phys as usize,
            dma,
            Some(expected),
            |us| {
                let _ = (bs.stall)(us as usize);
            },
        )
    } {
        Ok(v) => v,
        Err(e) => {
            sink.log(format_args!("HDA init failed {e:?}"));
            return None;
        }
    };
    if expected.amd_analog() {
        let t = hda.topology();
        sink.log(format_args!(
            "AMD HDA analog codec={:#010x} external_pins={}",
            t.active_vendor_device_id, t.pin_total
        ));
    }
    hda.set_pci_scan_report(scan);
    #[cfg(not(feature = "workstation-release"))]
    {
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
    }
    let t = hda.topology();
    if scan
        .candidates
        .iter()
        .any(|c| c.selected && c.device_id == 0x0f04)
    {
        if !leviathan_efi::hda::hp15_headphones(t.active_vendor_device_id, t.active_subsystem_id) {
            sink.log(format_args!(
                "HP headphone profile unavailable, staying silent"
            ));
            return None;
        }
        let Ok([sense, mux, ctl, spk, tag, fmt, dl, dr, ml, mr, hl, hr]) =
            hda.hp15_readback(|us| unsafe {
                let _ = (bs.stall)(us as usize);
            })
        else {
            sink.log(format_args!("HP headphone route readback failed"));
            return None;
        };
        sink.log(format_args!("HP21 sense={sense:#010x} mux={mux:#x} ctl={ctl:#x} speaker14={spk:#x} tag={tag:#x} fmt={fmt:#x} dac02={dl:x}/{dr:x} mix0c={ml:x}/{mr:x} jack21={hl:x}/{hr:x}"));
        if ctl != 0
            || spk & 0x40 != 0
            || mux != 0
            || tag != 0x10
            || fmt != 0x11
            || (dl | dr | ml | mr) & 0x80 != 0
            || hl != 0x80
            || hr != 0x80
        {
            sink.log(format_args!(
                "HP headphone path unavailable, staying silent"
            ));
            return None;
        }
    }
    Some(hda)
}

// Quiet 200 Hz, 400 ms, 50 ms ramps. Integer arithmetic keeps this test
// independent of the tracker, floating-point backend and recording path.
const CHECK_FRAMES: u32 = 19_200;
fn check_sample(frame: u32) -> i16 {
    if frame >= CHECK_FRAMES {
        return 0;
    }
    let phase = (frame % 120) as i32;
    let env = frame.min(CHECK_FRAMES - 1 - frame).min(2400) as i64;
    let wave = i64::from(phase * (120 - phase));
    let s = (wave * env * 2400 / (3600 * 2400)) as i16;
    if frame % 240 < 120 {
        s
    } else {
        -s
    }
}

#[cfg(test)]
#[test]
fn jack_check_is_bounded_balanced_and_fades() {
    let samples: alloc::vec::Vec<_> = (0..CHECK_FRAMES).map(check_sample).collect();
    assert_eq!(samples[0], 0);
    assert_eq!(samples[CHECK_FRAMES as usize - 1], 0);
    assert_eq!(check_sample(CHECK_FRAMES), 0);
    assert_eq!(samples.iter().copied().max(), Some(2400));
    assert_eq!(samples.iter().copied().min(), Some(-2400));
    assert!(samples.iter().map(|s| i64::from(*s)).sum::<i64>().abs() < 5000);
}

fn stop_audio(audio: Audio<'_>, sink: &mut Sink, peak: u16, bs: &EfiBootServices) {
    let Audio { mut card, lease } = audio;
    let (lpib, status) = card.stop_output();
    let t = card.topology();
    let mute =
        if leviathan_efi::hda::hp15_headphones(t.active_vendor_device_id, t.active_subsystem_id) {
            let verified = card
                .hp15_output(false, |us| unsafe {
                    let _ = (bs.stall)(us as usize);
                })
                .is_ok();
            Some(verified)
        } else {
            None
        };
    let xruns = card.xruns();
    lease.finish(sink);
    if let Some(verified) = mute {
        sink.log(format_args!("HP21 stop mute_verified={verified}"));
    }
    sink.log(format_args!(
        "HDA stop lpib={lpib} status={status:#04x} monitor_peak={peak} xruns={xruns}"
    ));
}

pub(super) unsafe fn run(
    image: EfiHandle,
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
    let mut midi = unsafe { midi::Input::new(bs, image, sink) };
    let mut mouse = unsafe { pointer::Mouse::new(bs, image, sink) };
    let mut hda = if skip {
        sink.log(format_args!("Skipping audio probe"));
        None
    } else {
        unsafe { audio(bs, image, sink) }
    };
    let mut dsp = BareMetalDspEngine::new_boot_demo();
    let mut tracker = Editor::default();

    let mut console = WorkstationConsole::new(Some(fb));
    tracker.prepare_visuals(&console);
    #[cfg(not(feature = "workstation-release"))]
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
    #[cfg(not(feature = "workstation-release"))]
    {
        router.set_offline(true);
        if let Some(card) = &hda {
            router.set_hda_topology(*card.topology())
        }
        console.reload_browser(vol);
    }
    tracker.start_workstation(&mut dsp, vol);
    tracker.midi_available(midi.active(), &mut console);
    let hp = hda.as_ref().is_some_and(|c| {
        leviathan_efi::hda::hp15_headphones(
            c.topology().active_vendor_device_id,
            c.topology().active_subsystem_id,
        )
    });
    let amd = hda.as_ref().is_some_and(|c| {
        c.topology()
            .pci
            .candidates
            .iter()
            .any(|p| p.selected && p.amd_analog())
    });
    let mut gain = if RELEASE || hp || amd { 0u8 } else { 4 };
    let mut jack_open = false;
    let mut opens = 0u32;
    let mut closes = 0u32;
    let mut check_start = None;
    let mut allow_check_at = 0;
    let mut second = false;
    let mut check_pos = CHECK_FRAMES;
    let mut secondary_checks = 0u32;
    let mut check_peak = 0u16;
    let mut level_changes = 0u32;
    let mut last_level = gain;
    let mut zero_mutes = 0u32;
    let mut monitor_level = i32::from(gain) * 1000;
    let mut checks = 0u32;
    let mut live_blocks = 0u64;
    let mut live_peak = 0u16;
    let mut max_us = 0u64;
    let mut total_us = 0u64;
    let mut measured = 0u64;
    let mut ringing = 0usize;
    let mut saved_xruns = 0;
    let mut started = false;
    let mut muted = false;
    let mut off = false;
    #[cfg(feature = "workstation-release")]
    let mut power_deadline = 0u64;
    let mut last_ui = 0;
    let mut diag = Diagnostics::default();
    let mut turn = Turn::default();
    let mut soft_us = 0u64;
    let mut no_progress = 0usize;
    let mut monitor_peak = 0u16;
    if RELEASE {
        sink.log(format_args!("PROFILE workstation-release tracker-only"));
    }
    sink.log(format_args!(
        "USB TRACKER READY audio={} ports=0 score_bpm_tenths={} stopped=true",
        hda.is_some(),
        dsp.bpm_tenths()
    ));
    if let Some(card) = &mut hda {
        card.start_output();
    }
    loop {
        let was_ringing = ringing != 0;
        let mut render = |pcm: &mut [[i16; 2]; HDA_QUANTUM_FRAMES]| {
            let playing = dsp.playing() || dsp.midi_monitor();
            started |= playing;
            let testing = !playing && check_pos < CHECK_FRAMES;
            if playing {
                check_pos = CHECK_FRAMES;
                live_blocks += 1;
            }
            if started {
                tracker.render_local(&mut dsp, pcm);
                tracker.capture(pcm, dsp.playing());
            } else {
                pcm.fill([0; 2]);
            }
            // The test and song share one monitor gain after recording.
            let target = i32::from(gain) * 1000;
            let mut peak = 0;
            for pair in pcm {
                if testing {
                    *pair = [check_sample(check_pos); 2];
                    check_pos += 1;
                } else if !playing {
                    // Recording sees the original tails, the stopped monitor does not.
                    *pair = [0; 2];
                }
                // Smooth key changes without stepping between stereo channels.
                monitor_level += (target - monitor_level).clamp(-20, 20);
                for sample in pair {
                    *sample = ((i64::from(*sample) * i64::from(monitor_level)) / 100_000) as i16;
                    peak = peak.max(sample.unsigned_abs());
                }
            }
            if testing {
                check_peak = check_peak.max(peak);
            }
            if playing {
                live_peak = live_peak.max(peak);
            }
            ringing = if peak > 0 {
                leviathan_efi::hda::HDA_PERIOD_COUNT
            } else {
                ringing.saturating_sub(1)
            };
            monitor_peak = monitor_peak.max(peak);
        };
        let mut durations = [0; 8];
        let mut n = 0;
        let mut overload = false;
        let now = if let Some(card) = &mut hda {
            let before = card.xruns();
            let us = card.poll_clock_us();
            let count = card.poll_and_fill(8, &mut render, |d| {
                durations[n] = d;
                n += 1;
            });
            // Detect a ring lap, including stalls inside this batch. A
            // stalled poll must not keep replaying stale audio.
            let elapsed = card.poll_clock_us().saturating_sub(us);
            if card.xruns() != before {
                diag.xrun(us, turn);
            }
            turn = Turn {
                start: us,
                audio: elapsed,
                ..Turn::default()
            };
            overload = (was_ringing || ringing != 0)
                && (card.xruns() != before
                    || elapsed >= (leviathan_efi::hda::HDA_PERIOD_COUNT as u64 - 1) * 1_333);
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
        if check_start.is_some_and(|start| now.saturating_sub(start) >= 500_000) && !dsp.playing() {
            // Bound the audible window independently of rendered frame count.
            overload |= check_pos < CHECK_FRAMES || ringing != 0;
        }
        if dsp.playing() || (check_pos >= CHECK_FRAMES && ringing == 0) {
            check_start = None;
        }
        if overload || no_progress >= 4000 {
            if let Some(card) = hda.take() {
                saved_xruns = card.xruns();
                stop_audio(card, sink, monitor_peak, bs);
            }
            muted = true;
            sink.log(format_args!(
                "HDA cutout overload={overload} live_blocks={live_blocks} peak={live_peak} batch_us={}", turn.audio
            ));
            no_progress = 0;
        }
        for &us in &durations[..n] {
            if started {
                max_us = max_us.max(us);
                total_us = total_us.saturating_add(us);
                measured += 1;
                dsp.record_quantum_duration_us(us);
            }
        }
        let mut busy = hda.is_some()
            && (dsp.playing()
                || dsp.midi_monitor()
                || check_start.is_some()
                || ringing != 0
                || jack_open);
        if !busy && tracker.take_pending() {
            with_disk(
                hda.as_deref_mut(),
                vol,
                false,
                &mut diag,
                &mut turn,
                |disk| tracker.finish_take(disk),
            );
        }
        let xruns = hda.as_deref().map_or(saved_xruns, HdaController::xruns);
        let timing = dsp.audio_timing(xruns);
        #[cfg(not(feature = "workstation-release"))]
        let word = dsp.local_word();
        #[cfg(not(feature = "workstation-release"))]
        let stats = QEMU_HEAP.stats();
        #[cfg(feature = "workstation-release")]
        if off && now >= power_deadline {
            off = false;
            tracker.power_prompt(&mut console, false);
        }
        // Service firmware USB outside the timed renderer. Deliver at most one event
        // after a rendered block so a packed Note On and Off get distinct gates.
        if n > 0 || hda.is_none() {
            if let Some(event) = midi.poll(now) {
                match event {
                    midi::Event::NoteOn {
                        channel,
                        note,
                        velocity,
                    } if !off && check_start.is_none() => {
                        tracker.midi_input(&mut console, &mut dsp, channel, note, velocity)
                    }
                    midi::Event::NoteOn { .. } => {}
                    midi::Event::NoteOff { channel, note } => dsp.midi_off(channel, note),
                    midi::Event::AllOff => dsp.midi_silence(),
                }
                tracker.midi_available(midi.active(), &mut console);
            }
        }
        busy |= hda.is_some() && dsp.midi_monitor();
        let pointer_event = mouse.poll(now, &mut tracker);
        if let Some((dx, dy, left, right)) = pointer_event {
            #[cfg(not(feature = "workstation-release"))]
            let waking = console.key_activity(&mut router, now);
            #[cfg(feature = "workstation-release")]
            let waking = false;
            if !off && !waking && check_start.is_none() {
                tracker.pointer(&mut console, &mut dsp, dx, dy, left, right);
            } else {
                tracker.suppress_pointer(left, right);
            }
        }
        if !off && check_start.is_none() {
            tracker.tick_automation(&mut console, &mut dsp);
        }
        if let Some(key) = tracker
            .take_file_key()
            .or_else(|| unsafe { poll_con_in_key(input) })
        {
            tracker.cancel_drag();
            #[cfg(feature = "workstation-release")]
            {
                if off {
                    if key == ConsoleKey::F10 {
                        break;
                    }
                    off = false;
                    tracker.power_prompt(&mut console, false);
                    if key != ConsoleKey::Char(92) {
                        continue;
                    }
                } else if key == ConsoleKey::F3 && tracker.can_power_off() {
                    dsp.midi_silence();
                    off = true;
                    power_deadline = now.saturating_add(5_000_000);
                    tracker.power_prompt(&mut console, true);
                    continue;
                }
            }
            if key == ConsoleKey::Char(92) && hda.is_some() {
                if let Some(card) = hda.take() {
                    saved_xruns = card.xruns();
                    stop_audio(card, sink, monitor_peak, bs);
                }
                gain = 0;
                muted = true;
                sink.log(format_args!("Manual monitor cutout"));
            } else {
                #[cfg(not(feature = "workstation-release"))]
                {
                    if console.key_activity(&mut router, now) {
                        tracker.cancel_confirmation();
                        off = false;
                        continue;
                    }
                    if !tracker.visible() && key == ConsoleKey::F10 {
                        if off {
                            break;
                        }
                        off = true;
                        console.push_log_line(
                            "F10 again to power off. Save first. Any other key cancels.",
                        );
                        continue;
                    }
                    off = false;
                }
                match key {
                    ConsoleKey::Char(b' ') if check_start.is_some() && !dsp.playing() => {
                        check_pos = CHECK_FRAMES;
                        check_start = None;
                        tracker.cancel_confirmation();
                    }
                    ConsoleKey::Char(ch @ (b'k' | b'K' | b'l' | b'L'))
                        if !RELEASE
                            && (hp || ch.eq_ignore_ascii_case(&b'k'))
                            && tracker.visible()
                            && !tracker.browsing()
                            && !dsp.playing()
                            && !dsp.midi_monitor()
                            && hda.is_some() =>
                    'check: {
                        // Require a quiet interval between presses, including EFI auto-repeat.
                        let ready = gain > 0 && check_start.is_none() && now >= allow_check_at;
                        allow_check_at = now.saturating_add(650_000);
                        if !ready {
                            break 'check;
                        }
                        let want_second = ch.eq_ignore_ascii_case(&b'l');
                        if want_second != second {
                            if let Some(card) = &mut hda {
                                if card
                                    .hp15_select(want_second, |us| unsafe {
                                        let _ = (bs.stall)(us as usize);
                                    })
                                    .is_err()
                                {
                                    saved_xruns = card.xruns();
                                    stop_audio(hda.take().unwrap(), sink, monitor_peak, bs);
                                    sink.log(format_args!("HP21 mux switch failed"));
                                    muted = true;
                                    break 'check;
                                }
                                #[cfg(not(feature = "workstation-release"))]
                                router.set_hda_topology(*card.topology());
                                second = want_second;
                            }
                        }
                        check_start = Some(now);
                        check_pos = 0;
                        checks += 1;
                        secondary_checks += u32::from(second);
                        tracker.cancel_confirmation();
                    }
                    ConsoleKey::Char(b';') if tracker.visible() && !tracker.browsing() => {
                        gain = gain.saturating_sub(2);
                        last_level = gain;
                        level_changes += 1;
                        zero_mutes += u32::from(gain == 0);
                        tracker.cancel_confirmation();
                    }
                    ConsoleKey::Char(b'\'') if tracker.visible() && !tracker.browsing() => {
                        gain = (gain + 2).min(100);
                        last_level = gain;
                        level_changes += 1;
                        tracker.cancel_confirmation();
                    }
                    _ => {
                        let blocked = with_disk(
                            hda.as_deref_mut(),
                            vol,
                            busy,
                            &mut diag,
                            &mut turn,
                            |disk| {
                                #[cfg(feature = "workstation-release")]
                                tracker.input(key, &mut dsp, disk, &mut console);
                                #[cfg(not(feature = "workstation-release"))]
                                if !tracker.input(key, &mut dsp, disk, &mut console) {
                                    console.handle_key(
                                        key,
                                        &mut router,
                                        &mut dsp,
                                        disk,
                                        word,
                                        timing,
                                        stats,
                                        now,
                                    );
                                }
                            },
                        );
                        if !RELEASE && blocked {
                            console.push_log_line("USB busy: stop playback, wait for silence and retry. F5 refreshes files.");
                        }
                    }
                }
            }
        }
        if diag.failures != 0 {
            if let Some(card) = hda.take() {
                saved_xruns = card.xruns();
                stop_audio(card, sink, monitor_peak, bs);
                gain = 0;
                muted = true;
                sink.log(format_args!("HDA pause timeout, audio cut"));
            }
        }
        if gain == 0 || hda.is_none() {
            check_start = None;
            check_pos = CHECK_FRAMES;
        }
        if hp && hda.is_some() {
            let want_open =
                gain != 0 && (dsp.playing() || dsp.midi_monitor() || check_start.is_some());
            if want_open != jack_open {
                let card = hda.as_mut().unwrap();
                if card
                    .hp15_output(want_open, |us| unsafe {
                        let _ = (bs.stall)(us as usize);
                    })
                    .is_err()
                {
                    saved_xruns = card.xruns();
                    stop_audio(hda.take().unwrap(), sink, monitor_peak, bs);
                    muted = true;
                    gain = 0;
                    sink.log(format_args!("HP21 gate failure requested_open={want_open}"));
                    continue;
                }
                jack_open = want_open;
                if jack_open {
                    opens += 1;
                } else {
                    closes += 1;
                }
                #[cfg(not(feature = "workstation-release"))]
                router.set_hda_topology(*card.topology());
            }
        }
        #[cfg(not(feature = "workstation-release"))]
        if let (Some(card), Some(ov)) = (&mut hda, router.pop_pending_hda_override()) {
            // The HP monitor owns the jack. Shell overrides must not bypass mute.
            if hp {
                router.set_hda_topology(*card.topology());
                continue;
            }
            let _ = unsafe {
                card.apply_pin_override(ov, |us| {
                    let _ = (bs.stall)(us as usize);
                })
            };
            if !router.has_pending_hda_overrides() {
                router.set_hda_topology(*card.topology());
            }
        }
        let ui_start = hda.as_mut().map_or(now, |c| c.poll_clock_us());
        turn.controls = ui_start.saturating_sub(now + turn.audio + turn.usb);
        turn.playing = dsp.playing();
        turn.check = check_start.is_some();
        #[cfg(not(feature = "workstation-release"))]
        let _ = console.poll_idle_blank(&mut router, now);
        if !console.is_screen_blanked()
            && (console.is_ui_dirty() || now.saturating_sub(last_ui) >= 100_000)
        {
            if tracker.visible() {
                tracker.draw(&mut console, &dsp, timing);
                if !tracker.browsing() {
                    console.laptop_status(
                        hda.is_some(),
                        gain,
                        muted,
                        hp.then_some(second),
                        check_start.is_some(),
                        jack_open,
                    );
                }
            } else {
                console.hide_pointer();
                #[cfg(not(feature = "workstation-release"))]
                console.refresh_shadow_grid(&router, &dsp, 0, word, timing, stats, now);
            }
            last_ui = now;
        }
        console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET.min(32));
        if !off && !console.is_screen_blanked() && n <= 1 {
            tracker.visual_slice(&mut console, &dsp, ui_start);
        }
        if let Some(card) = &mut hda {
            turn.display = card.poll_clock_us().saturating_sub(ui_start);
            diag.max_display = diag.max_display.max(turn.display);
        }
        // On the HP, one 1,333 us block took ~977 us. Sleep only on
        // empty polls so a busy tracker can catch up after firmware work.
        if n == 0 {
            unsafe {
                let _ = (bs.stall)(if hda.is_some() { 100 } else { 1333 });
            }
        }
    }
    if let Some(card) = hda.take() {
        saved_xruns = card.xruns();
        stop_audio(card, sink, monitor_peak, bs);
    }
    midi.stop(sink);
    mouse.stop(sink);
    diag.log(sink);
    let frames = tracker.visual_frames();
    sink.log(format_args!(
        "Visual frames gyre={} scope={} ribbon={}",
        frames[0], frames[1], frames[2]
    ));
    if hp {
        sink.log(format_args!(
            "HP21 verified transitions open={opens} mute={closes}"
        ));
    }
    sink.log(format_args!(
        "Monitor keys={level_changes} last_user_gain={last_level} zero_requests={zero_mutes}"
    ));
    sink.log(format_args!(
        "Check peak={check_peak} alternate={secondary_checks} selected={} ring={}",
        if second { 1 } else { 0 },
        leviathan_efi::hda::HDA_PERIOD_COUNT
    ));
    sink.log(format_args!("Monitor checks={checks} music_blocks={live_blocks} music_peak={live_peak} mix_peak={} gain={gain} mean_us={} max_us={max_us} sse2={}",dsp.peak_abs_pcm(),total_us/measured.max(1),cfg!(target_feature="sse2")));
    sink.log(format_args!(
        "USB power off frames={} xruns={} misses={:?}",
        dsp.rendered_frames(),
        hda.as_deref().map_or(saved_xruns, HdaController::xruns),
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

#[cfg(test)]
#[test]
fn busy_disk_preserves_files_and_cached_navigation() {
    let mut disk = MemFatVolume::new();
    disk.write_file("/OLD", b"ok").unwrap();
    let mut diag = Diagnostics::default();
    let mut turn = Turn::default();
    let mut editor = Editor::default();
    let mut console = WorkstationConsole::new(None);
    let mut dsp = BareMetalDspEngine::new_boot_demo();
    editor.start_workstation(&mut dsp, &mut disk);
    assert!(!with_disk(
        None,
        &mut disk,
        true,
        &mut diag,
        &mut turn,
        |v| {
            for key in [
                ConsoleKey::F2,
                ConsoleKey::F4,
                ConsoleKey::F4,
                ConsoleKey::F3,
                ConsoleKey::F3,
                ConsoleKey::Escape,
            ] {
                assert!(editor.input(key, &mut dsp, v, &mut console));
            }
        }
    ));
    assert!(with_disk(
        None,
        &mut disk,
        true,
        &mut diag,
        &mut turn,
        |v| {
            assert!(v
                .list_dir("/", &mut [FatDirEntry::empty(); MAX_DIR_ENTRIES])
                .is_err());
            assert!(v.read_file("/SCOREA.LVT", &mut [0; 2]).is_err());
            assert!(v.read_file("/OLD", &mut [0; 2]).is_err());
            assert!(v.write_file("/OLD", b"no").is_err());
            assert!(v.mkdir("/NEW").is_err());
            assert!(v.delete_path("/OLD").is_err());
        }
    ));
    let mut buf = [0; 2];
    assert_eq!(disk.read_file("/OLD", &mut buf), Ok(2));
    assert_eq!(&buf, b"ok");
}

#[cfg(test)]
#[test]
fn xrun_history_is_bounded_and_keeps_first_stall() {
    let mut diag = Diagnostics::default();
    for i in 0..20 {
        diag.xrun(
            50_000 + i,
            Turn {
                display: 49_000 + i,
                ..Turn::default()
            },
        );
    }
    assert_eq!(diag.count, 20);
    assert_eq!(diag.events[0].0, 50_000);
    assert_eq!(diag.events[15].1.display, 49_015);
}
