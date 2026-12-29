// SPDX-License-Identifier: BSD-3-Clause
//! Stereo sample peaks after the limiter, before monitor attenuation.
//! Pre-limiter overs get their own hold, independent of bar decay.
use super::{HDA_QUANTUM_FRAMES, HDA_SAMPLE_RATE};
use leviathan_dsp::MasterPeaks;

const BLOCKS_PER_SECOND: u16 = (HDA_SAMPLE_RATE as usize / HDA_QUANTUM_FRAMES) as u16;
const HOLD: u16 = BLOCKS_PER_SECOND / 6;
const CLIP_HOLD: u16 = BLOCKS_PER_SECOND * 3 / 2;

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Meter {
    peak: [f32; 2],
    hold: [u16; 2],
    clip: [u16; 2],
}
impl Meter {
    pub(super) fn push(&mut self, p: MasterPeaks) {
        for ch in 0..2 {
            if p.output[ch] >= self.peak[ch] {
                self.peak[ch] = p.output[ch];
                self.hold[ch] = HOLD;
            } else if self.hold[ch] > 0 {
                self.hold[ch] -= 1;
            } else {
                // About 30 dB per second at 750 blocks/s. Flush well above denormals.
                self.peak[ch] = (self.peak[ch] * 0.9954054).max(p.output[ch]);
                if self.peak[ch] < 0.0001 {
                    self.peak[ch] = 0.0
                }
            }
            self.clip[ch] = if p.clipped[ch] {
                CLIP_HOLD
            } else {
                self.clip[ch].saturating_sub(1)
            };
        }
    }
    /// Rounded dBFS using half-dB thresholds. Avoid log10 in the EFI build.
    pub(crate) fn reading(&self, ch: usize) -> (Option<i32>, bool) {
        // From -60.5 to -0.5 dBFS, inclusive.
        const EDGES: [f32; 61] = [
            0.0009440609,
            0.001059254,
            0.001188502,
            0.001333521,
            0.001496236,
            0.001678804,
            0.001883649,
            0.002113489,
            0.002371374,
            0.002660725,
            0.002985383,
            0.003349654,
            0.003758374,
            0.004216965,
            0.004731513,
            0.005308844,
            0.005956621,
            0.006683439,
            0.007498942,
            0.008413951,
            0.009440609,
            0.01059254,
            0.01188502,
            0.01333521,
            0.01496236,
            0.01678804,
            0.01883649,
            0.02113489,
            0.02371374,
            0.02660725,
            0.02985383,
            0.03349654,
            0.03758374,
            0.04216965,
            0.04731513,
            0.05308844,
            0.05956621,
            0.06683439,
            0.07498942,
            0.08413951,
            0.09440609,
            0.1059254,
            0.1188502,
            0.1333521,
            0.1496236,
            0.1678804,
            0.1883649,
            0.2113489,
            0.2371374,
            0.2660725,
            0.2985383,
            0.3349654,
            0.3758374,
            0.4216965,
            0.4731513,
            0.5308844,
            0.5956621,
            0.6683439,
            0.7498942,
            0.8413951,
            0.9440609,
        ];
        let n = EDGES.partition_point(|edge| *edge <= self.peak[ch]);
        ((n != 0).then_some(n as i32 - 61), self.clip[ch] != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stereo_hold_and_release() {
        let mut m = Meter::default();
        m.push(MasterPeaks {
            output: [0.5, 0.125],
            clipped: [true, false],
        });
        for _ in 0..HOLD {
            m.push(MasterPeaks::default())
        }
        assert_eq!(m.reading(0), (Some(-6), true));
        assert_eq!(m.reading(1), (Some(-18), false));
        for _ in 0..BLOCKS_PER_SECOND {
            m.push(MasterPeaks::default())
        }
        assert_eq!(m.reading(0), (Some(-36), true));
        for _ in 0..CLIP_HOLD {
            m.push(MasterPeaks::default())
        }
        assert_eq!(m.reading(0), (None, false));
        assert_eq!(m.reading(1), (None, false));
    }
}
