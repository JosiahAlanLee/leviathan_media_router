// SPDX-License-Identifier: BSD-3-Clause
//! Observe local workstation stems only. Network playback retains the LAN-aware mixer.
use super::*;
use leviathan_dsp::StereoDelay;
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Signal {
    pub levels: [u8; 8],
    pub kick: u8,
    pub beat: u16,
    pub clip: bool,
    pub send: u8,
    pub drive: u8,
    pub note: u8,
    pub velocity: u8,
}
impl Signal {
    pub fn level(self, lane: usize) -> u8 {
        self.levels[lane]
    }
}
pub(crate) struct Tap {
    pub(super) delays: Box<[StereoDelay; 8]>,
    peaks: [f32; 8],
    beat: u16,
}
impl Tap {
    pub fn new() -> Self {
        let mut delays = Box::<[StereoDelay]>::new_uninit_slice(8);
        for slot in delays.iter_mut() {
            StereoDelay::init(slot, HDA_SAMPLE_RATE as f32);
        }
        // SAFETY: StereoDelay::init initialized every slot in place above.
        let delays = unsafe { delays.assume_init() };
        Self {
            delays: delays.try_into().ok().unwrap(),
            peaks: [0.; 8],
            beat: 0,
        }
    }
    pub(super) fn observe(&mut self, stems: [[f32; 2]; 8], beat: f64) {
        for (peak, [l, r]) in self.peaks.iter_mut().zip(stems) {
            *peak = peak.max(l.abs()).max(r.abs());
        }
        self.beat = ((beat - beat as u64 as f64) * 65535.) as u16;
    }
    pub fn render(&mut self, d: &mut BareMetalDspEngine, pcm: &mut [[i16; 2]; HDA_QUANTUM_FRAMES]) {
        d.render_inner(None, pcm, None, Some(self));
    }
    pub fn latch(&mut self, d: &BareMetalDspEngine, s: &mut Signal) {
        s.beat = self.beat;
        s.clip = d.meter.reading(0).1 || d.meter.reading(1).1;
        s.drive = if d.fx.on(3) {
            (d.fx.values[10] as u32 * 255 / 36) as u8
        } else {
            0
        };
        s.send = 0;
        for (l, v) in s.levels.iter_mut().enumerate() {
            let peak = (self.peaks[l] * 1200.) as u8;
            *v = if d.audible_mask() & (1 << l) == 0 {
                0
            } else {
                peak.max(v.saturating_sub(16))
            };
            let ch = d.channels[l];
            s.send = s
                .send
                .saturating_add((*v as f32 * ch.fx_send.max(ch.delay_send)) as u8);
        }
        s.kick = s.levels[0];
        self.peaks.fill(0.);
    }
}
#[test]
fn stem_tap_preserves_master_pcm() {
    let mut a = BareMetalDspEngine::new_boot_demo();
    let mut b = BareMetalDspEngine::new_boot_demo();
    let mut tap = Tap::new();
    let mut signal = Signal::default();
    let mut pcm = [[0; 2]; HDA_QUANTUM_FRAMES];
    let mut other = pcm;
    for d in [&mut a, &mut b] {
        d.set_playing(true);
    }
    for i in 0..256 {
        if i == 128 {
            a.set_playing(false);
            b.set_playing(false);
        }
        a.render_quantum(None, &mut pcm, None);
        tap.render(&mut b, &mut other);
        assert_eq!(pcm, other);
    }
    tap.latch(&b, &mut signal);
    assert!(signal.levels.iter().any(|&v| v > 0));
}
