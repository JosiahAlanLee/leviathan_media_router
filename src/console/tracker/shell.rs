// SPDX-License-Identifier: BSD-3-Clause
//! The shell shares the editor cursor, transport, and existing modal handlers.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum TabId {
    Session,
    Tracker,
    Roll,
    Synth,
    Mixer,
    Fx,
    Visuals,
    Files,
    System,
}
use TabId::*;
const TABS: [(TabId, &str); 9] = [
    (Session, " SESSION "),
    (Tracker, " TRACKER "),
    (Roll, " ROLL "),
    (Synth, " SYNTH "),
    (Mixer, " MIXER "),
    (Fx, " FX "),
    (Visuals, " VISUALS "),
    (Files, " FILES "),
    (System, " SYSTEM "),
];
#[derive(Debug, Default)]
pub(super) struct Shell {
    page: Option<TabId>,
    focus: Option<usize>,
}
impl Shell {
    pub(super) fn dashboard(&self) -> bool {
        self.page.is_some()
    }
    fn tabs(c: &WorkstationConsole) -> impl Iterator<Item = (usize, TabId, usize, &'static str)> {
        let mut x = if c.cols >= 106 { 14 } else { 3 };
        TABS.iter().enumerate().map(move |(i, &(id, text))| {
            let start = x;
            x += text.len();
            (i, id, start, text)
        })
    }
}
impl Editor {
    fn current_tab(&self) -> TabId {
        if let Some(page) = self.shell.page {
            return page;
        }
        if self.visual.open {
            Visuals
        } else if self.desk.open {
            if self.desk.rack {
                Fx
            } else {
                Mixer
            }
        } else if self.picker.is_some() {
            Synth
        } else if self.files.open {
            Files
        } else if self.roll.is_some() {
            Roll
        } else {
            Tracker
        }
    }
    fn nav_enabled(&self, c: &WorkstationConsole) -> bool {
        c.cols >= 96
            && c.rows >= 25
            && self.open
            && self.tempo.is_none()
            && self.order.is_none()
            && !self.rec.active()
    }
    fn previewing(&self) -> bool {
        self.picker.is_some_and(|p| p.edited.is_some())
    }
    fn available_tab(&self, id: TabId, c: &WorkstationConsole, d: &Dsp) -> bool {
        match id {
            Visuals => self.visual_ready(c),
            Files => !d.playing() && !d.midi_monitor(),
            _ => true,
        }
    }
    fn navigate(&mut self, id: TabId, c: &mut WorkstationConsole, d: &mut Dsp) {
        self.shell.focus = None;
        c.ui_dirty = true;
        if id == self.current_tab() || self.previewing() || !self.available_tab(id, c, d) {
            return;
        }
        self.cancel_drag();
        self.confirm = None;
        self.anchor = None;
        self.msg = "";
        if self.visual.open {
            self.close_visual(c);
        }
        self.desk.open = false;
        self.desk.rack = false;
        self.files.open = false;
        self.files.confirm = false;
        self.files.pending = None;
        self.picker = None;
        self.shell.page = None;
        match id {
            Session | System => {
                self.shell.page = Some(id);
                self.follow = false;
            }
            Tracker | Roll => {
                if self.roll.is_some() != (id == Roll) {
                    self.roll_key(Char(b'8'), d);
                }
                self.focus_roll(d);
            }
            Mixer | Fx => {
                self.show_desk(c);
                self.desk.rack = id == Fx;
            }
            Synth => self.open_instruments(c, d, self.lane),
            Visuals => self.open_visual(c),
            // Use the usual deferred disk handler with its quiet-audio guard.
            Files => self.files.pending = Some(Char(b'`')),
        }
    }
    fn session_action(&mut self, key: ConsoleKey, d: &mut Dsp, c: &mut WorkstationConsole) {
        match key {
            Left => self.pat = (self.pat + 15) % 16,
            Right => self.pat = (self.pat + 1) % 16,
            Up => self.pat = (self.pat + 12) % 16,
            Down => self.pat = (self.pat + 4) % 16,
            F5 => {
                d.select_pattern(self.pat, PatternLaunchMode::Immediate);
                d.set_playing(true);
            }
            F6 => d.play_once(),
            Enter => self.navigate(Tracker, c, d),
            _ => return,
        }
        self.focus_roll(d);
    }
    pub(super) fn shell_key(
        &mut self,
        key: ConsoleKey,
        d: &mut Dsp,
        c: &mut WorkstationConsole,
    ) -> bool {
        if !self.nav_enabled(c) {
            return false;
        }
        if key == F3 {
            self.shell.focus = None;
            self.shell.page = None;
            return false;
        }
        if let Some(i) = self.shell.focus {
            c.ui_dirty = true;
            match key {
                Left => self.shell.focus = Some((i + TABS.len() - 1) % TABS.len()),
                Right | Tab => self.shell.focus = Some((i + 1) % TABS.len()),
                Enter => self.navigate(TABS[i].0, c, d),
                Escape | Char(b':') => self.shell.focus = None,
                _ => {}
            }
            return true;
        }
        if key == Char(b':') && !self.previewing() {
            self.shell.focus = TABS.iter().position(|t| t.0 == self.current_tab());
            self.confirm = None;
            self.files.confirm = false;
            c.ui_dirty = true;
            return true;
        }
        let Some(page) = self.shell.page else {
            return false;
        };
        c.ui_dirty = true;
        match key {
            Escape => {
                self.shell.page = None;
                self.focus_roll(d);
            }
            Char(b' ') => d.set_playing(!d.playing()),
            _ if page == Session => self.session_action(key, d, c),
            _ => {}
        }
        true
    }
    pub(super) fn shell_pointer(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        x: usize,
        y: usize,
        press: bool,
        left: bool,
    ) -> bool {
        if !self.nav_enabled(c) {
            return false;
        }
        if press {
            self.shell.focus = None;
            c.ui_dirty = true;
        }
        if press && y == 0 {
            if !left {
                return true;
            }
            if x >= c.cols - 7 && matches!(self.current_tab(), Files | Synth) {
                return false;
            }
            for (_, id, start, text) in Shell::tabs(c) {
                if (start..start + text.len()).contains(&x) {
                    self.navigate(id, c, d);
                    return true;
                }
            }
            if (c.cols - 26..c.cols - 19).contains(&x) && !self.files.open && !self.previewing() {
                d.set_playing(!d.playing());
            }
            return true;
        }
        if let Some(page) = self.shell.page {
            if press && left && page == Session {
                let pitch = (c.cols - 4) / 4;
                if c.rows >= 38 && (28..36).contains(&y) && (18..82).contains(&x) {
                    self.lane = y - 28;
                    self.row = (x - 18) / 4;
                    self.navigate(Roll, c, d);
                } else if (5..21).contains(&y)
                    && (y - 5) % 4 < 3
                    && x >= 2
                    && x < 2 + pitch * 4
                    && (x - 2) % pitch < pitch - 1
                {
                    self.pat = (y - 5) / 4 * 4 + (x - 2) / pitch;
                    self.focus_roll(d);
                } else if y == 2 {
                    match x {
                        2..=15 => self.session_action(F5, d, c),
                        18..=31 => self.session_action(F6, d, c),
                        34..=47 => self.session_action(Enter, d, c),
                        _ => {}
                    }
                }
            }
            return true;
        }
        false
    }
    pub(super) fn draw_shell(&self, c: &mut WorkstationConsole, d: &Dsp, t: AudioTiming) {
        if !self.nav_enabled(c) {
            return;
        }
        let tab = self.current_tab();
        let w = c.cols;
        c.fill_row_bg(0, BLACK);
        c.put_str(
            0,
            1,
            if w >= 106 { 12 } else { 2 },
            "#! LEVIATHAN",
            ICE,
            BLACK,
        );
        for (i, id, x, label) in Shell::tabs(c) {
            let (fg, bg) = if self.shell.focus == Some(i) {
                (BLACK, SAND)
            } else if id == tab {
                (BLACK, ICE)
            } else if self.previewing() || !self.available_tab(id, c, d) {
                (FAINT, BLACK)
            } else {
                (WHITE, SIDE)
            };
            c.put_str(0, x, label.len(), label, fg, bg);
        }
        let mut line = StackStr::<128>::new();
        let s = d.score_snapshot();
        let (_, row) = d.player.cursor_position(&d.patterns[..]);
        if tab == Files || tab == Synth {
            c.put_str(0, w - 7, 7, "   x   ", WHITE, BAR);
        }
        if self.previewing() {
            c.put_str(0, w - 26, 19, " Apply / Esc undo ", SAND, BLACK);
        } else {
            if tab != Files {
                c.put_str(
                    0,
                    w - 26,
                    7,
                    if s.playing { " PAUSE " } else { " PLAY  " },
                    BLACK,
                    if s.playing { SAGE } else { ICE },
                );
            }
            let _ = write!(line, "BPM {}.{:01}", s.bpm_tenths / 10, s.bpm_tenths % 10);
            c.put_str(0, w - 17, 10, line.as_str(), WHITE, BLACK);
            if tab != Files && tab != Synth {
                line.clear();
                let _ = write!(line, "{:X}:{:02}", s.active_pattern, row);
                c.put_str(0, w - 5, 5, line.as_str(), SAND, BLACK);
            }
        }
        if !self.browsing() && c.rows >= 30 {
            let y = c.rows - 1;
            c.fill_row_bg(y, BLACK);
            line.clear();
            let _ = write!(
                line,
                "EDIT {:X}   LANE {}   ORDER {:02}/{:02}    MIDI {}    XR {}   LATE {}",
                self.pat,
                self.lane,
                s.chain_entry.map_or(0, |i| i + 1),
                s.chain_len,
                if self.midi_present { "ON" } else { "--" },
                t.xruns.unwrap_or(0),
                t.deadline_misses.unwrap_or(0)
            );
            c.put_str(y, 1, w - 34, line.as_str(), DIM, BLACK);
            c.put_str(
                y,
                w - 33,
                33,
                if self.shell.focus.is_some() {
                    "Arrows select   Enter   Esc"
                } else {
                    " : Navigate     Space Transport"
                },
                ICE,
                BLACK,
            );
        }
    }
    // Keep the map aligned with the hit area in shell_pointer. Selecting a
    // cell only moves the roll cursor, even if the selected step is empty.
    fn draw_lane_map(&self, c: &mut WorkstationConsole, d: &Dsp) {
        let mut line = StackStr::<96>::new();
        let _ = write!(
            line,
            "PATTERN {:X}    /    Click a lane and step to open the piano roll",
            self.pat
        );
        c.put_str(26, 2, 90, line.as_str(), ICE, BASE);
        let (_, play) = d.player.cursor_position(&d.patterns[..]);
        let running = d.playing() && d.active_pattern() == self.pat;
        for step in 0..16 {
            line.clear();
            let _ = write!(line, "{:02}", step);
            c.put_str(
                27,
                18 + step * 4,
                2,
                line.as_str(),
                if running && play == step { SAGE } else { DIM },
                BASE,
            );
        }
        for (lane, notes) in d.patterns[self.pat].lanes.iter().enumerate() {
            let y = 28 + lane;
            let audible = d.audible_mask() & (1 << lane) != 0;
            line.clear();
            let _ = write!(
                line,
                "{}  {:.8}",
                lane,
                MACHINE_SPECS[d.lane_patch(lane).machine as usize].badge
            );
            c.put_str(
                y,
                2,
                14,
                line.as_str(),
                if audible { WHITE } else { DIM },
                BASE,
            );
            for (step, note) in notes[..16].iter().enumerate() {
                let color = if !audible {
                    FAINT
                } else if note.lock.mask != 0 {
                    SAND
                } else {
                    ICE
                };
                let bg = if note.active {
                    color
                } else if running && play == step {
                    SELECT
                } else if step % 4 == 0 {
                    BAR
                } else {
                    SIDE
                };
                c.put_span_bg(y, 18 + step * 4, 3, bg);
            }
            if !audible {
                c.put_str(y, 84, 5, "MUTED", DIM, BASE);
            }
        }
        c.put_str(
            36,
            2,
            90,
            "Blue   note      Sand   note lock      Gray   muted lane",
            DIM,
            BASE,
        );
    }

    pub(super) fn draw_dashboard(&self, c: &mut WorkstationConsole, d: &Dsp, t: AudioTiming) {
        for y in 0..c.rows {
            c.fill_row_bg(y, BASE);
        }
        let mut line = StackStr::<128>::new();
        macro_rules! label {
            ($y:expr,$x:expr,$fg:expr,$bg:expr,$($arg:tt)*) => {{
                line.clear();
                let _ = write!(line,$($arg)*);
                c.put_str($y,$x,128,line.as_str(),$fg,$bg);
            }}
        }
        if self.shell.page == Some(Session) {
            c.put_str(2, 2, 14, "  F5   LOOP   ", BLACK, SAGE);
            c.put_str(2, 18, 14, "  F6   SONG   ", WHITE, BAR);
            c.put_str(2, 34, 14, " ENTER   EDIT ", WHITE, BAR);
            label!(
                2,
                51,
                SAND,
                BASE,
                "SELECTED {:X}    /    Arrows or click to select",
                self.pat
            );
            let pitch = (c.cols - 4) / 4;
            for (i, p) in d.patterns.iter().enumerate() {
                let x = 2 + (i % 4) * pitch;
                let y = 5 + (i / 4) * 4;
                let live = d.playing() && d.active_pattern() == i;
                let bg = if self.pat == i { SELECT } else { SIDE };
                for r in y..y + 3 {
                    c.put_span_bg(r, x, pitch - 1, bg);
                }
                let count = p
                    .lanes
                    .iter()
                    .flat_map(|l| &l[..16])
                    .filter(|n| n.active)
                    .count();
                label!(
                    y,
                    x + 1,
                    if live { SAGE } else { WHITE },
                    bg,
                    "{:X}   {:3} notes  {}",
                    i,
                    count,
                    if live { "RUN" } else { "" }
                );
                for j in 0..16 {
                    let n = p.lanes.iter().filter(|l| l[j].active).count();
                    let color = match n {
                        0 => {
                            if j % 4 == 0 {
                                FAINT
                            } else {
                                BLACK
                            }
                        }
                        1 => ICE,
                        2 => SAGE,
                        _ => SAND,
                    };
                    c.put_span_bg(y + 2, x + 1 + j, 1, color);
                }
                if d.curves[i].active() {
                    c.put_str(y + 2, x + 18, 1, "*", SAND, bg);
                }
            }
            if c.rows >= 38 {
                self.draw_lane_map(c, d);
            }
            c.put_str(21,2,c.cols-3,"16 steps per pattern     * Automation     F5 starts immediately     F6 plays the order once",DIM,BASE);
        } else {
            c.fill_row_bg(2, BAR);
            c.put_str(2, 2, 64, "#!   SYSTEM    /    Live diagnostics", ICE, BAR);
            let frames = self.visual_frames();
            let (undo, redo) = self.history.counts();
            let profile = if cfg!(feature = "workstation-release") {
                "workstation-release"
            } else {
                "development"
            };
            let rows = [("RUNTIME", "AUDIO"), ("PROJECT", "VISUALS")];
            for (i, (a, b)) in rows.iter().enumerate() {
                let y = 4 + i * 8;
                for (x, title) in [(2, *a), (c.cols / 2, *b)] {
                    for r in y..y + 7 {
                        c.put_span_bg(r, x, c.cols / 2 - 3, SIDE);
                    }
                    c.put_str(y + 1, x + 2, 24, title, SAND, SIDE);
                }
            }
            let x = c.cols / 2 + 2;
            label!(7, 4, WHITE, SIDE, "Profile     {}", profile);
            label!(
                8,
                4,
                WHITE,
                SIDE,
                "Console     {} x {} cells",
                c.cols,
                c.rows
            );
            label!(
                9,
                4,
                WHITE,
                SIDE,
                "USB MIDI    {}",
                if self.midi_present {
                    "Connected"
                } else {
                    "Unavailable"
                }
            );
            label!(
                7,
                x,
                WHITE,
                SIDE,
                "48 kHz stereo    {} frames / block",
                crate::hda::HDA_QUANTUM_FRAMES
            );
            label!(
                8,
                x,
                WHITE,
                SIDE,
                "Callbacks   {}",
                t.callbacks.unwrap_or(0)
            );
            label!(
                9,
                x,
                WHITE,
                SIDE,
                "XRuns {}    Missed deadlines {}",
                t.xruns.unwrap_or(0),
                t.deadline_misses.unwrap_or(0)
            );
            label!(15, 4, WHITE, SIDE, "Order length    {}", d.order().len());
            label!(16, 4, WHITE, SIDE, "Undo {}     Redo {}", undo, redo);
            label!(
                17,
                4,
                WHITE,
                SIDE,
                "Audible     {} / 8 lanes",
                d.audible_mask().count_ones()
            );
            label!(15, x, WHITE, SIDE, "Completed frames");
            label!(
                16,
                x,
                WHITE,
                SIDE,
                "Gyre {}    Scope {}",
                frames[0],
                frames[1]
            );
            label!(17, x, WHITE, SIDE, "FX Ribbon {}", frames[2]);
            c.put_str(
                21,
                2,
                c.cols - 3,
                "Read only     Esc returns to the editor     : focuses the navigation bar",
                DIM,
                BASE,
            );
        }
        if !self.msg.is_empty() {
            c.fill_row_bg(21, BASE);
            c.put_str(21, 2, c.cols - 3, self.msg, SAND, BASE);
        }
        self.draw_meters(c, d, 23);
    }
}
