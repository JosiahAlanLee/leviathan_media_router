// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use crate::dsp_engine::automation::{Curve, EMPTY};

const TOP: usize = 28;
const BUTTONS: [&str; 5] = [" HOLD ", " LINEAR ", " SMOOTH ", " RECORD ", " CLEAR "];
#[derive(Default, Debug)]
pub(super) struct Panel {
    armed: bool,
    dragging: bool,
    changed: bool,
    last: Option<(usize, u8)>,
}
impl Editor {
    pub(super) fn has_panel(&self, c: &WorkstationConsole) -> bool {
        self.roll.is_some() && c.rows >= 34 && c.cols >= 80
    }
    fn curve(&self, d: &Dsp) -> Curve {
        d.curves[self.pat].get(self.lane, self.param)
    }
    fn write_curve(&mut self, d: &mut Dsp, new: Curve) {
        let old = self.curve(d);
        if old == new {
            return;
        }
        d.curves[self.pat].set(self.lane, self.param, new);
        if !self.automation.changed {
            self.remember(
                d,
                (self.pat, self.lane, self.row),
                Value::Curve(self.param, old),
            );
            self.automation.changed = true;
        }
    }
    fn paint(&mut self, d: &mut Dsp, step: usize, v: u8) {
        let mut curve = self.curve(d);
        if let Some((from, a)) = self.automation.last {
            let distance = if self.automation.armed {
                (step + 16 - from) % 16
            } else {
                step.abs_diff(from)
            };
            for i in 1..distance {
                let index = if self.automation.armed || step > from {
                    (from + i) % 16
                } else {
                    from - i
                };
                curve.points[index] =
                    ((a as usize * (distance - i) + v as usize * i) / distance) as u8;
            }
        }
        curve.points[step] = v;
        self.automation.last = Some((step, v));
        self.write_curve(d, curve);
    }
    // Called from the control loop even when firmware reports no pointer movement.
    pub fn tick_automation(&mut self, c: &mut WorkstationConsole, d: &mut Dsp) {
        if !self.automation.armed || !self.automation.dragging {
            return;
        }
        let s = d.score_snapshot();
        if !s.playing || self.pat != s.active_pattern {
            self.cancel_drag();
            return;
        }
        let (_, row) = d.player.cursor_position(&d.patterns[..]);
        if let Some((prev, v)) = self.automation.last {
            if row != prev {
                self.paint(d, row, v);
                c.ui_dirty = true;
            }
        }
    }
    pub(super) fn panel_pointer(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        x: usize,
        y: usize,
        press: bool,
        buttons: u8,
    ) -> bool {
        if !self.has_panel(c) {
            return false;
        }
        let w = roll::width(c.cols);
        if press && y >= 25 {
            self.follow = false;
            self.confirm = None;
            self.msg = "";
            c.ui_dirty = true;
            self.automation.changed = false;
            self.automation.last = None;
            if y == 25 && buttons == 1 {
                let mut curve = self.curve(d);
                match x.checked_sub(30).map(|x| x / 10) {
                    Some(n @ 0..=2) => {
                        curve.shape = n as u8;
                        self.write_curve(d, curve);
                    }
                    Some(3) => self.automation.armed = !self.automation.armed,
                    Some(4) => {
                        curve.points.fill(EMPTY);
                        self.write_curve(d, curve);
                        self.automation.armed = false;
                    }
                    _ => {}
                }
                return true;
            }
            if y == 26 && buttons == 1 {
                self.param = (x / (c.cols / 8)).min(7);
                return true;
            }
            if !(TOP..c.rows - 3).contains(&y) || !(6..6 + 16 * w).contains(&x) {
                return true;
            }
            self.automation.dragging = true;
            if buttons == 2 {
                self.automation.armed = false;
            }
            if self.automation.armed {
                let s = d.score_snapshot();
                if s.chain_entry.is_some() || s.active_pattern != self.pat || !s.playing {
                    d.select_pattern(self.pat, PatternLaunchMode::Immediate);
                    d.set_playing(true);
                }
            }
        }
        if !self.automation.dragging {
            return false;
        }
        c.ui_dirty = true;
        if buttons == 0 {
            self.automation = Panel::default();
            return true;
        }
        let step = if self.automation.armed {
            d.player.cursor_position(&d.patterns[..]).1
        } else {
            (x.saturating_sub(6) / w).min(15)
        };
        let height = (c.rows - 3 - TOP) * 12 - 1;
        let py = c.pointer.unwrap().1.saturating_sub(TOP * 12).min(height);
        let value = if buttons == 2 {
            EMPTY
        } else {
            (100 - (py * 100 + height / 2) / height) as u8
        };
        self.paint(d, step, value);
        true
    }
    pub(super) fn draw_panel(&self, c: &mut WorkstationConsole, d: &Dsp) {
        let curve = self.curve(d);
        let s = d.score_snapshot();
        let play = d.player.cursor_position(&d.patterns[..]).1;
        let live = s.playing && s.active_pattern == self.pat;
        let w = roll::width(c.cols);
        let h = c.rows - 3 - TOP;
        let patch = d.lane_patch(self.lane);
        let spec = &MACHINE_SPECS[patch.machine as usize];
        let mut label = StackStr::<96>::new();
        c.fill_row_bg(25, BLACK);
        let _ = write!(label, "#! AUTOMATION   {} / {}", self.lane, spec.badge);
        c.put_str(25, 1, 28, label.as_str(), WHITE, BLACK);
        for (i, title) in BUTTONS.iter().enumerate() {
            let x = 30 + 10 * i;
            let (fg, bg) = if i == curve.shape as usize {
                (BLACK, ICE)
            } else if i == 3 && self.automation.armed {
                (BLACK, SAND)
            } else {
                (WHITE, BAR)
            };
            c.put_span_bg(25, x, 9, bg);
            c.put_str(25, x, 9, title, fg, bg);
        }
        let base = patch.params[self.param];
        let (step, v) = self.automation.last.unwrap_or_else(|| {
            let i = if live { play } else { self.row };
            (i, (100. * curve.value(i, 0.).unwrap_or(base) + 0.5) as u8)
        });
        label.clear();
        let _ = write!(
            label,
            "{:02}   {}   {}%",
            step, spec.params[self.param].name, v
        );
        c.put_str(25, 81, 34, label.as_str(), SAND, BLACK);
        let tab = c.cols / 8;
        for i in 0..8 {
            let bg = if i == self.param { SELECT } else { SIDE };
            let marked = d.curves[self.pat].get(self.lane, i).points != [EMPTY; 16];
            c.put_span_bg(26, i * tab, tab - 1, bg);
            c.put_str(26, i * tab, 1, if marked { "*" } else { " " }, SAND, bg);
            c.put_str(
                26,
                i * tab + 1,
                tab - 2,
                spec.params[i].name,
                if i == self.param { WHITE } else { DIM },
                bg,
            );
        }
        for (r, t) in [(0, "100%"), (h / 2, " 50%"), (h - 1, "  0%")] {
            c.put_str(TOP + r, 1, 4, t, DIM, BASE);
        }
        for i in 0..16 {
            let x = 6 + i * w;
            let active = live && i == play;
            label.clear();
            let _ = write!(label, "{:02}", i);
            c.put_str(
                TOP + h,
                x,
                2,
                label.as_str(),
                if active { SAGE } else { DIM },
                BASE,
            );
            for j in 0..w {
                let value = curve.value(i, j as f32 / w as f32);
                let pos = ((1. - value.unwrap_or(base).clamp(0., 1.)) * ((h * 8 - 1) as f32) + 0.5)
                    as usize;
                let point = j == 0 && curve.points[i] != EMPTY;
                for r in 0..h {
                    let bg = if active {
                        SELECT
                    } else if r > pos / 8 && value.is_some() {
                        BAR
                    } else if i % 4 == 0 {
                        SIDE
                    } else {
                        BASE
                    };
                    let (ch, fg) = if r == pos / 8 {
                        if point {
                            (0x88, SAND)
                        } else {
                            (
                                0x90 + (pos % 8) as u8,
                                if value.is_some() { ICE } else { FAINT },
                            )
                        }
                    } else if j == 0 {
                        (0x89, if active { SAGE } else { FAINT })
                    } else {
                        (b' ', DIM)
                    };
                    c.grid.back[TOP + r][x + j] = Cell { ch, fg, bg };
                }
            }
        }
        c.fill_row_bg(c.rows - 2, SIDE);
        let hint = if self.automation.armed {
            " RECORD   Hold left in the graph and move vertically   /   Release to finish   /   One undo per take"
        } else {
            " Left   draw points     Right   erase     Record   write at playhead     [ ]   parameter     8   tracker"
        };
        c.put_str(
            c.rows - 2,
            1,
            c.cols - 2,
            hint,
            if self.automation.armed { SAND } else { WHITE },
            SIDE,
        );
    }
}
