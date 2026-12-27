// SPDX-License-Identifier: BSD-3-Clause
//! Zero-stack, in-place heap-initialized `SongPlayer` + `SynthRack` 48 kHz
//! 64-sample bare-metal DSP engine with live ByteBus LAN synthesis modulation
//! and a 32-bin callback load histogram populating `BBC1` `AudioTiming`.

use alloc::alloc::{alloc, handle_alloc_error, Layout};
use alloc::boxed::Box;
use core::mem::MaybeUninit;

use leviathan_core::bytebus_lan::{AudioTiming, MAX_LOAD_P99_PERMILLE, MAX_VALUE};
use leviathan_core::{
    EngineConfig, LaunchTarget, NoteCell, Pattern, PatternChain, SongPlayer, NUM_LANES,
};
use leviathan_dsp::{
    CaptureSamples, LaneChannel, LanePatch, MachineKind, SynthRack, DEFAULT_LANE_CHANNELS,
    DEFAULT_LANE_PATCHES,
};

use crate::hda::{quantize_stereo_i16, HDA_QUANTUM_FRAMES, HDA_SAMPLE_RATE};

/// Nominal wall-clock budget of one 64-sample quantum at 48 kHz (`1,333.33 us`).
pub const QUANTUM_BUDGET_US: u64 = 1_333;
const HIST_BINS: usize = 32;
/// Each histogram bin spans `125` permille (`12.5%` callback load; 32 bins = `0..=4000`).
const HIST_BIN_WIDTH_PERMILLE: u32 = 125;

/// Heap-owned bare-metal Leviathan synthesis session.
///
/// Both [`Pattern`] and [`SynthRack`] (< 360 KiB) are constructed directly in
/// heap/UEFI page memory via `Pattern::init` and `SynthRack::init` so neither
/// type ever materializes on the small UEFI boot stack.
pub struct BareMetalDspEngine {
    player: SongPlayer,
    patterns: Box<[Pattern; 1]>,
    rack: Box<SynthRack>,
    bus_clock_high: bool,
    bus_publications: u64,
    local_word: Option<u8>,
    callbacks: u64,
    deadline_misses: u64,
    load_hist: [u32; HIST_BINS],
    rendered_frames: u64,
    non_silent_frames: u64,
    peak_abs_pcm: i16,
}

impl core::fmt::Debug for BareMetalDspEngine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BareMetalDspEngine")
            .field("bus_publications", &self.bus_publications)
            .field("local_word", &self.local_word)
            .field("callbacks", &self.callbacks)
            .field("deadline_misses", &self.deadline_misses)
            .field("rendered_frames", &self.rendered_frames)
            .field("non_silent_frames", &self.non_silent_frames)
            .field("peak_abs_pcm", &self.peak_abs_pcm)
            .finish()
    }
}

impl BareMetalDspEngine {
    /// Allocates and initializes the 8-lane `SynthRack` and boot score in place
    /// at 48 kHz (`124.0 BPM`) without stack temporaries.
    pub fn new_boot_demo() -> Self {
        let bpm = 124.0_f64;
        let patterns = alloc_boot_pattern_in_place();
        let mut rack = alloc_synth_rack_in_place(HDA_SAMPLE_RATE as f32);

        let mut patches: [LanePatch; NUM_LANES] = DEFAULT_LANE_PATCHES;
        patches[0] = LanePatch::for_machine(MachineKind::KickDrum);
        patches[1] = LanePatch::for_machine(MachineKind::ByteBusR2r);
        patches[2] = LanePatch::for_machine(MachineKind::FourOpFm);
        patches[3] = LanePatch::for_machine(MachineKind::OtisTwin);

        let mut channels: [LaneChannel; NUM_LANES] = DEFAULT_LANE_CHANNELS;
        channels[0] = LaneChannel {
            level: 0.78_f32,
            pan: 0.0_f32,
            delay_send: 0.0_f32,
            fx_send: 0.0_f32,
        };
        channels[1] = LaneChannel {
            level: 0.65_f32,
            pan: -0.25_f32,
            delay_send: 0.18_f32,
            fx_send: 0.0_f32,
        };
        channels[2] = LaneChannel {
            level: 0.68_f32,
            pan: 0.20_f32,
            delay_send: 0.08_f32,
            fx_send: 0.0_f32,
        };
        channels[3] = LaneChannel {
            level: 0.52_f32,
            pan: 0.05_f32,
            delay_send: 0.25_f32,
            fx_send: 0.0_f32,
        };

        rack.set_lane_patches(patches);
        rack.set_lane_channels(channels);
        rack.set_tempo(bpm);
        rack.reset_voices();

        let mut chain = PatternChain::default();
        let _ = chain.push(0);

        let mut player = SongPlayer::new(EngineConfig {
            bpm,
            sample_rate: f64::from(HDA_SAMPLE_RATE),
            ..EngineConfig::default()
        });
        player.set_chain(chain);
        player.launch(LaunchTarget::Chain, 1);
        player.evaluator.playing = true;

        Self {
            player,
            patterns,
            rack,
            bus_clock_high: false,
            bus_publications: 0,
            local_word: None,
            callbacks: 0,
            deadline_misses: 0,
            load_hist: [0u32; HIST_BINS],
            rendered_frames: 0,
            non_silent_frames: 0,
            peak_abs_pcm: 0,
        }
    }

    #[inline]
    pub const fn local_word(&self) -> Option<u8> {
        self.local_word
    }

    #[inline]
    pub const fn bus_publications(&self) -> u64 {
        self.bus_publications
    }

    #[inline]
    pub const fn callbacks(&self) -> u64 {
        self.callbacks
    }

    #[inline]
    pub const fn rendered_frames(&self) -> u64 {
        self.rendered_frames
    }

    #[inline]
    pub const fn non_silent_frames(&self) -> u64 {
        self.non_silent_frames
    }

    #[inline]
    pub const fn peak_abs_pcm(&self) -> i16 {
        self.peak_abs_pcm
    }

    /// Synthesizes one 64-frame (`1.333 ms` @ 48 kHz) stereo PCM block, folding
    /// `remote_word` into `SynthRack::render_session_with_lan_word` while
    /// preserving local Score v3 register clocks.
    pub fn render_quantum(
        &mut self,
        remote_word: Option<u8>,
        out_pcm: &mut [[i16; 2]; HDA_QUANTUM_FRAMES],
        render_elapsed_us: Option<u64>,
    ) {
        let samples = CaptureSamples::default();
        let pattern_slice = self.patterns.as_slice();

        for slot in out_pcm.iter_mut() {
            let (cv, retrigger) = self.player.step_sample(pattern_slice);
            if retrigger {
                self.rack.retrigger_gates();
            }
            if cv.run_v > 2.5_f32 {
                let high = cv.bytebus_v[8] > 5.0_f32;
                if high && !self.bus_clock_high {
                    self.bus_publications = self.bus_publications.saturating_add(1).min(MAX_VALUE);
                }
                self.bus_clock_high = high;

                let mut raw_word = 0u8;
                for (bit, &v) in cv.bytebus_v[..8].iter().enumerate() {
                    raw_word |= u8::from(v > 5.0_f32) << bit;
                }
                // Local publisher always reports the raw local score word, never `remote_word`.
                self.local_word = Some(raw_word);
            } else {
                self.local_word = None;
            }

            let ((left, right), _) =
                self.rack
                    .render_session_with_lan_word(&cv, &samples, None, &mut [], remote_word);
            let pcm = quantize_stereo_i16(left, right);
            *slot = pcm;

            self.rendered_frames = self.rendered_frames.saturating_add(1);
            let peak_frame = abs_i16_sat(pcm[0]).max(abs_i16_sat(pcm[1]));
            if peak_frame > 0 {
                self.non_silent_frames = self.non_silent_frames.saturating_add(1);
            }
            if peak_frame > self.peak_abs_pcm {
                self.peak_abs_pcm = peak_frame;
            }
        }

        self.callbacks = self.callbacks.saturating_add(1).min(MAX_VALUE);
        if let Some(dur_us) = render_elapsed_us {
            self.record_quantum_duration_us(dur_us);
        }
    }

    /// Records the measured execution time (`dur_us`) of a 64-frame callback
    /// against [`QUANTUM_BUDGET_US`] (`1,333 us`).
    pub fn record_quantum_duration_us(&mut self, dur_us: u64) {
        if dur_us > QUANTUM_BUDGET_US {
            self.deadline_misses = self.deadline_misses.saturating_add(1).min(MAX_VALUE);
        }
        let permille = ((dur_us.saturating_mul(1_000)) / QUANTUM_BUDGET_US)
            .min(u64::from(MAX_LOAD_P99_PERMILLE)) as u32;
        let bin = ((permille / HIST_BIN_WIDTH_PERMILLE) as usize).min(HIST_BINS - 1);
        self.load_hist[bin] = self.load_hist[bin].saturating_add(1);
    }

    /// Snapshots `BBC1` `AudioTiming` counters including upper-bin p99 callback
    /// load permille (`0..=4000`).
    pub fn audio_timing(&self, hda_xruns: u32) -> AudioTiming {
        AudioTiming {
            callbacks: Some(self.callbacks.min(MAX_VALUE)),
            deadline_misses: Some(self.deadline_misses.min(MAX_VALUE)),
            xruns: Some(hda_xruns.min(u32::MAX - 1)),
            load_p99_permille: self.compute_p99_upper_bin(),
        }
    }

    fn compute_p99_upper_bin(&self) -> Option<u32> {
        let total: u64 = self.load_hist.iter().map(|&c| u64::from(c)).sum();
        if total == 0 {
            return None;
        }
        // 99th percentile rank (1-indexed ceiling).
        let target = (total.saturating_mul(99) + 99) / 100;
        let mut acc = 0u64;
        for (idx, &count) in self.load_hist.iter().enumerate() {
            acc += u64::from(count);
            if acc >= target {
                let upper = ((idx as u32 + 1) * HIST_BIN_WIDTH_PERMILLE).min(MAX_LOAD_P99_PERMILLE);
                return Some(upper);
            }
        }
        Some(MAX_LOAD_P99_PERMILLE)
    }
}

#[inline]
const fn abs_i16_sat(v: i16) -> i16 {
    if v == i16::MIN {
        i16::MAX
    } else if v < 0 {
        -v
    } else {
        v
    }
}

fn alloc_synth_rack_in_place(sample_rate: f32) -> Box<SynthRack> {
    let layout = Layout::new::<SynthRack>();
    // SAFETY: `SynthRack` is non-zero-sized; we check for null before initializing
    // all fields via `SynthRack::init` and transferring ownership to `Box`.
    unsafe {
        let raw = alloc(layout);
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        let slot = &mut *raw.cast::<MaybeUninit<SynthRack>>();
        SynthRack::init(slot, sample_rate);
        Box::from_raw(raw.cast::<SynthRack>())
    }
}

fn alloc_boot_pattern_in_place() -> Box<[Pattern; 1]> {
    let layout = Layout::new::<[Pattern; 1]>();
    // SAFETY: `[Pattern; 1]` is non-zero-sized; initialized in place via `Pattern::init`
    // without touching the stack, then populated with the 16-row boot score.
    unsafe {
        let raw = alloc(layout);
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        let slot = &mut *raw.cast::<MaybeUninit<Pattern>>();
        let pat = Pattern::init(slot);
        pat.length = 16;

        // Lane 0: KickDrum four-on-the-floor
        for &row in &[0usize, 4, 8, 12] {
            pat.lanes[0][row] = NoteCell {
                active: true,
                midi: 36,
                velocity: 118,
                gate_fraction: 0.50_f32,
                ..NoteCell::default()
            };
        }
        // Lane 1: ByteBusR2r 8th-note harmonic pulse (modulated live by remote BBL1 word!)
        for (idx, &row) in [0usize, 2, 4, 6, 8, 10, 12, 14].iter().enumerate() {
            pat.lanes[1][row] = NoteCell {
                active: true,
                midi: if idx % 2 == 0 { 48 } else { 55 },
                velocity: 104,
                gate_fraction: 0.75_f32,
                ..NoteCell::default()
            };
        }
        // Lane 2: FourOpFm syncopated bass
        for &(row, midi) in &[(2usize, 38u8), (7, 41), (10, 38), (15, 43)] {
            pat.lanes[2][row] = NoteCell {
                active: true,
                midi,
                velocity: 108,
                gate_fraction: 0.60_f32,
                ..NoteCell::default()
            };
        }
        // Lane 3: OtisTwin transwave chord drone
        pat.lanes[3][0] = NoteCell {
            active: true,
            midi: 62,
            velocity: 92,
            gate_fraction: 0.95_f32,
            ..NoteCell::default()
        };

        Box::from_raw(raw.cast::<[Pattern; 1]>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_place_boot_demo_renders_audio_and_populates_bbc1_timing_histogram() {
        let mut engine = BareMetalDspEngine::new_boot_demo();
        let mut block = [[0i16; 2]; HDA_QUANTUM_FRAMES];

        for i in 0..10u64 {
            let remote = if i >= 5 { Some(0xa5) } else { None };
            engine.render_quantum(remote, &mut block, Some(200 + i * 10));
        }
        assert_eq!(engine.callbacks(), 10);
        assert_eq!(engine.rendered_frames(), (10 * HDA_QUANTUM_FRAMES) as u64);
        assert!(engine.non_silent_frames() > 0);
        assert!(engine.peak_abs_pcm() > 0);
        assert!(engine.bus_publications() > 0);
        assert!(engine.local_word().is_some());

        let timing = engine.audio_timing(0);
        assert_eq!(timing.callbacks, Some(10));
        assert_eq!(timing.deadline_misses, Some(0));
        assert_eq!(timing.xruns, Some(0));
        assert_eq!(timing.load_p99_permille, Some(250));
    }
}
