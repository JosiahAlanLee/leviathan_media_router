// SPDX-License-Identifier: BSD-3-Clause
//! Normalized patch controls. One drag owns its original slider until release.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Panel {
    pub top: usize,
    cols: usize,
    span: usize,
    stride: usize,
}

struct Slider {
    x: usize,
    y: usize,
    width: usize,
}

impl Panel {
    pub fn new(c: &WorkstationConsole, expanded: bool) -> Option<Self> {
        if c.cols < 54 || c.rows < 20 {
            return None;
        }
        if Self::compact(c) {
            expanded.then_some(Self {
                top: 4,
                cols: 2,
                span: (c.cols - LEFT) / 2,
                stride: if c.rows >= 23 { 3 } else { 2 },
            })
        } else {
            Some(Self {
                top: 25,
                cols: 4,
                span: (c.cols - LEFT) / 4,
                stride: 3,
            })
        }
    }
    pub fn compact(c: &WorkstationConsole) -> bool {
        c.rows < 38 || c.cols < 104
    }
    fn slider(self, i: usize) -> Slider {
        Slider {
            x: LEFT + 1 + i % self.cols * self.span,
            y: self.top + 2 + i / self.cols * self.stride,
            width: self.span - 2,
        }
    }

    fn position(self, i: usize, px: usize) -> f32 {
        let s = self.slider(i);
        // Center of the first and last track cells maps exactly to 0 and 100.
        let start = (s.x + 2) * 8 + 4;
        let range = (s.width - 5) * 8;
        let distance = px.saturating_sub(start).min(range);
        ((distance * 100 + range / 2) / range) as f32 / 100.
    }

    pub fn draw(self, c: &mut WorkstationConsole, picker: Picker) {
        let patch = picker.patch();
        let mut line = StackStr::<64>::new();
        for (i, param) in MACHINE_SPECS[picker.choice].params.iter().enumerate() {
            let s = self.slider(i);
            let value = (patch.params[i] * 100. + 0.5) as usize;
            let hot = picker.drag == Some(i);
            let x = s.x;
            let y = s.y;
            let width = s.width;
            let lit = ((width - 5) * value + 50) / 100;
            c.put_str(
                y - 1,
                x,
                width - 5,
                param.name,
                if hot { SAND } else { WHITE },
                BASE,
            );
            line.clear();
            let _ = write!(line, "{:3}%", value);
            c.put_str(
                y - 1,
                x + width - 4,
                4,
                line.as_str(),
                if hot { SAND } else { ICE },
                BASE,
            );
            c.put_str(y, x, 2, "- ", WHITE, BAR);
            c.put_str(y, x + width - 2, 2, " +", WHITE, BAR);
            c.put_span_bg(y, x + 2, width - 4, BLACK);
            c.put_span_bg(y, x + 2, lit, SELECT);
            c.put_span_bg(y, x + 2 + lit, 1, if hot { SAND } else { ICE });
        }
    }
}

impl Picker {
    pub(super) fn patch(self) -> LanePatch {
        let kind = MACHINE_SPECS[self.choice].kind;
        self.edited.unwrap_or_else(|| {
            if self.original.machine == kind {
                self.original
            } else {
                LanePatch::for_machine_with_calibration(kind)
            }
        })
    }
    pub(super) fn revert(&mut self, d: &mut Dsp) {
        if self.edited.take().is_some() {
            d.replace_lane_patch(self.lane, self.original);
        }
        self.drag = None;
    }
    // Keep unedited parameters at full precision, including imported patches.
    fn preview(&mut self, d: &mut Dsp, i: usize, value: f32) {
        let mut patch = self.patch();
        patch.params[i] = value;
        // A new machine with factory values still differs from the assigned patch.
        self.edited = (patch != self.original).then_some(patch);
        d.replace_lane_patch(self.lane, patch);
    }

    pub(super) fn adjust(
        &mut self,
        c: &WorkstationConsole,
        d: &mut Dsp,
        press: bool,
        left: bool,
        x: usize,
        y: usize,
    ) -> bool {
        let Some(panel) = Panel::new(c, self.expanded) else {
            return false;
        };
        let Some((px, _)) = c.pointer else {
            return false;
        };
        if let Some(i) = self.drag {
            if left {
                self.preview(d, i, panel.position(i, px));
            } else {
                self.drag = None;
            }
            return true;
        }
        if !press {
            return false;
        }
        for i in 0..8 {
            let s = panel.slider(i);
            if !(s.x..s.x + s.width).contains(&x) || !(s.y - 1..=s.y).contains(&y) {
                continue;
            }
            let value = if !left {
                LanePatch::for_machine_with_calibration(self.patch().machine).params[i]
            } else if y != s.y {
                return true;
            } else if x < s.x + 2 || x >= s.x + s.width - 2 {
                let old = (self.patch().params[i] * 100. + 0.5) as i32;
                (old + if x < s.x + 2 { -1 } else { 1 }).clamp(0, 100) as f32 / 100.
            } else {
                self.drag = Some(i);
                panel.position(i, px)
            };
            self.preview(d, i, value);
            return true;
        }
        false
    }
}
