// SPDX-License-Identifier: BSD-3-Clause
//! Mixer subview. A drag keeps its original parameter until release.
use super::*;
use crate::dsp_engine::fx::{Settings, LIMITS};
use desk::Control;

#[derive(Clone, Copy)]
enum Field {
    Global(usize),
    Send(Control),
    Times,
}
use Field::*;
const ROWS: [(&str, Field); 16] = [
    ("Mode", Global(0)),
    ("All lanes", Global(1)),
    ("Lane send", Send(Control::Delay)),
    ("Stereo", Times),
    ("Lane send", Send(Control::Space)),
    ("Shift", Global(2)),
    ("Feedback", Global(3)),
    ("Decay", Global(4)),
    ("120 Hz", Global(5)),
    ("500 Hz", Global(6)),
    ("2.2 kHz", Global(7)),
    ("6.5 kHz", Global(8)),
    ("Mode", Global(9)),
    ("Drive", Global(10)),
    ("Tone", Global(11)),
    ("Wet mix", Global(12)),
];
impl Field {
    fn range(self) -> (i16, i16) {
        match self {
            Global(i) => LIMITS[i],
            _ => (0, 100),
        }
    }
    fn value(self, d: &Dsp, lane: usize) -> i16 {
        match self {
            Global(i) => d.fx.values[i],
            Send(f) => (f.get(d.lane_snapshot(lane).unwrap()) / 10) as i16,
            Times => 0,
        }
    }
    fn mode(self) -> bool {
        matches!(self, Global(0 | 9))
    }
}
struct Layout {
    pitch: usize,
    top: usize,
    step: usize,
    height: usize,
}
impl Layout {
    fn new(c: &WorkstationConsole) -> Self {
        let step = (c.rows - 10) / 10;
        let top = if c.rows < 26 { 5 } else { 6 };
        Self {
            pitch: c.cols / 2,
            top,
            step,
            height: (c.rows - top - 3) / 2,
        }
    }
    fn card(&self, n: usize) -> (usize, usize) {
        (1 + (n % 2) * self.pitch, self.top + n / 2 * self.height)
    }
    fn row(&self, i: usize) -> usize {
        self.card(i / 4).1 + if self.step == 1 { 1 } else { 2 } + i % 4 * self.step
    }
    fn track(&self, i: usize) -> (usize, usize) {
        (self.card(i / 4).0 + 12, self.pitch - 23)
    }
}

impl Editor {
    fn fx_change(&mut self, d: &mut Dsp, next: Settings) {
        let old = d.fx;
        if old == next {
            return;
        }
        d.set_fx(next);
        if self.desk.drag != Some(true) {
            self.remember(d, (self.pat, self.lane, self.row), Value::Fx(old));
            if self.desk.drag.is_some() {
                self.desk.drag = Some(true);
            }
        }
    }
    fn fx_value(&mut self, d: &mut Dsp, v: i16) {
        match ROWS[self.desk.param].1 {
            Global(i) => {
                let mut next = d.fx;
                next.values[i] = v;
                self.fx_change(d, next);
            }
            Send(f) => {
                self.desk.field = f;
                self.mix_change(d, i32::from(v) * 10);
            }
            Times => {}
        }
    }
    pub(super) fn fx_key(&mut self, key: ConsoleKey, d: &mut Dsp) {
        let field = ROWS[self.desk.param].1;
        match key {
            Tab => {
                self.desk.param = (self.desk.param + 1) % 16;
                if self.desk.param == 3 {
                    self.desk.param = 4;
                }
            }
            Char(b'b' | b'B') => {
                let mut next = d.fx;
                next.enabled ^= 1 << (self.desk.param / 4);
                self.fx_change(d, next);
            }
            _ => {
                let (lo, hi) = field.range();
                let delta = if matches!(key, Up | Char(b'=')) {
                    1
                } else {
                    -1
                };
                self.fx_value(d, (field.value(d, self.lane) + delta).clamp(lo, hi));
            }
        }
    }
    pub(super) fn fx_pointer(
        &mut self,
        c: &WorkstationConsole,
        d: &mut Dsp,
        x: usize,
        y: usize,
        press: bool,
        left: bool,
    ) {
        let l = Layout::new(c);
        if press {
            if y == 4 && left {
                self.lane = (x / (c.cols / 8)).min(7);
                return;
            }
            let card = x / l.pitch + 2 * usize::from(y >= l.top + l.height);
            if x >= 2 * l.pitch {
                return;
            }
            let (start, top) = l.card(card);
            if y == top && left && x >= start + l.pitch - 10 {
                self.desk.param = 4 * card;
                self.fx_key(Char(b'b'), d);
                return;
            }
            let Some(i) = (card * 4..card * 4 + 4).find(|&i| y == l.row(i)) else {
                return;
            };
            let field = ROWS[i].1;
            if matches!(field, Times) {
                return;
            }
            self.desk.param = i;
            if !left {
                self.fx_value(
                    d,
                    match field {
                        Global(k) => Settings::default().values[k],
                        _ => 0,
                    },
                );
                return;
            }
            if field.mode() {
                self.fx_value(d, (field.value(d, self.lane) + 1) % (field.range().1 + 1));
                return;
            }
            let (a, w) = l.track(i);
            if !(a..a + w).contains(&x) {
                return;
            }
            self.desk.drag = Some(false);
        }
        if !left {
            self.desk.drag = None;
            return;
        }
        if let (Some(_), Some((px, _))) = (self.desk.drag, c.pointer) {
            let (a, w) = l.track(self.desk.param);
            let len = (w - 1) * 8;
            let offset = px.saturating_sub(a * 8 + 4).min(len);
            let (lo, hi) = ROWS[self.desk.param].1.range();
            self.fx_value(
                d,
                lo + ((offset * (hi - lo) as usize + len / 2) / len) as i16,
            );
        }
    }

    pub(super) fn draw_fx(&self, c: &mut WorkstationConsole, d: &Dsp) {
        let (w, h) = (c.cols, c.rows);
        let l = Layout::new(c);
        let mut line = StackStr::<120>::new();
        macro_rules! label {($y:expr,$x:expr,$len:expr,$fg:expr,$bg:expr,$($arg:tt)*)=>{{
 line.clear();let _=write!(line,$($arg)*);c.put_str($y,$x,$len,line.as_str(),$fg,$bg);
 }}}
        for lane in 0..8 {
            let s = d.lane_snapshot(lane).unwrap();
            let pitch = w / 8;
            let x = lane * pitch;
            let bg = if lane == self.lane { SELECT } else { SIDE };
            c.put_span_bg(4, x, pitch - 1, bg);
            label!(
                4,
                x + 1,
                pitch - 2,
                if s.audible { WHITE } else { FAINT },
                bg,
                "{} {}",
                lane,
                MACHINE_SPECS[s.machine_id].badge
            );
        }
        for (card, title) in [
            "01   Delay",
            "02   Space / Spoon Bender",
            "03   Master EQ",
            "04   Master Drive",
        ]
        .iter()
        .enumerate()
        {
            let (x, y) = l.card(card);
            let on = d.fx.on(card);
            for j in 1..l.height - 1 {
                c.put_span_bg(y + j, x, l.pitch - 2, SIDE);
            }
            c.put_span_bg(y, x, l.pitch - 2, BAR);
            c.put_str(
                y,
                x + 1,
                l.pitch - 11,
                title,
                if on { WHITE } else { DIM },
                BAR,
            );
            c.put_str(
                y,
                x + l.pitch - 10,
                8,
                if on { "   ON   " } else { " BYPASS " },
                BLACK,
                if on { SAGE } else { DIM },
            );
            for i in card * 4..card * 4 + 4 {
                let (label, field) = ROWS[i];
                let row = l.row(i);
                let (a, n) = l.track(i);
                let hot = self.desk.param == i;
                let v = field.value(d, self.lane);
                let ink = if hot {
                    SAND
                } else if !on {
                    FAINT
                } else {
                    ICE
                };
                c.put_str(row, x + 1, 10, label, if hot { SAND } else { DIM }, SIDE);
                if matches!(field, Times) {
                    c.put_str(
                        row,
                        a,
                        n + 8,
                        if d.fx.values[0] == 0 {
                            "17 / 21 ms"
                        } else {
                            "125 / 167 ms"
                        },
                        DIM,
                        SIDE,
                    );
                    continue;
                }
                if field.mode() {
                    let name = if card == 0 {
                        ["Slapback", "Ping-Pong"][v as usize]
                    } else {
                        ["Tape", "Tube", "Diode", "Fold", "Crush"][v as usize]
                    };
                    c.put_span_bg(row, a, n + 8, BAR);
                    label!(row, a + 1, n + 7, ink, BAR, ">  {}", name);
                    continue;
                }
                let (lo, hi) = field.range();
                let scale = |val: i16| {
                    ((val - lo) as usize * (n - 1) + (hi - lo) as usize / 2) / (hi - lo) as usize
                };
                let pos = scale(v);
                let zero = scale(0);
                c.put_span_bg(row, a, n, BLACK);
                c.put_span_bg(row, a + pos.min(zero), pos.abs_diff(zero), SELECT);
                c.put_span_bg(row, a + pos, 1, ink);
                match field {
                    Global(2) => label!(row, a + n + 1, 7, ink, SIDE, "{:+4} Hz", v),
                    Global(5..=8 | 10) => label!(row, a + n + 1, 7, ink, SIDE, "{:+4} dB", v),
                    _ => label!(row, a + n + 1, 7, ink, SIDE, "{:4} %", v),
                }
            }
        }
        c.fill_row_bg(h - 2, BLACK);
        if self.msg.is_empty() {
            label!(
                h - 2,
                1,
                w - 1,
                ICE,
                BLACK,
                "Lane {}   {}    /    {}    /    {}",
                self.lane,
                MACHINE_SPECS[d.lane_snapshot(self.lane).unwrap().machine_id].name,
                ["Delay", "Space", "Master EQ", "Master Drive"][self.desk.param / 4],
                ROWS[self.desk.param].0
            );
        } else {
            c.put_str(h - 2, 1, w - 1, self.msg, SAND, BLACK);
        }
        c.put_str(
            h - 3,
            1,
            w - 1,
            "Drag sliders    Click mode to cycle    Right-click to reset    ON toggles bypass",
            DIM,
            BASE,
        );
        c.put_str(
            h - 1,
            1,
            w - 1,
            "0-7 Lane   Tab Select   Up/Down Adjust   B Bypass   Esc Mixer",
            DIM,
            BASE,
        );
    }
}
