// SPDX-License-Identifier: BSD-3-Clause
//! Pointer gestures use the same pattern cells, clipboard and history as the keyboard.
use super::*;

#[derive(Debug, Default)]
pub(super) struct Mouse {
    buttons: u8,
    drag: Option<Drag>,
}

#[derive(Debug, Copy, Clone)]
enum Drag {
    Grid(usize, usize),
    Roll { step: usize, moving: bool },
}

fn roll_target(roll: &roll::Roll, cols: usize, x: usize, y: usize) -> Option<(usize, u8)> {
    if !(4..20).contains(&y) {
        return None;
    }
    let step = x.checked_sub(6)? / roll::width(cols);
    (step < 16).then_some((step, roll.low + 15 - (y - 4) as u8))
}

impl Mouse {
    pub(super) fn pressed(&self) -> bool {
        self.buttons != 0
    }
}
impl Editor {
    pub fn suppress_pointer(&mut self, left: bool, right: bool) {
        self.cancel_drag();
        self.mouse.buttons = u8::from(left) | u8::from(right) << 1;
    }

    pub fn cancel_drag(&mut self) {
        self.visual.drag = None;
        self.automation = Default::default();
        self.mouse.drag = None;
        self.desk.drag = None;
        if let Some(p) = &mut self.picker {
            p.drag = None;
        }
    }

    /// Relative motion and current button levels from a successful firmware poll.
    pub fn pointer(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        dx: i32,
        dy: i32,
        left: bool,
        right: bool,
    ) {
        let buttons = u8::from(left) | u8::from(right) << 1;
        let prev = core::mem::replace(&mut self.mouse.buttons, buttons);
        if !self.open || self.rec.active() || self.order.is_some() || self.tempo.is_some() {
            self.cancel_drag();
            c.hide_pointer();
            return;
        }
        if buttons == prev && dx == 0 && dy == 0 {
            return;
        }
        let (x, y) = c.move_pointer(dx, dy);
        if buttons == 0 && prev == 0 {
            return;
        }
        if buttons == 3 || (prev != 0 && buttons != prev && buttons != 0) {
            self.cancel_drag();
            return;
        }
        let press = prev == 0 && buttons != 0;
        if self.shell_pointer(c, d, x, y, press, left) {
            return;
        }
        if self.visual.open {
            self.visual_pointer(c, d, x, y, press, buttons);
            return;
        }
        if self.desk.open {
            self.desk_pointer(c, d, x, y, press, left);
            return;
        }
        if self.picker.is_some() {
            self.instrument_pointer(c, d, press, left, x, y);
            return;
        }
        if self.browsing() {
            if press && left {
                self.files.click(x, y, c);
            }
            return;
        }
        if press && left && self.visual_ready(c) && y == 20 && x >= c.cols - 11 {
            self.open_visual(c);
            return;
        }
        if self.panel_pointer(c, d, x, y, press, buttons) {
            return;
        }
        if press {
            self.cancel_drag();
            self.confirm = None;
            self.msg = "";
            c.ui_dirty = true;
            if left {
                if self.midi_present
                    && y == 21
                    && c.cols >= 64
                    && (c.cols - 18..c.cols - 1).contains(&x)
                {
                    self.toggle_midi(c, d);
                    return;
                }
                let (mx, my) = desk::button(c);
                if y == my && (mx..mx + 7).contains(&x) {
                    self.show_desk(c);
                    return;
                }
                let (ix, iy) = instruments::button(c);
                if y == iy && (ix..ix + instruments::LABEL.len()).contains(&x) {
                    self.open_instruments(c, d, self.lane);
                    return;
                }
                if self.roll.is_none() && y == 3 && x >= 4 {
                    let lane = (x - 4) / grid_width(c.cols);
                    if lane < 8 {
                        self.open_instruments(c, d, lane);
                    }
                    return;
                }
                let (bx, by) = browser::button(c);
                if y == by && (bx..bx + 7).contains(&x) {
                    self.files.pending = Some(Char(b'`'));
                    return;
                }
                if (y == 1
                    && d.order().len() + 26 <= c.cols
                    && (c.cols - 17..c.cols - 7).contains(&x))
                    || (y == 22 && (1..15).contains(&x))
                {
                    self.roll_key(Char(b'8'), d);
                    return;
                }
                if y == 22 && ((53..58).contains(&x) || (59..64).contains(&x)) {
                    self.bump_gain(d, x >= 59);
                    return;
                }
                if y == 22 && (17..31).contains(&x) {
                    d.set_playing(!d.score_snapshot().playing);
                    return;
                }
                if y == 22 && ((33..41).contains(&x) || (43..51).contains(&x)) {
                    self.anchor = None;
                    self.follow = false;
                    self.history_step(d, x >= 43);
                    self.focus_roll(d);
                    return;
                }
            }
        }
        if !press && self.mouse.drag.is_none() {
            return;
        }
        if let Some(roll) = &mut self.roll {
            let side = 7 + 16 * roll::width(c.cols);
            if press
                && left
                && side + 10 <= c.cols
                && (side..side + 10).contains(&x)
                && (4..12).contains(&y)
            {
                self.follow = false;
                self.lane = y - 4;
                self.focus_roll(d);
                return;
            }
            let Some((step, pitch)) = roll_target(roll, c.cols, x, y) else {
                if !left {
                    self.cancel_drag();
                }
                return;
            };
            self.follow = false;
            let lane = self.lane;
            let pat = self.pat;
            let target = d.patterns[pat].lanes[lane][step];
            let hit = target.active && target.midi == pitch;
            if press {
                if right {
                    if hit {
                        self.erase_step(d, lane, step);
                    }
                    return;
                }
                self.mouse.drag = Some(Drag::Roll { step, moving: hit });
            }
            if let Some(Drag::Roll { step: from, moving }) = self.mouse.drag {
                c.ui_dirty = true;
                self.row = step;
                roll.focus(pitch);
                if !left {
                    self.mouse.drag = None;
                    if moving && from != step && target.active {
                        self.msg = "Step occupied. Move cancelled.";
                        return;
                    }
                    let pattern = &mut d.patterns[pat];
                    let old = if moving && from != step {
                        let saved = block::Block::lane_range(pattern, lane, from, step);
                        pattern.lanes[lane][step] = core::mem::take(&mut pattern.lanes[lane][from]);
                        Value::Block(saved)
                    } else {
                        Value::Note(target)
                    };
                    let n = &mut pattern.lanes[lane][step];
                    n.active = true;
                    n.midi = pitch;
                    self.remember(d, (pat, lane, if moving { from } else { step }), old);
                }
            }
        } else {
            let width = grid_width(c.cols);
            let target = x
                .checked_sub(4)
                .map(|off| off / width)
                .filter(|&l| l < 8 && (4..20).contains(&y));
            if let Some(lane) = target {
                let step = y - 4;
                self.follow = false;
                if press && right {
                    self.erase_step(d, lane, step);
                    return;
                }
                if press {
                    self.mouse.drag = Some(Drag::Grid(lane, step));
                }
                if let Some(Drag::Grid(l, r)) = self.mouse.drag {
                    self.lane = lane;
                    self.row = step;
                    self.anchor = ((lane, step) != (l, r)).then_some((l, r));
                    c.ui_dirty = true;
                }
            }
            if !left {
                self.cancel_drag();
            }
        }
    }

    fn erase_step(&mut self, d: &mut Dsp, lane: usize, step: usize) {
        self.anchor = None;
        self.lane = lane;
        self.row = step;
        let old = core::mem::take(&mut d.patterns[self.pat].lanes[lane][step]);
        if let Some(roll) = &mut self.roll {
            roll.focus(old.midi);
        }
        self.remember(d, (self.pat, lane, step), Value::Note(old));
    }
}
