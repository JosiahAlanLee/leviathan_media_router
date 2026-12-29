// SPDX-License-Identifier: BSD-3-Clause
//! Offline diagnostics using the actual demo, without changing any saved score.
use super::*;

#[test]
#[ignore = "five-second mix comparisons, run with --release --ignored --nocapture"]
fn kick_headroom() {
    for (mask, level) in [(1, 780), (255, 780), (255, 550), (1, 1250), (255, 1250)] {
        let mut d = BareMetalDspEngine::new_boot_demo();
        for l in 0..8 {
            assert!(d.set_lane_audible(l, mask & (1 << l) != 0));
        }
        assert!(d.set_lane_level_millis(0, level));
        let mut peak = [0u16; 2];
        let mut over = [0; 2];
        let mut sum = [0i64; 2];
        let mut rails = 0;
        let mut jump = 0;
        let mut last = 0i32;
        let mut pcm = [[0i16; 2]; HDA_QUANTUM_FRAMES];
        for _ in 0..3750 {
            d.render_quantum(None, &mut pcm, None);
            for (ch, clipped) in [d.meter.reading(0).1, d.meter.reading(1).1]
                .into_iter()
                .enumerate()
            {
                over[ch] += usize::from(clipped)
            }

            for frame in pcm {
                jump = jump.max((frame[0] as i32 - last).abs());
                last = frame[0] as i32;
                for ch in 0..2 {
                    peak[ch] = peak[ch].max(frame[ch].unsigned_abs());
                    sum[ch] += i64::from(frame[ch]);
                    rails += usize::from(frame[ch].unsigned_abs() >= 32767);
                }
            }
        }
        println!("mask={mask} kick={level} peaks={peak:?} warning_blocks={over:?} rails={rails} mean={:?} max_delta={jump}",sum.map(|x|x as f64/240000.));
        assert!(peak[0] > 0 && peak[1] > 0);
        assert_eq!(rails, 0);
    }
}

#[test]
fn aligned_kicks_warn_before_pcm_saturates() {
    let mut d = BareMetalDspEngine::new_boot_demo();
    let mut pcm = [[0i16; 2]; HDA_QUANTUM_FRAMES];
    for lane in 0..8 {
        d.rack
            .set_lane_patch(lane, LanePatch::for_machine(MachineKind::KickDrum));
        d.patterns[0].lanes[lane] = d.patterns[0].lanes[0];
        assert!(d.set_lane_mix_millis(lane, 1250, 0, 0, Some(0)));
    }
    // An opt-in, synthetic overload score for the disposable QEMU image.
    if let Some(path) = std::env::var_os("LEVIATHAN_METER_FIXTURE") {
        use crate::fat_fs::{FatVolume, MemFatVolume, MAX_FILE_READ_BYTES};
        let mut disk = MemFatVolume::new();
        d.save_tracker(&mut disk).unwrap();
        let mut buf = vec![0; MAX_FILE_READ_BYTES];
        let n = disk.read_file("/SCOREA.LVT", &mut buf).unwrap();
        std::fs::File::create_new(path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, &buf[..n]))
            .unwrap();
    }
    d.reset_transport();
    for _ in 0..64 {
        d.render_quantum(None, &mut pcm, None);
    }
    assert!(d.meter.reading(0).1 && d.meter.reading(1).1);
    assert!(d.peak_abs_pcm() < 32767);
}
