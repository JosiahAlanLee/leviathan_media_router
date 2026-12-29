// SPDX-License-Identifier: BSD-3-Clause
//! Selection is silent. Parameter changes preview until Apply or Cancel.
mod controls;
use super::*;
use controls::Panel;
use leviathan_dsp::{LanePatch, MachineKind, MACHINE_COUNT};

const LEFT: usize = 16;
const FIRST: usize = 5;
const LAST: usize = MACHINE_COUNT - 1;
pub(super) const LABEL: &str = " INSTRUMENTS ";

pub(super) fn button(c: &WorkstationConsole) -> (usize, usize) {
    if c.cols >= 114 && c.rows > 22 {
        (101, 22)
    } else {
        (1, 0)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Picker {
    lane: usize,
    choice: usize,
    original: LanePatch,
    pub(super) edited: Option<LanePatch>,
    expanded: bool,
    pub(super) drag: Option<usize>,
}

struct Layout {
    rows: usize,
    width: usize,
    size: usize,
    start: usize,
}

impl Picker {
    fn new(d: &Dsp, lane: usize) -> Self {
        Self {
            lane,
            choice: d.lane_patch(lane).machine as usize,
            original: d.lane_patch(lane),
            edited: None,
            expanded: false,
            drag: None,
        }
    }

    fn layout(self, c: &WorkstationConsole) -> Layout {
        let cols = if c.cols >= 88 { 2 } else { 1 };
        let rows = c
            .rows
            .saturating_sub(FIRST + 6)
            .clamp(1, MACHINE_COUNT.div_ceil(2));
        let size = rows * cols;
        Layout {
            rows,
            width: c.cols.saturating_sub(LEFT) / cols,
            size,
            start: self.choice / size * size,
        }
    }

    fn click(&mut self, c: &WorkstationConsole, x: usize, y: usize) -> Option<ConsoleKey> {
        if c.cols < 54 || c.rows < 20 {
            return Some(Escape);
        }
        let right = c.cols.saturating_sub(x);
        if y == 0 && right <= 7 {
            return Some(Escape);
        }
        if y == 2 && right <= 14 && Panel::compact(c) {
            return Some(Tab);
        }
        if y + 4 == c.rows {
            if self.edited.is_some() && (1..=12).contains(&x) {
                return Some(Backspace);
            }
            return match x {
                1..=8 => Some(PageUp),
                10..=17 => Some(PageDown),
                _ if right <= 14 => Some(Enter),
                _ if (16..=27).contains(&right) => Some(Escape),
                _ => None,
            };
        }
        if self.edited.is_some() {
            return None;
        }
        let l = self.layout(c);
        if x < LEFT && (FIRST..FIRST + 8).contains(&y) {
            return Some(Char(b'0' + (y - FIRST) as u8));
        }
        if !self.expanded && x >= LEFT && (FIRST..FIRST + l.rows).contains(&y) {
            let offset = (x - LEFT) / l.width * l.rows + y - FIRST;
            if offset < l.size && l.start + offset < MACHINE_COUNT {
                self.choice = l.start + offset;
            }
        }
        None
    }

    pub(super) fn draw(self, c: &mut WorkstationConsole, d: &Dsp) {
        let (w, h) = (c.cols, c.rows);
        for y in 0..h {
            c.fill_row_bg(y, BASE);
        }
        if w < 54 || h < 20 {
            c.put_str(0, 0, w, "Display too small. Esc closes.", WHITE, BASE);
            return;
        }
        let l = self.layout(c);
        let active = self.original;
        let chosen = &MACHINE_SPECS[self.choice];
        let same = active.machine == chosen.kind;
        let mut line = StackStr::<128>::new();
        macro_rules! label {($y:expr,$x:expr,$limit:expr,$fg:expr,$bg:expr,$($a:tt)*)=>{{
            line.clear();let _=write!(line,$($a)*);c.put_str($y,$x,$limit,line.as_str(),$fg,$bg);
        }}}
        c.fill_row_bg(0, BLACK);
        label!(
            0,
            1,
            w - 8,
            WHITE,
            BLACK,
            "#!   LEVIATHAN    /    Instruments    {MACHINE_COUNT} machines"
        );
        c.put_str(0, w - 7, 7, "   x   ", WHITE, BAR);
        c.fill_row_bg(2, SIDE);
        label!(
            2,
            2,
            w - 4,
            WHITE,
            SIDE,
            "Lane {}  /  {}",
            self.lane,
            MACHINE_SPECS[active.machine as usize].name
        );
        if Panel::compact(c) {
            c.put_str(
                2,
                w - 14,
                14,
                if self.expanded {
                    "   Machines   "
                } else {
                    "   Controls   "
                },
                WHITE,
                SELECT,
            );
        } else {
            c.put_str(2, w - 26, 26, "Applies to all patterns", DIM, SIDE);
            c.put_str(
                2,
                w - 40,
                10,
                if d.playing() {
                    "  PLAYING "
                } else {
                    "  STOPPED "
                },
                if d.playing() { BLACK } else { DIM },
                if d.playing() { SAGE } else { BASE },
            );
        }
        c.fill_row_bg(4, BAR);
        c.put_str(4, 2, 12, "LANES", WHITE, BAR);
        for y in FIRST..h - 5 {
            c.put_span_bg(y, 0, LEFT, SIDE);
        }
        for lane in 0..8 {
            let machine = if lane == self.lane {
                active.machine
            } else {
                d.lane_patch(lane).machine
            };
            let spec = &MACHINE_SPECS[machine as usize];
            let bg = if lane == self.lane { SELECT } else { SIDE };
            c.put_span_bg(FIRST + lane, 0, LEFT, bg);
            label!(
                FIRST + lane,
                2,
                LEFT - 2,
                WHITE,
                bg,
                "{}  {}",
                lane,
                spec.badge
            );
        }
        if !self.expanded {
            for col in 0..l.size / l.rows {
                let x = LEFT + col * l.width;
                c.put_str(4, x + 2, l.width - 2, "ID    MACHINE", DIM, BAR);
                for row in 0..l.rows {
                    let i = l.start + col * l.rows + row;
                    let Some(spec) = MACHINE_SPECS.get(i) else {
                        break;
                    };
                    let bg = if i == self.choice {
                        SELECT
                    } else if row % 2 == 0 {
                        BASE
                    } else {
                        SIDE
                    };
                    let current = spec.kind == active.machine;
                    c.put_span_bg(FIRST + row, x, l.width - 1, bg);
                    label!(
                        FIRST + row,
                        x + 1,
                        l.width - 2,
                        if current && i != self.choice {
                            SAGE
                        } else {
                            WHITE
                        },
                        bg,
                        "{}{:02}   {}",
                        if current { "*" } else { " " },
                        i,
                        spec.name
                    );
                }
            }
        }
        if let Some(panel) = Panel::new(c, self.expanded) {
            let detail = panel.top;
            c.put_span_bg(detail, LEFT, w - LEFT, BAR);
            label!(
                detail,
                LEFT + 1,
                w - LEFT - 1,
                WHITE,
                BAR,
                "{}   /   {}",
                chosen.name,
                if self.edited.is_some() {
                    "Preview"
                } else if same {
                    "Current patch"
                } else {
                    "Factory settings"
                }
            );
            panel.draw(c, self);
            if !self.expanded {
                c.put_str(
                    detail + 7,
                    LEFT + 1,
                    w - LEFT - 1,
                    "Drag to set    - / +  1%    Right-click reset    Space play / pause",
                    DIM,
                    BASE,
                );
            }
        }
        c.fill_row_bg(h - 5, BLACK);
        label!(
            h - 5,
            1,
            w - 1,
            WHITE,
            BLACK,
            "{:02}   {}  /  page {} of {}",
            self.choice,
            chosen.name,
            l.start / l.size + 1,
            MACHINE_COUNT.div_ceil(l.size)
        );
        if self.edited.is_some() {
            c.put_str(h - 4, 1, 12, "   Revert   ", WHITE, BAR);
        } else if !self.expanded && l.size < MACHINE_COUNT {
            c.put_str(h - 4, 1, 8, " < Prev ", WHITE, BAR);
            c.put_str(h - 4, 10, 8, " Next > ", WHITE, BAR);
        }
        c.put_str(h - 4, w - 27, 12, "   Cancel   ", WHITE, BAR);
        c.put_str(
            h - 4,
            w - 14,
            14,
            if same && self.edited.is_none() {
                "     Done     "
            } else {
                "    Apply     "
            },
            WHITE,
            SELECT,
        );
        let warning = match chosen.kind {
            MachineKind::OtisKit => Some("No kit loaded. This instrument will be silent."),
            MachineKind::DroidGranular | MachineKind::DroidImprint => {
                Some("No external sample memory loaded.")
            }
            MachineKind::VarSampler => Some("External sample loading unavailable."),
            _ => None,
        };
        c.put_str(
            h - 2,
            1,
            w - 1,
            warning.unwrap_or(if self.edited.is_some() {
                "Apply or revert edits before changing lane or machine."
            } else if self.expanded {
                "Drag to set    - / +  1%    Right-click reset"
            } else {
                "All patterns share this lane. Notes and locks stay."
            }),
            if warning.is_some() { SAND } else { DIM },
            BASE,
        );
        c.fill_row_bg(h - 1, BLACK);
        c.put_str(h-1,1,w-1,"0-7 Lane   Arrows Select   Enter Apply   Esc Cancel    * Assigned    A Undo after applying",DIM,BLACK);
    }
}

impl Editor {
    pub(super) fn open_instruments(&mut self, c: &mut WorkstationConsole, d: &Dsp, lane: usize) {
        self.confirm = None;
        self.cancel_drag();
        self.picker = Some(Picker::new(d, lane));
        c.ui_dirty = true;
    }
    pub(super) fn instrument_pointer(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        press: bool,
        left: bool,
        x: usize,
        y: usize,
    ) {
        c.ui_dirty = true;
        let Some(p) = self.picker.as_mut() else {
            return;
        };
        if p.adjust(c, d, press, left, x, y) || !press || !left {
            return;
        }
        if let Some(key) = p.click(c, x, y) {
            self.instrument_key(c, d, key);
        }
    }
    pub(super) fn instrument_key(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        key: ConsoleKey,
    ) {
        let Some(mut p) = self.picker.take() else {
            return;
        };
        c.ui_dirty = true;
        let l = p.layout(c);
        match key {
            Escape | F3 | Char(b'?') => {
                p.revert(d);
                return;
            }
            Backspace => p.revert(d),
            Tab if Panel::compact(c) => p.expanded = !p.expanded,
            _ if p.edited.is_some() && !matches!(key, Enter | Char(b' ')) => {}
            _ if p.expanded && !matches!(key, Enter | Char(b' ' | b'0'..=b'7')) => {}
            Char(n @ b'0'..=b'7') => p = Picker::new(d, (n - b'0') as usize),
            Up => p.choice = p.choice.saturating_sub(1),
            Down => p.choice = (p.choice + 1).min(LAST),
            Left => p.choice = p.choice.saturating_sub(l.rows),
            Right => p.choice = (p.choice + l.rows).min(LAST),
            Home => p.choice = 0,
            End => p.choice = LAST,
            PageUp if l.start > 0 => p.choice = l.start - l.size,
            PageDown if l.start + l.size < MACHINE_COUNT => p.choice = l.start + l.size,
            Char(b' ') => d.set_playing(!d.playing()),
            Enter => {
                let old = p.original;
                let patch = p.patch();
                self.follow = false;
                self.anchor = None;
                self.lane = p.lane;
                if old != patch {
                    d.replace_lane_patch(p.lane, patch);
                    self.remember(d, (self.pat, p.lane, self.row), Value::Patch(old));
                    self.msg = "Patch applied across all patterns. A to undo.";
                }
                self.focus_roll(d);
                return;
            }
            _ => {}
        }
        self.picker = Some(p);
    }
}
