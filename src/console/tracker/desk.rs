// SPDX-License-Identifier: BSD-3-Clause
//! Live mixer. Drawing and pointer input share the same strip geometry.
use super::*;
use crate::router::{LaneSnapshot, LEVEL_MAX_MILLIS, PAN_MAX_MILLIS, SEND_MAX_MILLIS};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) enum Control {
    #[default]
    Level,
    Pan,
    Delay,
    Space,
}

impl Control {
    fn range(self) -> (i32, i32) {
        match self {
            Self::Level => (0, LEVEL_MAX_MILLIS),
            Self::Pan => (-PAN_MAX_MILLIS, PAN_MAX_MILLIS),
            _ => (0, SEND_MAX_MILLIS),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Level => "Level",
            Self::Pan => "Pan",
            Self::Delay => "Delay",
            Self::Space => "Space FX",
        }
    }
    pub(super) fn get(self, s: LaneSnapshot) -> i32 {
        match self {
            Self::Level => s.level_millis,
            Self::Pan => s.pan_millis,
            Self::Delay => s.delay_send_millis,
            Self::Space => s.fx_send_millis,
        }
    }
    pub(super) fn set(self, d: &mut Dsp, lane: usize, value: i32) -> bool {
        match self {
            Self::Level => d.set_lane_level_millis(lane, value),
            Self::Pan => d.set_lane_pan_millis(lane, value),
            Self::Delay => d.set_lane_delay_send_millis(lane, value),
            Self::Space => d.set_lane_fx_send_millis(lane, value),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Desk {
    pub open: bool,
    pub rack: bool,
    pub param: usize,
    pub field: Control,
    // Some(false) while pressed until the first effective change creates an undo entry.
    pub drag: Option<bool>,
}

pub(super) fn button(c: &WorkstationConsole) -> (usize, usize) {
    if c.cols >= 90 && c.rows > 22 {
        (81, 22)
    } else {
        (15, 0)
    }
}

struct Layout {
    left: usize,
    pitch: usize,
    width: usize,
    header: usize,
    sliders: [(Control, usize); 3],
    top: usize,
    bottom: usize,
    mute: usize,
}
impl Layout {
    fn new(c: &WorkstationConsole) -> Self {
        let pitch = c.cols / 8;
        let tall = c.rows >= 31;
        let mute = c.rows.saturating_sub(if tall { 6 } else { 4 });
        Self {
            left: (c.cols % 8) / 2,
            pitch,
            width: pitch.saturating_sub(1),
            header: if tall { 4 } else { 3 },
            sliders: if tall {
                [(Control::Pan, 6), (Control::Delay, 9), (Control::Space, 12)]
            } else {
                [(Control::Pan, 5), (Control::Delay, 7), (Control::Space, 9)]
            },
            top: if tall { 15 } else { 11 },
            bottom: mute.saturating_sub(1),
            mute,
        }
    }
    fn start(&self, lane: usize) -> usize {
        self.left + lane * self.pitch
    }
    fn value(&self, lane: usize, field: Control, px: usize, py: usize) -> i32 {
        let (offset, extent) = if field == Control::Level {
            (
                (self.bottom * 12 + 6).saturating_sub(py),
                (self.bottom - self.top) * 12,
            )
        } else {
            (
                px.saturating_sub(self.start(lane) * 8 + 4),
                (self.width - 1) * 8,
            )
        };
        let (min, max) = field.range();
        let mut v = min
            + 10 * ((offset.min(extent) * (max - min) as usize / 10 + extent / 2) / extent) as i32;
        if field == Control::Pan && v.abs() <= 30 {
            v = 0;
        }
        v
    }
}

impl Editor {
    pub(super) fn show_desk(&mut self, c: &mut WorkstationConsole) {
        self.cancel_drag();
        self.confirm = None;
        self.anchor = None;
        self.follow = false;
        self.msg = "";
        self.desk.rack = false;
        self.desk.open = true;
        c.ui_dirty = true;
    }

    pub(super) fn mix_change(&mut self, d: &mut Dsp, value: i32) {
        let field = self.desk.field;
        let old = field.get(d.lane_snapshot(self.lane).unwrap());
        if value == old || !field.set(d, self.lane, value) {
            return;
        }
        if self.desk.drag != Some(true) {
            self.remember(d, (self.pat, self.lane, self.row), Value::Mix(field, old));
            if self.desk.drag.is_some() {
                self.desk.drag = Some(true);
            }
        }
    }

    pub(super) fn desk_key(&mut self, key: ConsoleKey, d: &mut Dsp, c: &mut WorkstationConsole) {
        c.ui_dirty = true;
        self.msg = "";
        match key {
            Char(b'x' | b'X') => self.desk.rack = !self.desk.rack,
            Escape | F3 | Char(b'!') if self.desk.rack => self.desk.rack = false,
            Tab | Up | Down | Char(b'-' | b'=' | b'b' | b'B') if self.desk.rack => {
                self.fx_key(key, d)
            }
            Escape | F3 | Char(b'!') => {
                self.desk.open = false;
                self.focus_roll(d);
            }
            Char(b' ') => d.set_playing(!d.playing()),
            Char(b'a' | b'A' | b'f' | b'F') => {
                self.history_step(d, matches!(key, Char(b'f' | b'F')))
            }
            Left => self.lane = (self.lane + 7) % 8,
            Right => self.lane = (self.lane + 1) % 8,
            Char(n @ b'0'..=b'7') => self.lane = (n - b'0') as usize,
            F7 | Char(b'm' | b'M') => {
                let old = d.lane_snapshot(self.lane).unwrap().audible;
                d.set_lane_audible(self.lane, !old);
                self.remember(d, (self.pat, self.lane, self.row), Value::Audible(old));
            }
            Tab => {
                self.desk.field = match self.desk.field {
                    Control::Level => Control::Pan,
                    Control::Pan => Control::Delay,
                    Control::Delay => Control::Space,
                    Control::Space => Control::Level,
                }
            }
            Up | Down | Char(b'-' | b'=') => {
                let field = self.desk.field;
                let (min, max) = field.range();
                let v = field.get(d.lane_snapshot(self.lane).unwrap());
                self.mix_change(
                    d,
                    (v + if matches!(key, Up | Char(b'=')) {
                        10
                    } else {
                        -10
                    })
                    .clamp(min, max),
                );
            }
            _ => {}
        }
    }

    pub(super) fn desk_pointer(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        x: usize,
        y: usize,
        press: bool,
        left: bool,
    ) {
        c.ui_dirty = true;
        if c.cols < 64 || c.rows < 22 {
            self.desk.open = false;
            return;
        }
        let layout = Layout::new(c);
        if press {
            self.msg = "";
            if y == 1 && left {
                let key = match x {
                    1..=10 => Char(b' '),
                    12..=19 => Char(b'a'),
                    21..=28 => Char(b'f'),
                    39..=49 => Char(b'x'),
                    30..=37 => {
                        self.files.pending = Some(F2);
                        return;
                    }
                    _ if x >= c.cols - 11 => Escape,
                    _ => return,
                };
                self.desk_key(key, d, c);
                return;
            }
        }
        if self.desk.rack {
            self.fx_pointer(c, d, x, y, press, left);
            return;
        }
        if press {
            let Some(offset) = x.checked_sub(layout.left) else {
                return;
            };
            let lane = offset / layout.pitch;
            if lane >= 8
                || offset % layout.pitch >= layout.width
                || !(layout.header..=layout.mute).contains(&y)
            {
                return;
            }
            self.lane = lane;
            if y == layout.mute {
                if left {
                    self.desk_key(F7, d, c);
                }
                return;
            }
            let field = if (layout.top..=layout.bottom).contains(&y) {
                Control::Level
            } else if let Some(&(field, _)) = layout.sliders.iter().find(|(_, row)| *row == y) {
                field
            } else {
                if y == layout.top - 1 || y == layout.header {
                    self.desk.field = Control::Level;
                }
                for (field, row) in layout.sliders {
                    if y + 1 == row {
                        self.desk.field = field;
                    }
                }
                return;
            };
            self.desk.field = field;
            if !left {
                self.mix_change(d, if field == Control::Level { 1000 } else { 0 });
                return;
            }
            self.desk.drag = Some(false);
        }
        if !left {
            self.desk.drag = None;
            return;
        }
        if let (Some(_), Some((px, py))) = (self.desk.drag, c.pointer) {
            self.mix_change(d, layout.value(self.lane, self.desk.field, px, py));
        }
    }

    pub(super) fn draw_desk(&self, c: &mut WorkstationConsole, d: &Dsp) {
        let (w, h) = (c.cols, c.rows);
        for row in 0..h {
            c.fill_row_bg(row, BASE);
        }
        if w < 64 || h < 22 {
            c.put_str(0, 0, w, "Mixer needs 64 x 22. Esc closes.", WHITE, BASE);
            return;
        }
        let l = Layout::new(c);
        let mut line = StackStr::<120>::new();
        macro_rules! label {($y:expr,$x:expr,$len:expr,$fg:expr,$bg:expr,$($arg:tt)*)=>{{
            line.clear();let _=write!(line,$($arg)*);c.put_str($y,$x,$len,line.as_str(),$fg,$bg);
        }}}
        c.fill_row_bg(0, BLACK);
        c.put_str(
            0,
            1,
            35,
            if self.desk.rack {
                "#!   LEVIATHAN    /    FX Rack"
            } else {
                "#!   LEVIATHAN    /    Mixer"
            },
            WHITE,
            BLACK,
        );
        let s = d.score_snapshot();
        label!(
            0,
            w - 25,
            25,
            DIM,
            BLACK,
            "PAT {:X}     BPM {}.{}",
            s.active_pattern,
            s.bpm_tenths / 10,
            s.bpm_tenths % 10
        );
        for (x, name) in [
            (
                1,
                if d.playing() {
                    "  PAUSE   "
                } else {
                    "   PLAY   "
                },
            ),
            (12, "  UNDO  "),
            (21, "  REDO  "),
            (30, "  SAVE  "),
            (
                39,
                if self.desk.rack {
                    "   MIXER   "
                } else {
                    "  FX RACK  "
                },
            ),
            (w - 11, "   BACK   "),
        ] {
            let live = x == 1 && d.playing();
            c.put_str(
                1,
                x,
                name.len(),
                name,
                if live { BLACK } else { WHITE },
                if live { SAGE } else { BAR },
            );
        }
        self.draw_meters(c, d, 2);
        if self.desk.rack {
            self.draw_fx(c, d);
            return;
        }
        for lane in 0..8 {
            let strip = d.lane_snapshot(lane).unwrap();
            let selected = lane == self.lane;
            let x = l.start(lane);
            let n = l.width;
            let bg = if selected { SIDE } else { BASE };
            let title = if selected { SELECT } else { BAR };
            for row in l.header..l.mute {
                c.put_span_bg(row, x, n, bg);
            }
            c.put_span_bg(l.header, x, n, title);
            label!(
                l.header,
                x,
                n,
                WHITE,
                title,
                "{} {:.8}",
                lane,
                MACHINE_SPECS[strip.machine_id].badge
            );
            for (field, y) in l.sliders {
                let pan = field == Control::Pan;
                let v = field.get(strip);
                let hot = selected && field == self.desk.field;
                let ink = if hot { SAND } else { DIM };
                let caption = if n >= 12 {
                    field.name()
                } else {
                    match field {
                        Control::Pan => "P",
                        Control::Delay => "D",
                        _ => "FX",
                    }
                };
                c.put_str(y - 1, x, n - 4, caption, ink, bg);
                if pan && v == 0 {
                    c.put_str(y - 1, x + n - 4, 4, " CTR", ink, bg);
                } else if pan {
                    label!(
                        y - 1,
                        x + n - 4,
                        4,
                        ink,
                        bg,
                        "{}{:3}",
                        if v < 0 { "L" } else { "R" },
                        v.abs() / 10
                    );
                } else {
                    label!(y - 1, x + n - 4, 4, ink, bg, "{:3}%", v / 10);
                }
                let (min, max) = field.range();
                let pos = ((v - min) * (n as i32 - 1) + (max - min) / 2) / (max - min);
                let pos = pos as usize;
                let zero = if pan { n / 2 } else { 0 };
                c.put_span_bg(y, x, n, BLACK);
                c.put_span_bg(y, x + pos.min(zero), pos.abs_diff(zero), SELECT);
                c.put_span_bg(y, x + pos, 1, if hot { SAND } else { ICE });
            }
            let gain = strip.level_millis;
            let hot = selected && self.desk.field == Control::Level;
            let ink = if hot { SAND } else { WHITE };
            c.put_str(
                l.top - 1,
                x,
                n - 4,
                if n >= 10 { "Level" } else { "G" },
                ink,
                bg,
            );
            label!(l.top - 1, x + n - 4, 4, ink, bg, "{:3}%", gain / 10);
            let center = x + n / 2;
            let range = l.bottom - l.top;
            let max_gain = LEVEL_MAX_MILLIS as usize;
            let handle = l.bottom - (range * gain as usize + max_gain / 2) / max_gain;
            let unity = l.bottom - (range * 1000 + max_gain / 2) / max_gain;
            for row in l.top..=l.bottom {
                c.put_span_bg(
                    row,
                    center,
                    1,
                    if row > handle && strip.audible {
                        SELECT
                    } else {
                        BLACK
                    },
                );
                if row == unity || row == l.bottom || row == l.top {
                    for tick in [center - 2, center + 2] {
                        c.put_str(
                            row,
                            tick,
                            1,
                            "-",
                            if row == unity { SAGE } else { FAINT },
                            bg,
                        );
                    }
                }
            }
            c.put_span_bg(
                handle,
                center - 1,
                3,
                if !strip.audible {
                    FAINT
                } else if hot {
                    SAND
                } else {
                    ICE
                },
            );
            let mute = if strip.audible { BAR } else { SAND };
            c.put_span_bg(l.mute, x, n, mute);
            let name = if strip.audible { "MUTE" } else { "MUTED" };
            c.put_str(
                l.mute,
                x + (n - name.len()) / 2,
                name.len(),
                name,
                if strip.audible { WHITE } else { BLACK },
                mute,
            );
        }
        c.fill_row_bg(h - 2, BLACK);
        let sel = d.lane_snapshot(self.lane).unwrap();
        if self.msg.is_empty() {
            label!(
                h - 2,
                1,
                w - 1,
                ICE,
                BLACK,
                "Lane {}   {}   /   {}  {}%   {}",
                self.lane,
                MACHINE_SPECS[sel.machine_id].name,
                self.desk.field.name(),
                self.desk.field.get(sel) / 10,
                if sel.audible { "" } else { "MUTED" }
            );
        } else {
            c.put_str(h - 2, 1, w - 1, self.msg, SAND, BLACK);
        }
        if h >= 31 {
            c.put_str(h-3,1,w-1,"Drag to mix    Right-click resets level to 100%, pan to center or a send to zero    M toggles mute",DIM,BASE);
        }
        c.put_str(
            h - 1,
            1,
            w - 1,
            "0-7 Lane   Tab Control   Up/Down 1%   Space Play   Esc Back",
            DIM,
            BASE,
        );
    }
}
