// SPDX-License-Identifier: BSD-3-Clause
//! LVT1 stores the tracker bank independently of the router configuration.
//! All integers are little-endian. No native Rust structs are written to FAT.
use super::*;
use crate::fat_fs::{FatFsError, FatVolume, MAX_SCORE_BYTES};
use alloc::{vec, vec::Vec};

const FILES: [&str; 2] = ["/SCOREA.LVT", "/SCOREB.LVT"];
const RATES: [PlaybackRate; 6] = [
    PlaybackRate::Quarter,
    PlaybackRate::Half,
    PlaybackRate::OneX,
    PlaybackRate::TwoX,
    PlaybackRate::FourX,
    PlaybackRate::EightX,
];

fn crc(data: &[u8]) -> u32 {
    let mut x = u32::MAX;
    for b in data {
        x ^= u32::from(*b);
        for _ in 0..8 {
            x = (x >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(x & 1));
        }
    }
    !x
}

fn percent(x: f32) -> u8 {
    (x * 100.0 + 0.5) as u8
}

impl BareMetalDspEngine {
    fn encode(&self, seq: u32) -> Vec<u8> {
        let mut v = Vec::with_capacity(MAX_SCORE_BYTES);
        v.extend(b"LVT1");
        v.extend(seq.to_le_bytes());
        v.extend((self.bpm_tenths as u16).to_le_bytes());
        v.extend([
            self.audible_mask,
            self.player.evaluator.fill_active as u8,
            self.chain_len as u8,
        ]);
        v.extend(self.order());
        for lane in 0..NUM_LANES {
            let patch = self.rack.lane_patch(lane);
            v.push(patch.machine as u8);
            for n in self.channel_millis[lane] {
                v.extend((n as i16).to_le_bytes());
            }
            for x in patch.params {
                v.extend(x.to_le_bytes());
            }
        }
        for p in self.patterns.iter() {
            v.extend([
                RATES.iter().position(|r| *r == p.rate).unwrap() as u8,
                percent(p.swing),
            ]);
            for row in 0..16 {
                let a = p.automation[row];
                v.extend([a.byte_word, a.byte_override as u8]);
                for lane in &p.lanes {
                    let n = lane[row];
                    v.extend([
                        n.midi | ((n.active as u8) << 7),
                        n.velocity,
                        percent(n.gate_fraction),
                        n.probability,
                        n.lock.mask as u8,
                    ]);
                    v.extend(n.lock.values.map(percent));
                }
            }
        }
        if self.fx != fx::Settings::default() {
            v.extend(b"FX01");
            v.push(self.fx.enabled);
            for n in self.fx.values {
                v.extend(n.to_le_bytes());
            }
        }
        let mut header = false;
        for (p, bank) in self.curves.iter().enumerate() {
            for i in 0..64 {
                let c = bank.get(i / 8, i % 8);
                if c == Default::default() {
                    continue;
                }
                if !header {
                    v.extend(b"AU01");
                    header = true;
                }
                v.extend(((p * 64 + i) as u16).to_le_bytes());
                v.push(c.shape);
                v.extend(c.points);
            }
        }
        v.extend(crc(&v).to_le_bytes());
        v
    }

    fn decode(mut buf: &[u8]) -> Option<Self> {
        fn take<const N: usize>(b: &mut &[u8]) -> Option<[u8; N]> {
            b.split_off(..N)?.try_into().ok()
        }
        let mut d = Self::new_boot_demo();
        d.set_playing(false);
        let bpm = u16::from_le_bytes(take(&mut buf)?);
        let [mask, fill, len] = take(&mut buf)?;
        if !d.set_bpm_tenths(bpm.into()) || fill > 1 {
            return None;
        }
        d.set_fill(fill != 0);
        if !d.set_chain_entries(buf.split_off(..usize::from(len))?) {
            return None;
        }
        for lane in 0..NUM_LANES {
            let [id] = take(&mut buf)?;
            let mut patch =
                LanePatch::for_machine(leviathan_dsp::MACHINE_SPECS.get(id as usize)?.kind);
            let mut mix = [0; 4];
            for m in &mut mix {
                *m = i16::from_le_bytes(take(&mut buf)?).into();
            }
            if !d.commit_lane_millis(lane, mix) {
                return None;
            }
            for x in &mut patch.params {
                *x = f32::from_le_bytes(take(&mut buf)?);
                if !(0.0..=1.0).contains(x) {
                    return None;
                }
            }
            d.rack.set_lane_patch(lane, patch);
            d.set_lane_audible(lane, mask & (1 << lane) != 0);
        }
        for p in d.patterns.iter_mut() {
            let [rate, swing] = take(&mut buf)?;
            if !(50..=75).contains(&swing) {
                return None;
            }
            p.rate = *RATES.get(rate as usize)?;
            p.swing = f32::from(swing) / 100.;
            for row in 0..16 {
                let [word, fixed] = take(&mut buf)?;
                if fixed > 1 {
                    return None;
                }
                p.automation[row] = AutomationRow {
                    byte_word: word,
                    byte_override: fixed != 0,
                    ..Default::default()
                };
                for lane in &mut p.lanes {
                    let [key, vel, gate, prob, mask] = take(&mut buf)?;
                    let locks = take::<SOUND_PARAMS>(&mut buf)?;
                    if vel > 127
                        || !(1..=100).contains(&gate)
                        || prob > 100
                        || locks.iter().any(|x| *x > 100)
                    {
                        return None;
                    }
                    let mut note = NoteCell {
                        active: key >= 128,
                        midi: key & 127,
                        velocity: vel,
                        gate_fraction: f32::from(gate) / 100.,
                        probability: prob,
                        ..Default::default()
                    };
                    note.lock.mask = mask.into();
                    note.lock.values = locks.map(|x| f32::from(x) / 100.);
                    lane[row] = note;
                }
            }
        }
        if let Some(rest) = buf.strip_prefix(b"FX01") {
            buf = rest;
            let mut s = fx::Settings::default();
            s.enabled = take::<1>(&mut buf)?[0];
            for n in &mut s.values {
                *n = i16::from_le_bytes(take(&mut buf)?);
            }
            if !s.valid() {
                return None;
            }
            d.set_fx(s);
        }
        if !buf.is_empty() {
            if take::<4>(&mut buf)? != *b"AU01" || buf.is_empty() {
                return None;
            }
            let mut next = 0;
            while !buf.is_empty() {
                let id = u16::from_le_bytes(take(&mut buf)?) as usize;
                let [shape] = take(&mut buf)?;
                let points = take::<16>(&mut buf)?;
                if id < next
                    || shape > 2
                    || points.iter().any(|&v| v > 100 && v != automation::EMPTY)
                {
                    return None;
                }
                d.curves.get_mut(id / 64)?.set(
                    id / 8 % 8,
                    id % 8,
                    automation::Curve { shape, points },
                );
                next = id + 1;
            }
        }
        d.reset_transport();
        buf.is_empty().then_some(d)
    }

    pub(crate) fn save_tracker(&self, vol: &mut dyn FatVolume) -> Result<(), &'static str> {
        let (seq, slot) = match latest(vol, &FILES)? {
            Some((n, i, _)) => (n.checked_add(1).ok_or("Generation full")?, 1 - i),
            None => (1, 0),
        };
        self.write_score(vol, FILES[slot], seq)
    }
    pub(crate) fn write_score(
        &self,
        vol: &mut dyn FatVolume,
        path: &str,
        seq: u32,
    ) -> Result<(), &'static str> {
        let encoded = self.encode(seq);
        vol.write_file(path, &encoded).map_err(|_| "Write failed")?;
        let mut check = vec![0; MAX_SCORE_BYTES];
        let len = vol
            .read_file(path, &mut check)
            .map_err(|_| "Readback failed")?;
        if check[..len] != encoded {
            return Err("Verification failed");
        }
        Ok(())
    }
    pub(crate) fn load_tracker(&mut self, vol: &mut dyn FatVolume) -> Result<(), &'static str> {
        self.load_slots(vol, &FILES)
    }
    pub(crate) fn load_slots(
        &mut self,
        vol: &mut dyn FatVolume,
        paths: &[&str],
    ) -> Result<(), &'static str> {
        let (_, _, mut new) = latest(vol, paths)?.ok_or("No valid score")?;
        // Keep lifetime counters for remote monitoring.
        new.callbacks = self.callbacks;
        new.rendered_frames = self.rendered_frames;
        new.non_silent_frames = self.non_silent_frames;
        new.peak_abs_pcm = self.peak_abs_pcm;
        new.deadline_misses = self.deadline_misses;
        new.load_hist = self.load_hist;
        new.bus_publications = self.bus_publications;
        *self = new;
        Ok(())
    }
}

// Validate the entire candidate before adopting it. A partial write or a
// structurally invalid newer generation leaves the other generation usable.
fn latest(
    vol: &mut dyn FatVolume,
    paths: &[&str],
) -> Result<Option<(u32, usize, BareMetalDspEngine)>, &'static str> {
    let mut best = None;
    let mut data = vec![0; MAX_SCORE_BYTES];
    for (i, path) in paths.iter().enumerate() {
        let len = match vol.read_file(path, &mut data) {
            Ok(n) => n,
            Err(FatFsError::NotFound) => continue,
            Err(_) => return Err("Cannot read score slot"),
        };
        if len < 12
            || &data[..4] != b"LVT1"
            || crc(&data[..len - 4]).to_le_bytes() != data[len - 4..len]
        {
            continue;
        }
        let seq = u32::from_le_bytes(data[4..8].try_into().unwrap());
        if best.as_ref().is_some_and(|(n, _, _)| *n >= seq) {
            continue;
        }
        if let Some(song) = BareMetalDspEngine::decode(&data[8..len - 4]) {
            best = Some((seq, i, song))
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat_fs::MemFatVolume;
    #[test]
    fn full_curve_bank_roundtrips_and_invalid_records_fail() {
        let mut d = BareMetalDspEngine::new_boot_demo();
        for b in &mut d.curves {
            for i in 0..64 {
                b.set(
                    i / 8,
                    i % 8,
                    automation::Curve {
                        shape: (i % 3) as u8,
                        points: [i as u8; 16],
                    },
                );
            }
        }
        let mut disk = MemFatVolume::new();
        d.save_tracker(&mut disk).unwrap();
        let mut other = BareMetalDspEngine::new_boot_demo();
        other.load_tracker(&mut disk).unwrap();
        assert_eq!(other.curves, d.curves);
        let v = d.encode(2);
        assert!(v.len() <= MAX_SCORE_BYTES);
        let end = v.len() - 4;
        assert!(BareMetalDspEngine::decode(&v[8..end - 1]).is_none());
        for (offset, bad) in [(19, 254), (18, 4), (17, 3), (1, 101)] {
            let mut corrupted = v.clone();
            corrupted[end - offset] = bad;
            assert!(BareMetalDspEngine::decode(&corrupted[8..end]).is_none());
        }
    }
    #[test]
    fn fx_trailer_is_optional_and_checked() {
        let mut d = BareMetalDspEngine::new_boot_demo();
        let legacy = d.encode(1);
        let decode = |v: &[u8]| BareMetalDspEngine::decode(&v[8..v.len() - 4]);
        assert_eq!(decode(&legacy).unwrap().fx, fx::Settings::default());
        let mut s = d.fx;
        s.enabled = 6;
        s.values[2] = -197;
        s.values[9] = 4;
        d.set_fx(s);
        let mut v = d.encode(1);
        assert_eq!(v.len(), legacy.len() + 31);
        assert_eq!(decode(&v).unwrap().fx, s);
        assert!(decode(&v[..v.len() - 1]).is_none());
        let start = v.len() - 35;
        for index in [0, 4, 5, 23] {
            let old = v[start + index];
            v[start + index] = 255;
            assert!(decode(&v).is_none());
            v[start + index] = old;
        }
    }
    #[test]
    fn recover_last_complete_generation() {
        let mut d = BareMetalDspEngine::new_boot_demo();
        let mut disk = MemFatVolume::new();
        assert!(d.set_chain_entries(&[15, 0, 2, 3]));
        assert!(d.set_lane_param_millis(3, 5, 742));
        d.patterns[15].lanes[7][15].lock.mask = 1;
        d.patterns[15].lanes[7][15].lock.values[0] = 0.89;
        let expected = d.encode(1);
        d.save_tracker(&mut disk).unwrap();
        d.set_bpm_tenths(1040);
        d.save_tracker(&mut disk).unwrap();
        d.set_bpm_tenths(1310);
        d.load_tracker(&mut disk).unwrap();
        assert_eq!(d.bpm_tenths, 1040);
        disk.write_file(FILES[1], b"LVT1 interrupted").unwrap();
        d.load_tracker(&mut disk).unwrap();
        assert_eq!(expected, d.encode(1));
        disk.write_file(FILES[0], b"broken").unwrap();
        assert!(d.load_tracker(&mut disk).is_err());
        assert_eq!(expected, d.encode(1));
    }
}
