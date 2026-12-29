// SPDX-License-Identifier: BSD-3-Clause
//! Rectangles are local to a pattern. Only whole-pattern copies include timing and automation.
use super::*;
use leviathan_core::Pattern;

#[derive(Debug, Clone, Copy)]
pub(super) struct Rect {
    lane: usize,
    row: usize,
    pub(super) width: usize,
    pub(super) height: usize,
}

impl Rect {
    pub(super) fn contains(self, lane: usize, row: usize) -> bool {
        (self.lane..self.lane + self.width).contains(&lane)
            && (self.row..self.row + self.height).contains(&row)
    }

    fn cells(self) -> impl Iterator<Item = (usize, usize)> {
        (self.lane..self.lane + self.width)
            .flat_map(move |l| (self.row..self.row + self.height).map(move |r| (l, r)))
    }
}

#[derive(Debug, Clone)]
pub(super) struct Block {
    pub(super) area: Rect,
    notes: Vec<NoteCell>,
}

impl Block {
    pub(super) fn lane_range(p: &Pattern, lane: usize, from: usize, to: usize) -> Self {
        Self::capture(
            p,
            Rect {
                lane,
                row: from.min(to),
                width: 1,
                height: from.abs_diff(to) + 1,
            },
        )
    }

    fn capture(p: &Pattern, area: Rect) -> Self {
        let mut notes = Vec::with_capacity(area.width * area.height);
        notes.extend(area.cells().map(|(l, r)| p.lanes[l][r]));
        Self { area, notes }
    }

    pub(super) fn changed(&self, p: &Pattern) -> bool {
        self.area
            .cells()
            .zip(&self.notes)
            .any(|((l, r), n)| p.lanes[l][r] != *n)
    }

    pub(super) fn exchange(&mut self, p: &mut Pattern) {
        for ((l, r), n) in self.area.cells().zip(&mut self.notes) {
            core::mem::swap(&mut p.lanes[l][r], n);
        }
    }
}

impl Editor {
    pub(super) fn selection(&self) -> Option<Rect> {
        self.anchor.map(|(lane, row)| Rect {
            lane: lane.min(self.lane),
            row: row.min(self.row),
            width: lane.abs_diff(self.lane) + 1,
            height: row.abs_diff(self.row) + 1,
        })
    }

    // The clipboard is a snapshot, so overlapping moves and repeated pastes are safe.
    pub(super) fn block_key(&mut self, key: ConsoleKey, d: &mut Dsp) -> bool {
        let cursor = (self.pat, self.lane, self.row);
        let p = &mut d.patterns[self.pat];
        if key == Char(b'1') {
            self.anchor = if self.anchor.is_some() {
                None
            } else {
                Some((self.lane, self.row))
            };
            return true;
        }
        if key == F10 {
            if let Some(Clip::Block(clip)) = &self.clipboard {
                let (lane, row) = self
                    .selection()
                    .map_or((self.lane, self.row), |a| (a.lane, a.row));
                let area = Rect {
                    lane,
                    row,
                    ..clip.area
                };
                if lane + area.width > 8 || row + area.height > 16 {
                    self.msg = "Block does not fit. Move the cursor up or left.";
                    return true;
                }
                let old = Block::capture(p, area);
                for ((l, r), n) in area.cells().zip(&clip.notes) {
                    p.lanes[l][r] = *n;
                }
                self.lane = lane;
                self.row = row;
                self.anchor = Some((lane + area.width - 1, row + area.height - 1));
                self.remember(d, cursor, Value::Block(old));
                self.msg = "Block pasted";
                return true;
            }
            if self.anchor.is_some() {
                self.msg = "Copy a block first. Esc leaves block mode.";
                return true;
            }
        }
        let Some(area) = self.selection() else {
            return false;
        };
        match key {
            Escape => self.anchor = None,
            Up => self.row = self.row.saturating_sub(1),
            Down => self.row = (self.row + 1).min(15),
            Left => self.lane = self.lane.saturating_sub(1),
            Right => self.lane = (self.lane + 1).min(7),
            Home => self.row = 0,
            End => self.row = 15,
            F9 | Backspace | Delete => {
                let old = Block::capture(p, area);
                if key != Delete {
                    self.clipboard = Some(Clip::Block(old.clone()));
                    self.copied = Some(self.pat);
                }
                self.anchor = None;
                self.lane = area.lane;
                self.row = area.row;
                if key != F9 {
                    for (l, r) in area.cells() {
                        p.lanes[l][r] = NoteCell::default();
                    }
                    self.remember(d, cursor, Value::Block(old));
                }
                self.msg = match key {
                    F9 => "Block copied. Move to destination and press F10.",
                    Backspace => "Block cut. Move to destination and press F10.",
                    _ => "Block cleared",
                };
            }
            Char(ch @ (b'-' | b'=' | b',' | b'/')) => {
                let delta: i16 = match ch {
                    b'-' => -1,
                    b'=' => 1,
                    b',' => -12,
                    _ => 12,
                };
                let mut active = false;
                for (l, r) in area.cells() {
                    let n = &p.lanes[l][r];
                    if n.active {
                        active = true;
                        if !(0..=127).contains(&(i16::from(n.midi) + delta)) {
                            self.msg = "Transpose cancelled. A note would exceed MIDI 0-127.";
                            return true;
                        }
                    }
                }
                if !active {
                    self.msg = "No active notes in block";
                    return true;
                }
                let old = Block::capture(p, area);
                for (l, r) in area.cells() {
                    let n = &mut p.lanes[l][r];
                    if n.active {
                        n.midi = (i16::from(n.midi) + delta) as u8;
                    }
                }
                self.remember(d, cursor, Value::Block(old));
                self.msg = match delta {
                    -12 => "Block down one octave",
                    12 => "Block up one octave",
                    -1 => "Block down one semitone",
                    _ => "Block up one semitone",
                };
            }
            F2 | F5 | F7 | Char(b' ') => return false,
            PageUp | PageDown | F4 | F6 | F8 | F11 | F12 | Enter | Char(b'a' | b'f' | b'p') => {
                self.anchor = None;
                return false;
            }
            _ => self.msg = "Esc leaves block mode",
        }
        true
    }
}
