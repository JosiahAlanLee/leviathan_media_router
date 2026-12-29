// SPDX-License-Identifier: BSD-3-Clause
//! Zero-stack, in-place heap-initialized 16-pattern `SongPlayer` + `SynthRack`
//! 48 kHz 64-sample bare-metal DSP engine with live `TCP :9480` tempo/pattern/chain
//! and per-lane `SynthRack` machine, level, pan, delay/FX send, mute, and macro
//! parameter reconfiguration, ByteBus LAN synthesis modulation, and a 32-bin
//! callback load histogram populating `BBC1` `AudioTiming`.

use alloc::alloc::{alloc, handle_alloc_error, Layout};
use alloc::boxed::Box;
use core::mem::MaybeUninit;

use leviathan_core::bytebus_lan::{AudioTiming, MAX_LOAD_P99_PERMILLE, MAX_VALUE};
use leviathan_core::{
    AutomationRow, EngineConfig, LaunchTarget, NoteCell, Pattern, PatternChain, PlaybackRate,
    SongPlayer, MAX_CHAIN_ENTRIES, NUM_LANES, SOUND_PARAMS,
};
use leviathan_dsp::{
    CaptureSamples, LaneChannel, LanePatch, MachineKind, SynthRack, ALL_LANES_AUDIBLE,
    DEFAULT_LANE_CHANNELS, DEFAULT_LANE_PATCHES, MACHINE_COUNT,
};

use crate::hda::{quantize_stereo_i16, HDA_QUANTUM_FRAMES, HDA_SAMPLE_RATE};
use crate::router::{
    LaneSnapshot, PatternLaunchMode, ScoreControl, ScoreSnapshot, LEVEL_MAX_MILLIS, MAX_BPM_TENTHS,
    MIN_BPM_TENTHS, PAN_MAX_MILLIS, PAN_MIN_MILLIS, SEND_MAX_MILLIS,
};

pub(crate) mod automation;
pub(crate) mod fx;
mod live;
mod meter;
mod project;
pub(crate) mod visual;

/// Number of pre-allocated in-place patterns in the bare-metal boot score bank.
pub const BOOT_PATTERN_COUNT: usize = 16;
/// Default boot tempo (`124.0 BPM` expressed in tenths of a BPM).
pub const DEFAULT_BPM_TENTHS: u32 = 1_240;

/// Nominal wall-clock budget of one 64-sample quantum at 48 kHz (`1,333.33 us`).
pub const QUANTUM_BUDGET_US: u64 = 1_333;
const HIST_BINS: usize = 32;
/// Each histogram bin spans `125` permille (`12.5%` callback load; 32 bins = `0..=4000`).
const HIST_BIN_WIDTH_PERMILLE: u32 = 125;

/// Heap-owned bare-metal Leviathan synthesis session.
///
/// Both `[Pattern; BOOT_PATTERN_COUNT]` and [`SynthRack`] are constructed directly
/// in heap/UEFI page memory via `Pattern::init` and `SynthRack::init` so neither
/// type ever materializes on the small UEFI boot stack.
pub struct BareMetalDspEngine {
    pub(crate) player: SongPlayer,
    pub(crate) patterns: Box<[Pattern; BOOT_PATTERN_COUNT]>,
    pub(crate) curves: alloc::vec::Vec<automation::Bank>,
    rack: Box<SynthRack>,
    live: live::LiveInput,
    pub(crate) fx: fx::Settings,
    channels: [LaneChannel; NUM_LANES],
    /// Exact integer milli-units `[level, pan, delay_send, fx_send]` per lane for
    /// drift-free `TCP :9480` inspection and mutation.
    channel_millis: [[i32; 4]; NUM_LANES],
    audible_mask: u8,
    bpm_tenths: u32,
    chain_len: usize,
    entries: [u8; MAX_CHAIN_ENTRIES],
    once: Option<usize>,
    bus_clock_high: bool,
    bus_publications: u64,
    local_word: Option<u8>,
    callbacks: u64,
    deadline_misses: u64,
    load_hist: [u32; HIST_BINS],
    rendered_frames: u64,
    non_silent_frames: u64,
    peak_abs_pcm: i16,
    pub(crate) meter: meter::Meter,
}

impl core::fmt::Debug for BareMetalDspEngine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BareMetalDspEngine")
            .field("bpm_tenths", &self.bpm_tenths)
            .field("active_pattern", &self.player.evaluator.active_pattern)
            .field("chain_len", &self.chain_len)
            .field("audible_mask", &self.audible_mask)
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
    /// Allocates and initializes the 8-lane `SynthRack` and 16-pattern score bank
    /// in place at 48 kHz (`124.0 BPM`) without stack temporaries.
    pub fn new_boot_demo() -> Self {
        let bpm = f64::from(DEFAULT_BPM_TENTHS) / 10.0;
        let patterns = alloc_boot_pattern_bank_in_place();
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

        let mut channel_millis = [[0i32; 4]; NUM_LANES];
        for lane in 0..NUM_LANES {
            let ch = channels[lane];
            channel_millis[lane] = [
                f32_to_millis(ch.level),
                f32_to_millis(ch.pan),
                f32_to_millis(ch.delay_send),
                f32_to_millis(ch.fx_send),
            ];
        }

        rack.set_lane_patches(patches);
        rack.set_lane_channels(channels);
        rack.set_lane_audible_mask(ALL_LANES_AUDIBLE);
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
        player.launch(LaunchTarget::Chain, BOOT_PATTERN_COUNT);
        player.evaluator.playing = true;

        Self {
            player,
            patterns,
            curves: alloc::vec![Default::default();BOOT_PATTERN_COUNT],
            rack,
            live: Default::default(),
            fx: Default::default(),
            channels,
            channel_millis,
            audible_mask: ALL_LANES_AUDIBLE,
            bpm_tenths: DEFAULT_BPM_TENTHS,
            chain_len: 1,
            entries: [0; MAX_CHAIN_ENTRIES],
            once: None,
            bus_clock_high: false,
            bus_publications: 0,
            local_word: None,
            callbacks: 0,
            deadline_misses: 0,
            load_hist: [0u32; HIST_BINS],
            rendered_frames: 0,
            non_silent_frames: 0,
            peak_abs_pcm: 0,
            meter: Default::default(),
        }
    }

    #[inline]
    pub(crate) fn order(&self) -> &[u8] {
        &self.entries[..self.chain_len]
    }
    pub(crate) fn play_once(&mut self) {
        self.set_playing(false);
        self.launch_chain();
        self.reset_transport();
        self.rack.reset_voices();
        self.once = Some(self.chain_len);
        self.set_playing(true);
    }

    pub const fn playing(&self) -> bool {
        self.player.evaluator.playing
    }
    pub const fn bpm_tenths(&self) -> u32 {
        self.bpm_tenths
    }

    #[inline]
    pub const fn active_pattern(&self) -> usize {
        self.player.evaluator.active_pattern
    }

    #[inline]
    pub const fn audible_mask(&self) -> u8 {
        self.audible_mask
    }

    #[inline]
    pub(crate) fn lane_patch(&self, lane: usize) -> LanePatch {
        self.rack.lane_patch(lane)
    }
    pub(crate) fn replace_lane_patch(&mut self, lane: usize, patch: LanePatch) {
        self.rack.set_lane_patch(lane, patch);
    }
    pub fn lane_machine(&self, lane: usize) -> Option<MachineKind> {
        if lane < NUM_LANES {
            Some(self.rack.lane_patch(lane).machine)
        } else {
            None
        }
    }

    #[inline]
    pub fn lane_channel(&self, lane: usize) -> Option<LaneChannel> {
        self.channels.get(lane).copied()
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

    fn commit_lane_millis(&mut self, lane: usize, next_millis: [i32; 4]) -> bool {
        if lane >= NUM_LANES
            || !(0..=LEVEL_MAX_MILLIS).contains(&next_millis[0])
            || !(PAN_MIN_MILLIS..=PAN_MAX_MILLIS).contains(&next_millis[1])
            || !(0..=SEND_MAX_MILLIS).contains(&next_millis[2])
            || !(0..=SEND_MAX_MILLIS).contains(&next_millis[3])
        {
            return false;
        }
        let candidate = LaneChannel {
            level: (next_millis[0] as f32) / 1_000.0_f32,
            pan: (next_millis[1] as f32) / 1_000.0_f32,
            delay_send: (next_millis[2] as f32) / 1_000.0_f32,
            fx_send: (next_millis[3] as f32) / 1_000.0_f32,
        };
        if !candidate.is_valid() {
            return false;
        }
        self.channels[lane] = candidate;
        self.channel_millis[lane] = next_millis;
        self.sync_fx_channels();
        true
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
        self.render_inner(remote_word, out_pcm, render_elapsed_us, None);
    }
    fn render_inner(
        &mut self,
        remote_word: Option<u8>,
        out_pcm: &mut [[i16; 2]; HDA_QUANTUM_FRAMES],
        render_elapsed_us: Option<u64>,
        mut tap: Option<&mut visual::Tap>,
    ) {
        let samples = CaptureSamples::default();
        let pattern_slice = self.patterns.as_slice();

        let mut saved = [None; 8];
        let mut previous = None;
        let mut previous_row = 0;
        for (sample, slot) in out_pcm.iter_mut().enumerate() {
            let (mut cv, retrigger) = self.player.step_sample(pattern_slice);
            // Count pattern starts, including repeated IDs. Suppress the first
            // sample of the next pass but let the synth release its tails.
            if retrigger {
                match self.once {
                    Some(0) => {
                        self.player.evaluator.playing = false;
                        self.once = None;
                        cv = Default::default();
                    }
                    Some(n) => self.once = Some(n - 1),
                    None => {}
                }
            }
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

            // Match the player's swung boundaries, including launches inside this buffer.
            let current = (cv.run_v > 2.5 && self.curves[cv.score_pattern].active())
                .then_some(cv.score_pattern);
            if current != previous && previous.is_some() {
                automation::restore(&mut self.rack, &mut saved);
            }
            if let Some(i) = current {
                if current != previous || retrigger || sample % 16 == 0 || cv.row != previous_row {
                    let p = &pattern_slice[i];
                    let start = p.row_fraction(cv.row);
                    let phase = ((cv.beat - cv.score_pattern_start) / p.duration_beats()) as f32;
                    let t = ((phase - start) / (p.row_fraction(cv.row + 1) - start)).clamp(0., 1.);
                    self.curves[i].apply(&mut self.rack, &mut saved, cv.row, t);
                }
            }
            previous_row = cv.row;
            previous = current;
            self.live.apply(&mut cv);
            let ((left, right), _) = if let Some(t) = tap.as_deref_mut() {
                let mut stems = [[0.; 2]; 8];
                let stereo =
                    self.rack
                        .render_session_with_stems(&cv, &samples, &mut stems, &mut t.delays);
                t.observe(stems, cv.beat);
                stereo
            } else {
                self.rack
                    .render_session_with_lan_word(&cv, &samples, None, &mut [], remote_word)
            };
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

        if previous.is_some() {
            automation::restore(&mut self.rack, &mut saved);
        }
        self.live.tick();
        let peaks = self.rack.master_peaks();
        self.meter.push(peaks);
        self.rack.clear_master_peaks();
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

impl ScoreControl for BareMetalDspEngine {
    fn score_snapshot(&self) -> ScoreSnapshot {
        let st = self.player.status();
        let queued_pattern = match st.queued {
            Some(LaunchTarget::Pattern(p)) => Some(p),
            _ => None,
        };
        ScoreSnapshot {
            bpm_tenths: self.bpm_tenths,
            playing: self.player.evaluator.playing,
            fill_active: self.player.evaluator.fill_active,
            active_pattern: st.pattern,
            pattern_count: BOOT_PATTERN_COUNT,
            queued_pattern,
            chain_entry: st.chain_entry,
            chain_len: self.chain_len,
        }
    }

    fn set_bpm_tenths(&mut self, bpm_tenths: u32) -> bool {
        if !(MIN_BPM_TENTHS..=MAX_BPM_TENTHS).contains(&bpm_tenths) {
            return false;
        }
        let bpm = f64::from(bpm_tenths) / 10.0;
        self.bpm_tenths = bpm_tenths;
        self.player.evaluator.config.bpm = bpm;
        self.rack.set_tempo(bpm);
        true
    }

    fn select_pattern(&mut self, index: usize, mode: PatternLaunchMode) -> bool {
        if index >= BOOT_PATTERN_COUNT {
            return false;
        }
        self.once = None;
        match mode {
            PatternLaunchMode::Queue => {
                self.player
                    .launch(LaunchTarget::Pattern(index), BOOT_PATTERN_COUNT);
            }
            PatternLaunchMode::Immediate => {
                let was_playing = self.player.evaluator.playing;
                self.player
                    .start_pattern_at_row(self.patterns.as_slice(), index, 0);
                self.player.evaluator.playing = was_playing;
                self.rack.retrigger_gates();
            }
        }
        true
    }

    fn launch_chain(&mut self) -> bool {
        self.once = None;
        if self.chain_len == 0 {
            return false;
        }
        self.player.launch(LaunchTarget::Chain, BOOT_PATTERN_COUNT);
        true
    }

    fn set_chain_entries(&mut self, entries: &[u8]) -> bool {
        if entries.is_empty()
            || entries.len() > MAX_CHAIN_ENTRIES
            || entries
                .iter()
                .any(|&id| usize::from(id) >= BOOT_PATTERN_COUNT)
        {
            return false;
        }
        let mut chain = PatternChain::default();
        for &id in entries {
            if !chain.push(id) {
                return false;
            }
        }
        self.once = None;
        self.entries[..entries.len()].copy_from_slice(entries);
        self.chain_len = entries.len();
        self.player.set_chain(chain);
        self.player.launch(LaunchTarget::Chain, BOOT_PATTERN_COUNT);
        true
    }

    fn set_playing(&mut self, playing: bool) {
        self.player.evaluator.playing = playing;
    }

    fn reset_transport(&mut self) {
        let was_playing = self.player.evaluator.playing;
        self.once = None;
        self.player.reset_transport(BOOT_PATTERN_COUNT);
        self.player.evaluator.playing = was_playing;
        self.rack.retrigger_gates();
    }

    fn set_fill(&mut self, fill_active: bool) {
        self.player.evaluator.fill_active = fill_active;
    }

    fn lane_count(&self) -> usize {
        NUM_LANES
    }

    fn audible_lane_mask(&self) -> u8 {
        self.audible_mask
    }

    fn machine_count(&self) -> usize {
        MACHINE_COUNT
    }

    fn machine_slug(&self, id: usize) -> Option<&'static str> {
        MachineKind::ALL.get(id).map(|m| m.slug())
    }

    fn lane_snapshot(&self, lane: usize) -> Option<LaneSnapshot> {
        if lane >= NUM_LANES {
            return None;
        }
        let kind = self.rack.lane_patch(lane).machine;
        let m = self.channel_millis[lane];
        Some(LaneSnapshot {
            lane,
            machine_id: kind as usize,
            machine_slug: kind.slug(),
            audible: (self.audible_mask & (1u8 << lane)) != 0,
            level_millis: m[0],
            pan_millis: m[1],
            delay_send_millis: m[2],
            fx_send_millis: m[3],
        })
    }

    fn set_lane_machine(&mut self, lane: usize, machine_token: &str) -> bool {
        if lane >= NUM_LANES {
            return false;
        }
        let kind = match parse_machine_kind(machine_token) {
            Some(k) => k,
            None => return false,
        };
        let patch = LanePatch::for_machine_with_calibration(kind);
        self.rack.set_lane_patch(lane, patch);
        true
    }

    fn set_lane_level_millis(&mut self, lane: usize, level_millis: i32) -> bool {
        if lane >= NUM_LANES {
            return false;
        }
        let mut next = self.channel_millis[lane];
        next[0] = level_millis;
        self.commit_lane_millis(lane, next)
    }

    fn set_lane_pan_millis(&mut self, lane: usize, pan_millis: i32) -> bool {
        if lane >= NUM_LANES {
            return false;
        }
        let mut next = self.channel_millis[lane];
        next[1] = pan_millis;
        self.commit_lane_millis(lane, next)
    }

    fn set_lane_delay_send_millis(&mut self, lane: usize, delay_millis: i32) -> bool {
        if lane >= NUM_LANES {
            return false;
        }
        let mut next = self.channel_millis[lane];
        next[2] = delay_millis;
        self.commit_lane_millis(lane, next)
    }

    fn set_lane_fx_send_millis(&mut self, lane: usize, fx_millis: i32) -> bool {
        if lane >= NUM_LANES {
            return false;
        }
        let mut next = self.channel_millis[lane];
        next[3] = fx_millis;
        self.commit_lane_millis(lane, next)
    }

    fn set_lane_mix_millis(
        &mut self,
        lane: usize,
        level_millis: i32,
        pan_millis: i32,
        delay_millis: i32,
        fx_millis: Option<i32>,
    ) -> bool {
        if lane >= NUM_LANES {
            return false;
        }
        let fx = fx_millis.unwrap_or(self.channel_millis[lane][3]);
        self.commit_lane_millis(lane, [level_millis, pan_millis, delay_millis, fx])
    }

    fn set_lane_audible(&mut self, lane: usize, audible: bool) -> bool {
        if lane >= NUM_LANES {
            return false;
        }
        let bit = 1u8 << lane;
        if audible {
            self.audible_mask |= bit;
        } else {
            self.audible_mask &= !bit;
        }
        self.audible_mask &= ALL_LANES_AUDIBLE;
        self.rack.set_lane_audible_mask(self.audible_mask);
        true
    }

    fn set_lane_param_millis(&mut self, lane: usize, param_idx: usize, val_millis: i32) -> bool {
        if lane >= NUM_LANES
            || param_idx >= SOUND_PARAMS
            || !(0..=SEND_MAX_MILLIS).contains(&val_millis)
        {
            return false;
        }
        let mut patch = self.rack.lane_patch(lane);
        patch.params[param_idx] = (val_millis as f32) / 1_000.0_f32;
        self.rack.set_lane_patch(lane, patch);
        true
    }
}

/// Resolves a numeric ID (`0..38`), canonical slug (`acid`, `fm4`, `bbus`, `otis2`,
/// `esq1`, `droid_neural`, ...), or PascalCase variant name (`AcidLead`, `FourOpFm`, ...)
/// to a [`MachineKind`].
pub fn parse_machine_kind(token: &str) -> Option<MachineKind> {
    if token.is_empty() {
        return None;
    }
    if let Ok(id) = token.parse::<usize>() {
        return MachineKind::ALL.get(id).copied();
    }
    if let Some(exact) = MachineKind::from_slug(token) {
        return Some(exact);
    }
    for &kind in &MachineKind::ALL {
        if kind.slug().eq_ignore_ascii_case(token)
            || machine_variant_name(kind).eq_ignore_ascii_case(token)
        {
            return Some(kind);
        }
    }
    None
}

const fn machine_variant_name(kind: MachineKind) -> &'static str {
    match kind {
        MachineKind::KickDrum => "KickDrum",
        MachineKind::FourOpFm => "FourOpFm",
        MachineKind::SubBass => "SubBass",
        MachineKind::NoiseWash => "NoiseWash",
        MachineKind::VarSampler => "VarSampler",
        MachineKind::AcidLead => "AcidLead",
        MachineKind::ChordStab => "ChordStab",
        MachineKind::CzPhaseDist => "CzPhaseDist",
        MachineKind::PolivoksSub => "PolivoksSub",
        MachineKind::VastFunSynth => "VastFunSynth",
        MachineKind::ElectroPerc => "ElectroPerc",
        MachineKind::WestCoastLpg => "WestCoastLpg",
        MachineKind::OtisTranswave => "OtisTranswave",
        MachineKind::ByteBusR2r => "ByteBusR2r",
        MachineKind::OtisTwin => "OtisTwin",
        MachineKind::Fs77FormantFm => "Fs77FormantFm",
        MachineKind::VastTriple => "VastTriple",
        MachineKind::OtisKit => "OtisKit",
        MachineKind::AnalogDrum => "AnalogDrum",
        MachineKind::DigitalWave => "DigitalWave",
        MachineKind::FmPercussion => "FmPercussion",
        MachineKind::Ensemble => "Ensemble",
        MachineKind::Bass => "Bass",
        MachineKind::Sid => "Sid",
        MachineKind::DroidFoldedPhase => "DroidFoldedPhase",
        MachineKind::DroidFm => "DroidFm",
        MachineKind::DroidInharmonic => "DroidInharmonic",
        MachineKind::DroidPhaseFeedback => "DroidPhaseFeedback",
        MachineKind::DroidResonator => "DroidResonator",
        MachineKind::DroidCoupledPhase => "DroidCoupledPhase",
        MachineKind::DroidNeural => "DroidNeural",
        MachineKind::DroidRecurrent => "DroidRecurrent",
        MachineKind::DroidGranular => "DroidGranular",
        MachineKind::DroidImprint => "DroidImprint",
        MachineKind::Esq1Hybrid => "Esq1Hybrid",
        MachineKind::Ion => "Ion",
        MachineKind::Gendyn => "Gendyn",
        MachineKind::PrismHarp => "PrismHarp",
    }
}

#[inline]
fn f32_to_millis(v: f32) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    let scaled = v * 1_000.0_f32;
    if scaled >= 0.0_f32 {
        (scaled + 0.5_f32) as i32
    } else {
        (scaled - 0.5_f32) as i32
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

fn alloc_boot_pattern_bank_in_place() -> Box<[Pattern; BOOT_PATTERN_COUNT]> {
    let layout = Layout::new::<[Pattern; BOOT_PATTERN_COUNT]>();
    // SAFETY: `[Pattern; BOOT_PATTERN_COUNT]` is non-zero-sized; every element is
    // initialized in place via `Pattern::init` without touching the UEFI stack.
    unsafe {
        let raw = alloc(layout);
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        let base = raw.cast::<MaybeUninit<Pattern>>();
        for idx in 0..BOOT_PATTERN_COUNT {
            let pat = Pattern::init(&mut *base.add(idx));
            pat.length = 16;
            if idx < 4 {
                populate_boot_pattern(idx, pat);
            }
        }
        Box::from_raw(raw.cast::<[Pattern; BOOT_PATTERN_COUNT]>())
    }
}

fn populate_boot_pattern(idx: usize, pat: &mut Pattern) {
    pat.length = 16;
    match idx {
        // Pattern 0: exact v0.2 boot demo pattern (four-on-the-floor Kick + ByteBusR2r + FourOpFm + OtisTwin)
        0 => {
            for &row in &[0usize, 4, 8, 12] {
                pat.lanes[0][row] = NoteCell {
                    active: true,
                    midi: 36,
                    velocity: 118,
                    gate_fraction: 0.50_f32,
                    ..NoteCell::default()
                };
            }
            for (step, &row) in [0usize, 2, 4, 6, 8, 10, 12, 14].iter().enumerate() {
                pat.lanes[1][row] = NoteCell {
                    active: true,
                    midi: if step % 2 == 0 { 48 } else { 55 },
                    velocity: 104,
                    gate_fraction: 0.75_f32,
                    ..NoteCell::default()
                };
            }
            for &(row, midi) in &[(2usize, 38u8), (7, 41), (10, 38), (15, 43)] {
                pat.lanes[2][row] = NoteCell {
                    active: true,
                    midi,
                    velocity: 108,
                    gate_fraction: 0.60_f32,
                    ..NoteCell::default()
                };
            }
            pat.lanes[3][0] = NoteCell {
                active: true,
                midi: 62,
                velocity: 92,
                gate_fraction: 0.95_f32,
                ..NoteCell::default()
            };
        }
        // Pattern 1: 1x Broken Electro Syncopation (0x90..=0x9F ByteBus word signature)
        1 => {
            pat.rate = PlaybackRate::OneX;
            pat.swing = 0.60_f32;
            for &row in &[0usize, 3, 6, 10, 12] {
                pat.lanes[0][row] = NoteCell {
                    active: true,
                    midi: 36,
                    velocity: 122,
                    gate_fraction: 0.45_f32,
                    ..NoteCell::default()
                };
            }
            for row in 0..16usize {
                pat.lanes[1][row] = NoteCell {
                    active: row % 3 != 2,
                    midi: if row % 4 == 0 { 60 } else { 53 },
                    velocity: 100,
                    gate_fraction: 0.65_f32,
                    ..NoteCell::default()
                };
                pat.automation[row] = AutomationRow {
                    byte_word: 0x90 | (row as u8),
                    byte_override: true,
                    ..AutomationRow::default()
                };
            }
            for &(row, midi) in &[(1usize, 45u8), (5, 48), (9, 43), (14, 50)] {
                pat.lanes[2][row] = NoteCell {
                    active: true,
                    midi,
                    velocity: 112,
                    gate_fraction: 0.55_f32,
                    ..NoteCell::default()
                };
            }
            pat.lanes[3][0] = NoteCell {
                active: true,
                midi: 69,
                velocity: 94,
                gate_fraction: 0.90_f32,
                ..NoteCell::default()
            };
        }
        // Pattern 2: 0.5x Half-Time Dub Sub (0x40..=0x5E ByteBus word signature)
        2 => {
            pat.rate = PlaybackRate::Half;
            pat.swing = 0.54_f32;
            for &row in &[0usize, 8] {
                pat.lanes[0][row] = NoteCell {
                    active: true,
                    midi: 34,
                    velocity: 124,
                    gate_fraction: 0.60_f32,
                    ..NoteCell::default()
                };
            }
            for &row in &[4usize, 12] {
                pat.lanes[1][row] = NoteCell {
                    active: true,
                    midi: 50,
                    velocity: 110,
                    gate_fraction: 0.85_f32,
                    ..NoteCell::default()
                };
            }
            for &(row, midi) in &[(0usize, 26u8), (6, 29), (8, 26), (14, 31)] {
                pat.lanes[2][row] = NoteCell {
                    active: true,
                    midi,
                    velocity: 116,
                    gate_fraction: 0.80_f32,
                    ..NoteCell::default()
                };
            }
            pat.lanes[3][0] = NoteCell {
                active: true,
                midi: 72,
                velocity: 88,
                gate_fraction: 0.95_f32,
                ..NoteCell::default()
            };
            for row in 0..16usize {
                pat.automation[row] = AutomationRow {
                    byte_word: 0x40 | ((row as u8) << 1),
                    byte_override: true,
                    ..AutomationRow::default()
                };
            }
        }
        // Pattern 3: 2x Double-Time Acid Rush (0xC0..=0xCF ByteBus word signature)
        _ => {
            pat.rate = PlaybackRate::TwoX;
            pat.swing = 0.52_f32;
            for &row in &[0usize, 4, 8, 12, 14] {
                pat.lanes[0][row] = NoteCell {
                    active: true,
                    midi: 36,
                    velocity: 120,
                    gate_fraction: 0.45_f32,
                    ..NoteCell::default()
                };
            }
            for row in 0..16usize {
                let accent = row % 4 == 0 || row == 11;
                pat.lanes[1][row] = NoteCell {
                    active: true,
                    midi: if accent { 62 } else { 50 },
                    velocity: if accent { 120 } else { 96 },
                    gate_fraction: 0.55_f32,
                    ..NoteCell::default()
                };
                pat.lanes[2][row] = NoteCell {
                    active: row % 2 == 0,
                    midi: if row % 6 == 0 { 50 } else { 38 },
                    velocity: 114,
                    gate_fraction: 0.50_f32,
                    ..NoteCell::default()
                };
                pat.automation[row] = AutomationRow {
                    byte_word: 0xc0 | ((row as u8) ^ 0x0f),
                    byte_override: true,
                    ..AutomationRow::default()
                };
            }
            pat.lanes[3][0] = NoteCell {
                active: true,
                midi: 74,
                velocity: 96,
                gate_fraction: 0.90_f32,
                ..NoteCell::default()
            };
        }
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

    #[test]
    fn live_score_and_per_lane_synthrack_controls_validate_ranges_and_update_state() {
        let mut engine = BareMetalDspEngine::new_boot_demo();
        let mut block = [[0i16; 2]; HDA_QUANTUM_FRAMES];

        assert!(!engine.set_bpm_tenths(150));
        assert!(!engine.set_bpm_tenths(3_100));
        assert!(engine.set_bpm_tenths(1_385));
        assert_eq!(engine.bpm_tenths(), 1_385);

        assert!(!engine.select_pattern(BOOT_PATTERN_COUNT, PatternLaunchMode::Immediate));
        assert!(engine.select_pattern(2, PatternLaunchMode::Immediate));
        assert_eq!(engine.active_pattern(), 2);

        assert!(!engine.set_lane_machine(8, "acid"));
        assert!(!engine.set_lane_machine(2, "38"));
        assert!(!engine.set_lane_machine(2, "nonexistent"));
        assert!(engine.set_lane_machine(2, "acid"));
        assert_eq!(engine.lane_machine(2), Some(MachineKind::AcidLead));
        assert!(engine.set_lane_machine(3, "Esq1Hybrid"));
        assert_eq!(engine.lane_machine(3), Some(MachineKind::Esq1Hybrid));
        assert!(engine.set_lane_machine(4, "37"));
        assert_eq!(engine.lane_machine(4), Some(MachineKind::PrismHarp));

        assert!(!engine.set_lane_level_millis(2, 1_300));
        assert!(!engine.set_lane_pan_millis(2, -1_100));
        assert!(!engine.set_lane_delay_send_millis(2, 1_050));

        assert!(engine.set_lane_level_millis(2, 1_125));
        assert!(engine.set_lane_pan_millis(2, -50));
        assert!(engine.set_lane_delay_send_millis(2, 420));
        assert!(engine.set_lane_fx_send_millis(2, 180));
        assert!(engine.set_lane_param_millis(2, 0, 775));

        let snap2 = engine.lane_snapshot(2).unwrap();
        assert_eq!(snap2.machine_slug, "acid");
        assert_eq!(snap2.level_millis, 1_125);
        assert_eq!(snap2.pan_millis, -50);
        assert_eq!(snap2.delay_send_millis, 420);
        assert_eq!(snap2.fx_send_millis, 180);
        assert!(snap2.audible);

        assert!(engine.set_lane_audible(3, false));
        assert!(!engine.lane_snapshot(3).unwrap().audible);
        assert_eq!(engine.audible_mask(), 0xf7);

        engine.render_quantum(Some(0x5a), &mut block, Some(210));
        assert_eq!(engine.callbacks(), 1);
    }
}

#[cfg(test)]
mod headroom;
