// SPDX-License-Identifier: BSD-3-Clause
//! A lane editor. Only the pitch cursor and viewport are local to this view.
use super::*;

#[derive(Debug)]
pub(super) struct Roll {
    pub(super) pitch: u8,
    pub(super) low: u8,
}

impl Roll {
    fn new(pitch: u8) -> Self {
        Self {
            pitch,
            low: pitch.saturating_sub(6).min(112),
        }
    }

    pub(super) fn focus(&mut self, pitch: u8) {
        self.pitch = pitch;
        if !(self.low..=self.low + 15).contains(&pitch) {
            self.low = pitch.saturating_sub(6).min(112);
        }
    }
}

pub(super) fn width(cols: usize) -> usize {
    (cols.saturating_sub(6) / 16).clamp(2, 6)
}

impl Editor {
    pub(super) fn focus_roll(&mut self, d: &Dsp) {
        let note = d.patterns[self.pat].lanes[self.lane][self.row];
        if let Some(roll) = &mut self.roll {
            if note.active {
                roll.focus(note.midi);
            }
        }
    }

    pub(super) fn roll_key(&mut self, key: ConsoleKey, d: &mut Dsp) -> bool {
        let (p, l, r) = (self.pat, self.lane, self.row);
        let lanes = &d.patterns[p].lanes;
        if key == Char(b'8') {
            self.anchor = None;
            self.roll = if self.roll.is_some() {
                None
            } else {
                let n = lanes[l][r];
                Some(Roll::new(if n.active {
                    n.midi
                } else {
                    (60 + self.octave * 12) as u8
                }))
            };
            return true;
        }
        let Some(roll) = &mut self.roll else {
            return false;
        };
        match key {
            Left => self.row = (r + 15) % 16,
            Right => self.row = (r + 1) % 16,
            Home => self.row = 0,
            End => self.row = 15,
            PageUp => self.lane = (l + 7) % 8,
            PageDown => self.lane = (l + 1) % 8,
            Up | Down => {
                roll.focus(if key == Up {
                    (roll.pitch + 1).min(127)
                } else {
                    roll.pitch.saturating_sub(1)
                });
                return true;
            }
            Char(b'4') => {
                let cell = &mut d.patterns[p].lanes[l][r];
                let old = Value::Note(*cell);
                cell.active = true;
                cell.midi = roll.pitch;
                self.advance();
                self.remember(d, (p, l, r), old);
                return true;
            }
            Escape => {
                self.roll = None;
                return true;
            }
            F1 => {
                self.msg =
                    "Arrows aim. 4 writes pitch. Del clears this lane step. PgUp/Dn lanes. 8 grid.";
                return true;
            }
            // Rectangles span lanes, so show the complete selection in the tracker.
            Char(b'1') => {
                self.roll = None;
                return false;
            }
            F10 if matches!(self.clipboard, Some(Clip::Block(_))) => {
                self.roll = None;
                return false;
            }
            _ => return false,
        }
        let n = lanes[self.lane][self.row];
        if n.active {
            roll.focus(n.midi);
        }
        true
    }
}

// Console cells outside printable ASCII are reserved for graphical tiles.
// A bar spans 1..8 logical pixels per tile at either framebuffer scale.
const BAR: u8 = 0x80;
const RULE: u8 = 0x89;
const GHOST: u8 = 0x8a;
const AIM: u8 = 0x8b;
pub(crate) fn glyph(ch: u8) -> [u8; 8] {
    match ch {
        0x81..=0x88 => [0xff << (8 - (ch - BAR)); 8],
        0x90..=0x97 => {
            let mut bits = [0; 8];
            bits[(ch - 0x90) as usize] = 255;
            bits[((ch - 0x90) as usize + 1).min(7)] = 255;
            bits
        }
        RULE => [0x80; 8],
        GHOST => [0, 0, 0, 255, 255, 0, 0, 0],
        AIM => [255, 0, 0, 0, 0, 0, 0, 255],
        _ => [0; 8],
    }
}

impl Roll {
    pub(super) fn draw(
        &self,
        c: &mut WorkstationConsole,
        d: &Dsp,
        ed: &Editor,
        playing: Option<usize>,
    ) {
        let lanes = &d.patterns[ed.pat].lanes;
        let width = width(c.cols);
        let mut label = StackStr::<32>::new();
        let dark = BASE;
        let gold = SAND;
        for t in 0..16 {
            let x = 6 + t * width;
            let live = playing == Some(t);
            let bg = if live {
                SAGE
            } else if t == ed.row {
                gold
            } else if (t / 4) % 2 == 0 {
                graphite::BAR
            } else {
                SIDE
            };
            c.put_span_bg(3, x, width, bg);
            label.clear();
            let _ = write!(label, "{:02}", t);
            c.put_str(
                3,
                x + usize::from(width > 2),
                2,
                label.as_str(),
                if live || t == ed.row { dark } else { WHITE },
                bg,
            );
        }
        c.put_str(3, 1, 4, "STEP", DIM, dark);
        for y in 0..16 {
            let pitch = self.low + 15 - y as u8;
            let key = pitch % 12;
            let black = matches!(key, 1 | 3 | 6 | 8 | 10);
            let row = 4 + y;
            let key_bg = if pitch == self.pitch {
                gold
            } else if black {
                BLACK
            } else {
                DIM
            };
            label.clear();
            let _ = write!(
                label,
                "{}{}",
                NAMES[key as usize],
                i16::from(pitch / 12) - 1
            );
            c.put_span_bg(row, 0, 5, key_bg);
            c.put_str(
                row,
                1,
                4,
                label.as_str(),
                if black && pitch != self.pitch {
                    WHITE
                } else {
                    dark
                },
                key_bg,
            );
            for t in 0..16 {
                let x = 6 + t * width;
                let n = lanes[ed.lane][t];
                let live = playing == Some(t);
                let cursor = t == ed.row && pitch == self.pitch;
                let bg = if t == ed.row {
                    SELECT
                } else if black {
                    dark
                } else {
                    SIDE
                };
                let active = n.active && n.midi == pitch;
                let ghost = !active && lanes.iter().any(|l| l[t].active && l[t].midi == pitch);
                let pixels = ((n.gate_fraction * (8 * (width - 1)) as f32 + 0.5) as usize)
                    .clamp(1, 8 * (width - 1));
                for i in 0..width {
                    let count = pixels.saturating_sub(i.saturating_sub(1) * 8).min(8);
                    let (ch, fg) = if i == 0 {
                        (
                            RULE,
                            if live {
                                SAGE
                            } else if t % 4 == 0 {
                                DIM
                            } else {
                                graphite::BAR
                            },
                        )
                    } else if active && count > 0 {
                        (
                            BAR + count as u8,
                            if cursor {
                                gold
                            } else if live {
                                SAGE
                            } else if n.lock.mask != 0 {
                                SAND
                            } else {
                                ICE
                            },
                        )
                    } else if cursor {
                        (AIM, gold)
                    } else if ghost {
                        (GHOST, DIM)
                    } else {
                        (b' ', WHITE)
                    };
                    if row < c.rows && x + i < c.cols {
                        c.grid.back[row][x + i] = Cell { ch, fg, bg };
                    }
                }
            }
        }
        let side = 7 + 16 * width;
        if side + 10 <= c.cols {
            for row in 3..20 {
                c.put_span_bg(
                    row,
                    side,
                    c.cols - side,
                    if row == 3 { graphite::BAR } else { SIDE },
                );
            }
            c.put_str(3, side, 10, "LANES", WHITE, graphite::BAR);
            for l in 0..8 {
                let lane = d.lane_snapshot(l).unwrap();
                label.clear();
                let _ = write!(
                    label,
                    "{} {:.5} {}",
                    l,
                    MACHINE_SPECS[lane.machine_id].badge,
                    if lane.audible { " " } else { "M" }
                );
                if l == ed.lane {
                    c.put_span_bg(4 + l, side, c.cols - side, SELECT);
                }
                c.put_str(
                    4 + l,
                    side,
                    10,
                    label.as_str(),
                    if l == ed.lane { WHITE } else { DIM },
                    if l == ed.lane { SELECT } else { SIDE },
                );
            }
            for (i, (name, color)) in [
                ("NOTE", ICE),
                ("OTHER LANE", DIM),
                ("PLAYHEAD", SAGE),
                ("AIM / LOCK", gold),
            ]
            .iter()
            .enumerate()
            {
                c.put_str(14 + i, side, 10, name, *color, SIDE);
            }
        }
    }
}
