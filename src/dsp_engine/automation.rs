// SPDX-License-Identifier: BSD-3-Clause
use super::*;

pub(crate) const EMPTY: u8 = 255;
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Curve {
    pub shape: u8,
    pub points: [u8; 16],
}
impl Default for Curve {
    fn default() -> Self {
        Self {
            shape: 1,
            points: [EMPTY; 16],
        }
    }
}
impl Curve {
    pub fn value(&self, row: usize, phase: f32) -> Option<f32> {
        let point = |i: usize| self.points[i % 16];
        let back = (0..16).find(|i| point(row + 16 - i) != EMPTY)?;
        let a = point(row + 16 - back) as f32;
        if self.shape == 0 {
            return Some(a * 0.01);
        }
        let ahead = (1..=16 - back).find(|i| point(row + i) != EMPTY)?;
        let b = point(row + ahead) as f32;
        let t = (back as f32 + phase) / (back + ahead) as f32;
        let t = if self.shape == 2 {
            t * t * (3. - 2. * t)
        } else {
            t
        };
        Some((a + (b - a) * t) * 0.01)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Bank {
    data: [[Curve; 8]; 8],
    active: u64,
}
impl Bank {
    pub fn get(&self, l: usize, k: usize) -> Curve {
        self.data[l][k]
    }
    pub fn set(&mut self, l: usize, k: usize, c: Curve) {
        self.data[l][k] = c;
        let bit = 1u64 << (8 * l + k);
        if c.points == [EMPTY; 16] {
            self.active &= !bit
        } else {
            self.active |= bit
        }
    }
    pub fn active(&self) -> bool {
        self.active != 0
    }
    pub fn apply(
        &self,
        rack: &mut SynthRack,
        saved: &mut [Option<LanePatch>; 8],
        row: usize,
        phase: f32,
    ) {
        let mut bits = self.active;
        while bits != 0 {
            let l = bits.trailing_zeros() as usize / 8;
            let mut patch = *saved[l].get_or_insert_with(|| rack.lane_patch(l));
            while bits >> (8 * l) & 255 != 0 {
                let k = bits.trailing_zeros() as usize % 8;
                bits &= bits - 1;
                if let Some(v) = self.data[l][k].value(row, phase) {
                    patch.params[k] = v;
                }
            }
            rack.set_lane_patch(l, patch);
        }
    }
}
// Restore at pattern and buffer boundaries. Never feed modulation back into the preset.
pub(super) fn restore(rack: &mut SynthRack, saved: &mut [Option<LanePatch>; 8]) {
    for (l, s) in saved.iter_mut().enumerate() {
        if let Some(p) = s.take() {
            rack.set_lane_patch(l, p)
        }
    }
}

#[test]
fn interpolates_across_loop() {
    let mut c = Curve::default();
    assert_eq!(c.value(0, 0.), None);
    c.points[14] = 0;
    c.points[2] = 100;
    assert_eq!(c.value(15, 0.), Some(0.25));
    assert_eq!(c.value(0, 0.), Some(0.5));
    c.shape = 2;
    assert_eq!(c.value(15, 0.), Some(0.15625));
    c.shape = 0;
    assert_eq!(c.value(1, 0.95), Some(0.));
    assert_eq!(c.value(2, 0.), Some(1.));
}

#[test]
fn automation_changes_audio_without_changing_the_preset() {
    let mut plain = BareMetalDspEngine::new_boot_demo();
    let mut automated = BareMetalDspEngine::new_boot_demo();
    let preset = automated.lane_patch(0);
    automated.curves[0].set(
        0,
        1,
        Curve {
            shape: 1,
            points: [100; 16],
        },
    );
    for d in [&mut plain, &mut automated] {
        d.select_pattern(0, PatternLaunchMode::Immediate);
        d.set_playing(true);
    }
    let mut a = [[0; 2]; HDA_QUANTUM_FRAMES];
    let mut b = a;
    let mut different = false;
    for _ in 0..32 {
        plain.render_quantum(None, &mut a, None);
        automated.render_quantum(None, &mut b, None);
        assert_eq!(automated.lane_patch(0), preset);
        different |= a != b;
    }
    assert!(different);
}
