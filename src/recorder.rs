// SPDX-License-Identifier: BSD-3-Clause
//! Capture the synth before the emulated sound card. No file I/O or
//! allocation takes place inside the audio callback.
use crate::fat_fs::{FatFsError, FatVolume};
use crate::hda::{HDA_QUANTUM_FRAMES, HDA_SAMPLE_RATE};
use alloc::vec::Vec;
const HEADER: usize = 44;
pub(crate) const LIMIT: usize = 24 * 1024 * 1024;
const TAIL: usize = 4 * HDA_SAMPLE_RATE as usize / HDA_QUANTUM_FRAMES;

#[derive(Debug, Default)]
pub(crate) struct Recorder {
    data: Vec<u8>,
    tail: usize,
    full: bool,
}

impl Recorder {
    pub fn active(&self) -> bool {
        !self.data.is_empty()
    }
    pub fn start(&mut self) -> Result<(), &'static str> {
        self.data
            .try_reserve_exact(LIMIT)
            .map_err(|_| "Insufficient recording memory")?;
        self.data.resize(HEADER, 0);
        self.tail = TAIL;
        self.full = false;
        Ok(())
    }
    pub fn capture(&mut self, block: &[[i16; 2]; HDA_QUANTUM_FRAMES], playing: bool) {
        if !self.active() || self.tail == 0 || self.full {
            return;
        }
        if self.data.len() + 4 * block.len() > LIMIT {
            self.full = true;
            return;
        }
        for frame in block {
            self.data.extend(frame[0].to_le_bytes());
            self.data.extend(frame[1].to_le_bytes());
        }
        if !playing {
            self.tail -= 1;
        }
    }
    pub fn finish(&mut self, vol: &mut dyn FatVolume) -> Option<&'static str> {
        if !self.active() || (self.tail != 0 && !self.full) {
            return None;
        }
        let mut complete = core::mem::take(self);
        if complete.full {
            return Some("Take exceeds 24 MiB. Shorten the order. No file written.");
        }
        let data = &mut complete.data;
        let len = data.len() as u32;
        data[..HEADER]
            .copy_from_slice(b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x02\0........\x04\0\x10\0data....");
        data[4..8].copy_from_slice(&(len - 8).to_le_bytes());
        data[24..28].copy_from_slice(&HDA_SAMPLE_RATE.to_le_bytes());
        data[28..32].copy_from_slice(&(HDA_SAMPLE_RATE * 4).to_le_bytes());
        data[40..44].copy_from_slice(&(len - 44).to_le_bytes());
        for i in 0..100 {
            let mut name = *b"/TAKE00.WAV";
            name[5] += i / 10;
            name[6] += i % 10;
            let path = core::str::from_utf8(&name).unwrap();
            match vol.read_file(path, &mut [0; 1]) {
                Err(FatFsError::NotFound) => {
                    return Some(if vol.write_file(path, data).is_ok() {
                        if cfg!(feature = "workstation-release") {
                            "Saved new TAKE##.WAV."
                        } else {
                            "Saved new TAKE##.WAV. F3 for files."
                        }
                    } else {
                        "WAV write failed. Check free space."
                    })
                }
                Err(FatFsError::TooLarge) | Err(FatFsError::IsDirectory) | Ok(_) => continue,
                _ => return Some("Cannot inspect take files"),
            }
        }
        Some("Take slots full")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat_fs::MemFatVolume;
    #[test]
    fn header_and_existing_takes() {
        let mut r = Recorder::default();
        let mut vol = MemFatVolume::new();
        vol.write_file("/TAKE00.WAV", b"old").unwrap();
        r.start().unwrap();
        r.tail = 1;
        r.capture(&[[123, -1]; HDA_QUANTUM_FRAMES], false);
        r.finish(&mut vol).unwrap();
        let mut out = [0; 300];
        assert_eq!(vol.read_file("/TAKE01.WAV", &mut out), Ok(300));
        assert_eq!(&out[40..48], &[0, 1, 0, 0, 123, 0, 255, 255]);
        assert_eq!(vol.read_file("/TAKE00.WAV", &mut out), Ok(3));
    }
}
