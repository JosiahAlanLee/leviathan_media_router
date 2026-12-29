// SPDX-License-Identifier: BSD-3-Clause
//! One temporary MIDI voice over the selected tracker lane. Never serialized.
use super::*;
const TAIL_BLOCKS: u16 = 375; // 500 ms at 48 kHz, 64 frames per block
const HOLD_BLOCKS: u16 = 30 * 750; // fail silent if a cable disappears

#[derive(Default, Debug)]
pub(super) struct LiveInput {
    held: Option<(u8, u8)>,
    lane: usize,
    pitch: f32,
    velocity: f32,
    blocks: u16,
}
impl LiveInput {
    pub(super) fn apply(&self, cv: &mut leviathan_core::CvFrame) {
        if self.held.is_some() {
            let l = self.lane;
            cv.gate_v[l] = 10.;
            cv.pitch_v[l] = self.pitch;
            cv.velocity_v[l] = self.velocity;
            cv.locks[l] = Default::default();
            cv.retrigger_mask &= !(1 << l);
            cv.note_on_mask &= !(1 << l);
            cv.note_off_mask &= !(1 << l);
        }
    }
    pub(super) fn tick(&mut self) {
        self.blocks = self.blocks.saturating_sub(1);
        if self.blocks == 0 && self.held.take().is_some() {
            self.blocks = TAIL_BLOCKS;
        }
    }
}

impl BareMetalDspEngine {
    pub(crate) fn midi_on(&mut self, lane: usize, channel: u8, note: u8, velocity: u8) {
        let config = &self.player.evaluator.config;
        self.live = LiveInput {
            held: Some((channel, note)),
            lane,
            pitch: (i32::from(note) + config.key_offset - config.pitch_zero) as f32 / 12.,
            velocity: 10. * f32::from(velocity) / 127.,
            blocks: HOLD_BLOCKS,
        };
        self.rack.retrigger_lanes(1 << lane);
    }
    pub fn midi_off(&mut self, channel: u8, note: u8) {
        if self.live.held == Some((channel, note)) {
            self.live.held = None;
            self.live.blocks = TAIL_BLOCKS;
        }
    }
    pub fn midi_silence(&mut self) {
        self.live = LiveInput::default();
    }
    pub fn midi_monitor(&self) -> bool {
        self.live.blocks != 0
    }
    pub(crate) fn midi_key(&self) -> Option<u8> {
        self.live.held.map(|(_, note)| note)
    }
}
