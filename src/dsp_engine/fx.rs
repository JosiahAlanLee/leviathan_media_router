// SPDX-License-Identifier: BSD-3-Clause
//! Persistent global effects. Lane sends stay in the mixer.
use super::BareMetalDspEngine;
use leviathan_dsp::{drive, eq, BenderParams, DelayMode};

// FX01 wire order. Percentages, Hz and dB are integral in the editor.
pub(crate) const LIMITS: [(i16, i16); 13] = [
    (0, 1),
    (0, 100),
    (-200, 200),
    (0, 100),
    (0, 100),
    (-12, 12),
    (-12, 12),
    (-12, 12),
    (-12, 12),
    (0, 4),
    (0, 36),
    (0, 100),
    (0, 100),
];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub enabled: u8,
    pub values: [i16; 13],
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: 15,
            values: [0, 0, 0, 32, 40, 0, 0, 0, 0, 0, 0, 45, 0],
        }
    }
}
impl Settings {
    pub fn on(self, slot: usize) -> bool {
        self.enabled & (1 << slot) != 0
    }
    pub fn valid(self) -> bool {
        self.enabled < 16
            && self
                .values
                .iter()
                .zip(LIMITS)
                .all(|(v, (lo, hi))| (lo..=hi).contains(v))
    }
}
impl BareMetalDspEngine {
    // Mask the feed rather than destroying stored sends when a bus is bypassed.
    pub(super) fn sync_fx_channels(&mut self) {
        let mut channels = self.channels;
        for ch in &mut channels {
            if !self.fx.on(0) {
                ch.delay_send = 0.;
            }
            if !self.fx.on(1) {
                ch.fx_send = 0.;
            }
        }
        self.rack.set_lane_channels(channels);
    }
    pub(crate) fn set_fx(&mut self, s: Settings) {
        if self.fx == s || !s.valid() {
            return;
        }
        let [delay, send, shift, feedback, decay, low, body, presence, high, mode, amount, tone, mix] =
            s.values;
        let pct = |v: i16| f32::from(v) / 100.;
        self.fx = s;
        self.sync_fx_channels();
        self.rack.set_delay_mode(if delay == 0 {
            DelayMode::Slapback
        } else {
            DelayMode::LongPingPong
        });
        self.rack
            .set_master_send(if s.on(0) { pct(send) } else { 0. });
        self.rack.set_bender_params(BenderParams {
            shift_norm: f32::from(shift + 200) / 400.,
            feedback: pct(feedback),
            decay: pct(decay),
            freeze: false,
        });
        let mut eq = eq::MixerEq::default();
        let gains = [low, body, presence, high];
        eq.master.enabled = s.on(2) && gains != [0; 4];
        for (band, gain) in eq.master.bands[1..5].iter_mut().zip(gains) {
            band.gain_db = f32::from(gain);
        }
        self.rack.set_mixer_eq(eq);
        use drive::Mode::*;
        let mut drive = drive::MixerDrive::default();
        drive.master.mode = [Tape, Tube, Diode, Fold, Crush][mode as usize];
        drive.master.drive_db = f32::from(amount);
        drive.master.tone = pct(tone);
        drive.master.mix = if s.on(3) { pct(mix) } else { 0. };
        self.rack.set_mixer_drive(drive);
    }
}
