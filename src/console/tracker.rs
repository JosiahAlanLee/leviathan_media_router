// SPDX-License-Identifier: BSD-3-Clause
//! Keyboard tracker. Only edits the engine on the firmware's control turn.
mod automation;
mod block;
mod browser;
mod desk;
mod fx;
mod history;
mod instruments;
mod midi;
mod mixer;
mod mouse;
mod roll;
mod shell;
mod visuals;
use super::graphite::{BAR, BASE, BLACK, DIM, FAINT, ICE, SAGE, SAND, SELECT, SIDE, WHITE};
use super::*;
use crate::dsp_engine::{BareMetalDspEngine as Dsp, BOOT_PATTERN_COUNT};
use crate::router::{parse_bpm_tenths, PatternLaunchMode, MAX_BPM_TENTHS, MIN_BPM_TENTHS};
use alloc::vec::Vec;
use history::{History, PatternData, Value};
use leviathan_core::{AutomationRow, NoteCell, PlaybackRate, MAX_CHAIN_ENTRIES};
use leviathan_dsp::MACHINE_SPECS;
pub(super) use roll::glyph as roll_glyph;
use ConsoleKey::*;

const NOTES: &[u8] = b"zsxdcvgbhnjmq2w3er5t6y7u";
const NAMES: [&str; 12] = [
    "C-", "C#", "D-", "D#", "E-", "F-", "F#", "G-", "G#", "A-", "A#", "B-",
];
const FIELDS: [&str; 7] = [
    "Velocity", "Gate %", "Chance %", "Lock %", "Swing %", "Rate", "Level %",
];
const RATES: [PlaybackRate; 6] = [
    PlaybackRate::Quarter,
    PlaybackRate::Half,
    PlaybackRate::OneX,
    PlaybackRate::TwoX,
    PlaybackRate::FourX,
    PlaybackRate::EightX,
];

#[derive(Debug)]
enum Clip {
    Pattern(PatternData),
    Block(block::Block),
}

#[derive(Debug, Default)]
pub struct Editor {
    automation: automation::Panel,
    shell: shell::Shell,
    visual: visuals::View,
    history: History,
    mouse: mouse::Mouse,
    midi_present: bool,
    midi_step: bool,
    files: browser::Files,
    desk: desk::Desk,
    picker: Option<instruments::Picker>,
    rec: crate::recorder::Recorder,
    open: bool,
    follow: bool,
    pat: usize,
    lane: usize,
    row: usize,
    octave: i8,
    field: usize,
    param: usize,
    step: usize,
    copied: Option<usize>,
    roll: Option<roll::Roll>,
    anchor: Option<(usize, usize)>,
    clipboard: Option<Clip>,
    order: Option<Vec<u8>>,
    // One extra byte makes overlong input invalid instead of silently accepting a prefix.
    tempo: Option<StackStr<6>>,
    confirm: Option<ConsoleKey>,
    msg: &'static str,
}

fn grid_width(cols: usize) -> usize {
    (cols.saturating_sub(4) / 8).clamp(7, 14)
}

impl Editor {
    #[cfg(feature = "l14")]
    pub fn start_workstation(&mut self, d: &mut Dsp, vol: &mut dyn FatVolume) {
        self.open = true;
        self.msg = match d.load_tracker(vol) {
            Ok(()) => {
                self.history = History::default();
                self.pat = d.order()[0] as usize;
                "Score restored from USB. F6 plays song."
            }
            Err(_) => "No valid USB score. Demo ready.",
        };
        d.set_playing(false);
    }
    pub fn cancel_confirmation(&mut self) {
        self.confirm = None;
    }
    #[cfg(feature = "workstation-release")]
    pub fn power_prompt(&mut self, c: &mut WorkstationConsole, armed: bool) {
        self.confirm = None;
        self.msg = if armed {
            "Power off without saving? F10 confirms. Any other key cancels."
        } else {
            ""
        };
        c.ui_dirty = true;
    }
    #[cfg(feature = "workstation-release")]
    pub fn can_power_off(&self) -> bool {
        !self.browsing() && !self.rec.active() && self.order.is_none() && self.tempo.is_none()
    }

    pub fn visible(&self) -> bool {
        self.open
    }
    fn save_score(&mut self, d: &Dsp, vol: &mut dyn FatVolume) {
        self.msg = if !vol.available() {
            "Stop playback and wait for silence before USB save/load."
        } else {
            d.save_tracker(vol).err().unwrap_or(if vol.volatile() {
                "RAM only - no writable boot volume"
            } else {
                "Score saved and verified"
            })
        };
    }
    pub fn input(
        &mut self,
        key: ConsoleKey,
        d: &mut Dsp,
        vol: &mut dyn FatVolume,
        c: &mut WorkstationConsole,
    ) -> bool {
        self.cancel_drag();
        if key == Escape {
            d.midi_silence();
        }
        if self.shell_key(key, d, c) {
            return true;
        }
        if self.visual.open {
            if key == F3 {
                self.close_visual(c);
            } else {
                self.visual_key(key, c, d);
                return true;
            }
        }
        if self.desk.open {
            if key == F2 {
                self.save_score(d, vol);
                c.ui_dirty = true;
            } else {
                self.desk_key(key, d, c);
            }
            return true;
        }
        if key == Char(b'!')
            && self.open
            && !self.browsing()
            && !self.rec.active()
            && self.order.is_none()
            && self.tempo.is_none()
        {
            self.show_desk(c);
            return true;
        }
        if self.picker.is_some() {
            self.instrument_key(c, d, key);
            return true;
        }
        if key == Char(b'?')
            && self.open
            && !self.browsing()
            && !self.rec.active()
            && self.order.is_none()
            && self.tempo.is_none()
        {
            self.open_instruments(c, d, self.lane);
            return true;
        }
        if self.browsing()
            || (self.open
                && key == Char(b'`')
                && !self.rec.active()
                && self.order.is_none()
                && self.tempo.is_none())
        {
            self.file_input(key, d, vol, c);
            return true;
        }
        if self.rec.active() {
            if key == Escape {
                self.rec = Default::default();
                self.msg = "Take cancelled";
                c.ui_dirty = true;
            }
            return true;
        }
        #[cfg(feature = "workstation-release")]
        if key == F3 {
            self.open = true;
            self.confirm = None;
            c.ui_dirty = true;
            return true;
        }
        #[cfg(not(feature = "workstation-release"))]
        if key == F3 {
            self.open = !self.open;
            self.follow = false;
            self.order = None;
            self.tempo = None;
            self.anchor = None;
            self.confirm = None;
            c.confirm_delete = false;
            c.ui_dirty = true;
            if !self.open && vol.available() {
                c.reload_browser(vol);
            }
            return true;
        }
        if !self.open {
            return false;
        }
        c.ui_dirty = true;
        let key = match key {
            Char(ch) => Char(ch.to_ascii_lowercase()),
            other => other,
        };
        self.msg = "";
        if let Some(entry) = &mut self.tempo {
            match key {
                Escape => self.tempo = None,
                Backspace => entry.len = entry.len.saturating_sub(1),
                Delete => entry.clear(),
                Char(ch @ (b'0'..=b'9' | b'.')) => {
                    let _ = entry.write_char(char::from(ch));
                }
                Enter => {
                    let previous = d.bpm_tenths();
                    let raw = entry.as_str();
                    let precise = raw.split_once('.').is_none_or(|(_, frac)| frac.len() == 1);
                    if raw.len() <= 5
                        && precise
                        && parse_bpm_tenths(raw).is_some_and(|v| d.set_bpm_tenths(v))
                    {
                        self.tempo = None;
                        self.remember(d, (self.pat, self.lane, self.row), Value::Tempo(previous));
                        self.msg = "Tempo set";
                    } else {
                        self.msg = "Use 20 to 300 BPM with at most one decimal place.";
                    }
                }
                _ => {}
            }
            return true;
        }
        if self.follow
            && !matches!(
                key,
                F1 | F2 | F7 | Char(b'8') | Enter | Char(b' ' | b'i' | b'o' | b'<' | b'>')
            )
        {
            self.follow = false;
        }
        if let Some(order) = &mut self.order {
            match key {
                Escape => self.order = None,
                Backspace => {
                    order.pop();
                }
                Delete => order.clear(),
                Enter if !order.is_empty() => {
                    let previous = d.order().to_vec();
                    if d.set_chain_entries(order) {
                        self.order = None;
                        self.remember(d, (self.pat, self.lane, self.row), Value::Order(previous));
                        self.msg = "Order set. F6 plays the song from the start.";
                    }
                }
                Char(ch) if order.len() < MAX_CHAIN_ENTRIES => {
                    if let Some(id) = (ch as char).to_digit(16) {
                        order.push(id as u8);
                    }
                }
                _ => {}
            }
            return true;
        }
        if matches!(key, F2 | F4) && !vol.available() {
            self.confirm = None;
            self.msg = "Stop playback and wait for silence before USB save/load.";
            return true;
        }
        if self.confirm.take() != Some(key) && matches!(key, F4 | F8 | F12) {
            self.confirm = Some(key);
            self.msg = match key {
                F4 => "F4 again: replace score from disk",
                F8 => "F8 again: erase this pattern",
                _ => "F12 again: clear the entire grid and order",
            };
            return true;
        }
        if key == Char(b'#') {
            self.open_visual(c);
            return true;
        }
        if self.midi_present && key == Char(b'@') {
            self.toggle_midi(c, d);
            return true;
        }
        if matches!(key, Char(b'<' | b'>')) {
            self.bump_gain(d, key == Char(b'>'));
            return true;
        }
        if self.roll_key(key, d) || self.block_key(key, d) {
            return true;
        }
        let (p, l, r) = (self.pat, self.lane, self.row);
        let previous = self.before_edit(key, d);
        let cell = &mut d.patterns[p].lanes[l][r];
        match key {
            #[cfg(feature = "workstation-release")]
            Escape => self.follow = false,
            #[cfg(not(feature = "workstation-release"))]
            Escape => {
                self.open = false;
                if vol.available() {
                    c.reload_browser(vol);
                }
            }

            Up => self.row = (r + 15) % 16,
            Down => self.row = (r + 1) % 16,
            Left => self.lane = (l + 7) % 8,
            Right => self.lane = (l + 1) % 8,
            Home => self.row = 0,
            End => self.row = 15,
            PageDown | PageUp => {
                self.pat = (p + if key == PageDown { 1 } else { 15 }) % BOOT_PATTERN_COUNT;
                self.row = 0;
                self.lane = 0
            }

            F1 => self.msg = "Z = C, S = C#, X = D. Tab then - or = edits the highlighted field.",
            F2 => self.save_score(d, vol),
            F4 => match d.load_tracker(vol) {
                Ok(()) => {
                    self.history = History::default();
                    self.pat = d.order()[0] as usize;
                    self.lane = 0;
                    self.row = 0;
                    self.msg = "Score restored. F6 to play."
                }

                Err(e) => self.msg = e,
            },

            Char(b'p') if vol.volatile() => self.msg = "Cannot record without a boot volume",
            Char(b'p') => match self.rec.start() {
                Ok(()) => {
                    d.play_once();
                    self.follow = true;
                    self.msg="Recording before HDA   /   Esc cancels   /   Saving after 4 seconds of tail";
                }
                Err(msg) => self.msg = msg,
            },
            F5 => {
                d.select_pattern(p, PatternLaunchMode::Immediate);
                d.set_playing(true);
            }

            F6 => {
                d.play_once();
                self.follow = true;
            }

            F7 => {
                d.set_lane_audible(l, d.audible_mask() & (1 << l) == 0);
            }

            F8 | F12 => {
                if key == F12 {
                    d.set_playing(false);
                    d.set_chain_entries(&[0]);
                    self.pat = 0;
                }

                for i in 0..BOOT_PATTERN_COUNT {
                    if key == F8 && i != p {
                        continue;
                    }

                    d.curves[i] = Default::default();
                    let pat = &mut d.patterns[i];

                    for lane in &mut pat.lanes {
                        lane[..16].fill(NoteCell::default());
                    }

                    pat.automation[..16].fill(AutomationRow::default());

                    pat.rate = PlaybackRate::OneX;
                    pat.swing = 0.5;

                    d.player.invalidate_pattern_timing(i);
                }

                self.row = 0;
                self.lane = 0;

                self.msg = "Grid cleared. Mixer retained."
            }

            F9 => {
                self.clipboard = Some(Clip::Pattern(PatternData::capture_full(d, p)));
                self.copied = Some(p);
                self.msg = "Pattern copied";
            }
            F10 => {
                if let Some(Clip::Pattern(clip)) = &self.clipboard {
                    clip.paste(&mut d.patterns[p]);
                    d.curves[p] = clip.curves.clone();
                    d.player.invalidate_pattern_timing(p);
                    self.msg = "Pattern pasted";
                } else {
                    self.msg = "Clipboard empty";
                }
            }

            Char(b'a' | b'f') => self.history_step(d, key == Char(b'f')),
            F11 => self.order = Some(d.order().to_vec()),
            Enter => self.tempo = Some(StackStr::new()),
            Char(b'i' | b'o') => {
                let bpm = d.bpm_tenths();
                let next = if key == Char(b'i') {
                    bpm - 10
                } else {
                    bpm + 10
                };
                d.set_bpm_tenths(next.clamp(MIN_BPM_TENTHS, MAX_BPM_TENTHS));
            }
            Char(b' ') => d.set_playing(!d.score_snapshot().playing),
            Char(b',') => self.octave = (self.octave - 1).max(-4),
            Char(b'/') => self.octave = (self.octave + 1).min(4),
            Char(b'0') => self.step = (self.step + 1) % 5,
            Char(b'.') => self.advance(),
            Delete | Backspace => {
                *cell = NoteCell::default();
                if key == Backspace {
                    self.advance();
                }
            }

            Tab => self.field = (self.field + 1) % FIELDS.len(),
            Char(b'[' | b']') => {
                self.field = 3;
                self.param = (self.param + if key == Char(b']') { 1 } else { 7 }) % 8;
            }

            Char(b'9') => {
                cell.lock.mask &= !(1 << self.param);
                cell.lock.values[self.param] = 0.;
            }

            Char(b'-' | b'=') => {
                let dir = if key == Char(b'=') { 1 } else { -1 };

                let adjust = |x: f32, lo: i32, hi: i32| {
                    (((x * 100. + 0.5) as i32 + 5 * dir).clamp(lo, hi) as f32) / 100.
                };

                match self.field {
                    0 => cell.velocity = (i32::from(cell.velocity) + dir * 5).clamp(1, 127) as u8,
                    1 => cell.gate_fraction = adjust(cell.gate_fraction, 5, 100),
                    2 => {
                        cell.probability =
                            (i32::from(cell.probability) + dir * 5).clamp(0, 100) as u8
                    }
                    3 => {
                        let value = if cell.lock.has_param(self.param) {
                            cell.lock.values[self.param]
                        } else {
                            0.5
                        };

                        cell.lock.mask |= 1 << self.param;
                        cell.lock.values[self.param] = adjust(value, 0, 100);
                    }

                    4 => {
                        d.patterns[p].swing = adjust(d.patterns[p].swing, 50, 75);
                        d.player.invalidate_pattern_timing(p);
                    }

                    5 => {
                        let k = RATES.iter().position(|v| *v == d.patterns[p].rate).unwrap();
                        d.patterns[p].rate = RATES[(k as i32 + dir).clamp(0, 5) as usize];
                        d.player.invalidate_pattern_timing(p);
                    }

                    _ => {
                        let v = d.lane_snapshot(l).unwrap().level_millis;
                        d.set_lane_level_millis(l, (v + dir * 50).clamp(0, 1250));
                    }
                }
            }

            Char(ch) => {
                if let Some(i) = NOTES.iter().position(|n| *n == ch) {
                    let midi = 60 + 12 * i16::from(self.octave) + i as i16;

                    if midi <= 127 {
                        cell.active = true;
                        cell.midi = midi as u8;
                        if let Some(roll) = &mut self.roll {
                            roll.focus(cell.midi);
                        }
                        self.advance();
                    }
                }
            }
            _ => {}
        }

        if matches!(key, F4 | F10 | Char(b'a' | b'f')) {
            self.focus_roll(d);
        }
        if let Some(value) = previous {
            self.remember(d, (p, l, r), value);
        }
        true
    }

    pub fn capture(&mut self, pcm: &[[i16; 2]; crate::hda::HDA_QUANTUM_FRAMES], playing: bool) {
        self.rec.capture(pcm, playing)
    }
    #[cfg(feature = "l14")]
    pub fn take_pending(&self) -> bool {
        self.rec.active()
    }

    pub fn finish_take(&mut self, vol: &mut dyn FatVolume) {
        if let Some(m) = self.rec.finish(vol) {
            self.msg = m;
        }
    }
    fn advance(&mut self) {
        self.row = (self.row + [1, 2, 4, 8, 0][self.step]) % 16;
    }

    pub fn draw(&mut self, c: &mut WorkstationConsole, d: &Dsp, timing: AudioTiming) {
        c.ui_dirty = false;
        if self.shell.dashboard() {
            self.draw_dashboard(c, d, timing);
        } else {
            self.draw_content(c, d, timing);
        }
        self.draw_shell(c, d, timing);
    }
    fn draw_content(&mut self, c: &mut WorkstationConsole, d: &Dsp, timing: AudioTiming) {
        if self.visual.open {
            self.draw_visual(c, d, timing);
            return;
        }
        if self.desk.open {
            self.draw_desk(c, d);
            return;
        }
        if let Some(picker) = self.picker {
            picker.draw(c, d);
            return;
        }
        if self.browsing() {
            self.files.draw(c);
            return;
        }
        for row in 0..c.rows {
            c.fill_row_bg(row, BASE);
        }
        let mut line = StackStr::<128>::new();
        macro_rules! text {($r:expr,$x:expr,$fg:expr,$bg:expr,$($arg:tt)*)=>{{
            line.clear();let _=write!(line,$($arg)*);c.put_str($r,$x,128,line.as_str(),$fg,$bg);
        }}}
        let s = d.score_snapshot();
        if self.follow && s.playing {
            self.pat = s.active_pattern;
        }
        let p = &d.patterns[self.pat];
        let (_, play) = d.player.cursor_position(&d.patterns[..]);
        let accent = ICE;
        let gold = SAND;
        let dark = BASE;
        let green = SAGE;
        let main = WHITE;
        let grey = DIM;
        c.fill_row_bg(0, BLACK);
        text!(0,1,main,BLACK,"#!   LEVIATHAN    /    {:11} EDIT {:X}    {}   {:X}:{:02}    BPM {}.{}    ORDER {:02}/{:02}    XR {}   LATE {}",if self.roll.is_some() {"PIANO ROLL"} else {"TRACKER"},self.pat,if s.playing{"RUN"}else{"OFF"},s.active_pattern,play,s.bpm_tenths/10,s.bpm_tenths%10,s.chain_entry.map_or(0,|i|i+1),s.chain_len,timing.xruns.unwrap_or(0),timing.deadline_misses.unwrap_or(0));
        c.fill_row_bg(1, SIDE);
        let order = self.order.as_deref().unwrap_or(d.order());
        text!(
            1,
            1,
            gold,
            SIDE,
            "{} ",
            if self.order.is_some() {
                "EDIT "
            } else {
                "ORDER"
            }
        );
        for (i, id) in order.iter().enumerate() {
            text!(
                1,
                8 + i,
                main,
                if Some(i) == s.chain_entry {
                    SELECT
                } else {
                    SIDE
                },
                "{:X}",
                id
            );
        }
        if order.len() + 26 <= c.cols {
            text!(
                1,
                c.cols - 17,
                accent,
                SIDE,
                "{}",
                if self.roll.is_some() {
                    "8 Tracker"
                } else {
                    "8 Piano roll"
                }
            );
        }
        let selection = self.selection();
        if let Some(entry) = &self.tempo {
            c.fill_row_bg(2, SELECT);
            text!(
                2,
                1,
                gold,
                SELECT,
                "BPM {}_    20.0 - 300.0    Enter apply    Esc cancel    Del reset",
                entry.as_str()
            );
        } else if self.order.is_none() && !self.rec.active() {
            let (undo, redo) = self.history.counts();
            if let Some(roll) = &self.roll {
                let pitch = roll.pitch;
                text!(
                    2,
                    1,
                    gold,
                    dark,
                    "LANE {}   STEP {:02}   {}{}   4 Place   8 Grid",
                    self.lane,
                    self.row,
                    NAMES[(pitch % 12) as usize],
                    i16::from(pitch / 12) - 1
                );
            } else if let Some(area) = selection {
                text!(
                    2,
                    1,
                    gold,
                    dark,
                    "BLOCK  {} lanes x {} rows    Esc cancel",
                    area.width,
                    area.height
                );
            } else {
                text!(
                    2,
                    1,
                    grey,
                    dark,
                    "1 Block    I/O BPM -/+    Enter set tempo"
                );
            }
            if let Some(Clip::Block(clip)) = &self.clipboard {
                text!(
                    2,
                    69,
                    accent,
                    dark,
                    "F10 Paste {}x{}",
                    clip.area.width,
                    clip.area.height
                );
            }
            text!(
                2,
                44,
                if undo > 0 { accent } else { grey },
                dark,
                "A Undo {:02}",
                undo
            );
            text!(
                2,
                56,
                if redo > 0 { gold } else { grey },
                dark,
                "F Redo {:02}",
                redo
            );
        }
        if let Some(roll) = &self.roll {
            roll.draw(
                c,
                d,
                self,
                (s.playing && s.active_pattern == self.pat).then_some(play),
            );
        } else {
            c.fill_row_bg(3, BAR);
            let width = grid_width(c.cols);
            for lane in 0..8 {
                let st = d.lane_snapshot(lane).unwrap();
                let col = 4 + lane * width;
                let name = MACHINE_SPECS[st.machine_id].badge;
                let header = if lane == self.lane { SELECT } else { BAR };
                c.put_span_bg(3, col, width - 1, header);
                text!(
                    3,
                    col,
                    if !st.audible {
                        COL_FG_ERR
                    } else if lane == self.lane {
                        main
                    } else {
                        grey
                    },
                    header,
                    "{} {:.4}",
                    lane,
                    name
                );
                if width >= 11 {
                    text!(
                        3,
                        col + width - 5,
                        if lane == self.lane { main } else { grey },
                        header,
                        "{:3}%",
                        st.level_millis / 10
                    );
                }
                for r in 0..16 {
                    let n = p.lanes[lane][r];
                    let running = s.playing && s.active_pattern == self.pat && r == play;
                    let selected = selection.is_some_and(|area| area.contains(lane, r));
                    let corner = selected && r == self.row && lane == self.lane;
                    let bg = if corner {
                        gold
                    } else if selected || (r == self.row && lane == self.lane) {
                        SELECT
                    } else if running {
                        BAR
                    } else if r % 4 == 0 {
                        SIDE
                    } else {
                        dark
                    };
                    if lane == 0 {
                        text!(
                            4 + r,
                            0,
                            if running { green } else { grey },
                            dark,
                            "{}{:02}",
                            if running { ">" } else { " " },
                            r
                        );
                    }
                    c.put_span_bg(4 + r, col, width - 1, bg);
                    if n.active {
                        let fg = if corner {
                            dark
                        } else if n.lock.mask != 0 {
                            gold
                        } else if running {
                            green
                        } else {
                            main
                        };
                        text!(
                            4 + r,
                            col,
                            fg,
                            bg,
                            "{}{}{}{:02X}{}",
                            NAMES[(n.midi % 12) as usize],
                            i16::from(n.midi / 12) - 1,
                            if width >= 9 { " " } else { "" },
                            n.velocity,
                            if n.lock.mask != 0 { "*" } else { " " }
                        );
                        if width >= 13 {
                            text!(
                                4 + r,
                                col + 7,
                                if corner {
                                    dark
                                } else if bg == SELECT {
                                    main
                                } else {
                                    grey
                                },
                                bg,
                                " {:03}%",
                                n.probability
                            );
                        }
                    } else {
                        text!(
                            4 + r,
                            col,
                            if corner {
                                dark
                            } else if bg == SELECT {
                                main
                            } else {
                                FAINT
                            },
                            bg,
                            "---"
                        );
                    }
                }
            }
        }
        let n = p.lanes[self.lane][self.row];
        let lane = d.lane_snapshot(self.lane).unwrap();
        let param = MACHINE_SPECS[lane.machine_id].params[self.param].name;
        c.fill_row_bg(20, SIDE);
        text!(
            20,
            1,
            main,
            SIDE,
            "{}  V{}  G{:.0}  P{}  {}:{} {}{:.0}  SW{:.0}  {:?}  LVL {}%",
            FIELDS[self.field],
            n.velocity,
            n.gate_fraction * 100.,
            n.probability,
            self.param,
            param,
            if n.lock.has_param(self.param) {
                ""
            } else {
                "OFF "
            },
            n.lock.values[self.param] * 100.,
            p.swing * 100.,
            p.rate,
            lane.level_millis / 10
        );
        text!(
            21,
            1,
            green,
            dark,
            "{}",
            if self.order.is_some() {
                "Order 0-F   Del clear   Backspace trim   Enter set   Esc cancel"
            } else {
                self.msg
            }
        );
        if self.order.is_none() && self.tempo.is_none() && !self.rec.active() {
            if self.confirm.is_none() {
                self.draw_midi(c, d);
            }
            c.fill_row_bg(22, BLACK);
            for (col, width, name) in [
                (
                    1,
                    14,
                    if self.roll.is_some() {
                        "  TRACKER"
                    } else {
                        "  PIANO ROLL"
                    },
                ),
                (17, 14, if s.playing { "  PAUSE" } else { "  PLAY" }),
                (33, 8, "  UNDO"),
                (43, 8, "  REDO"),
            ] {
                c.put_span_bg(22, col, width, BAR);
                c.put_str(22, col, width, name, main, BAR);
            }
            text!(22, 53, main, BAR, "  <  ");
            text!(22, 59, main, BAR, "  >  ");
            text!(
                22,
                65,
                gold,
                BLACK,
                "GAIN {} {:3}%",
                self.lane,
                lane.level_millis / 10
            );
            let (x, y) = browser::button(c);
            text!(y, x, main, SELECT, " FILES ");
            let (x, y) = instruments::button(c);
            if y == 0 {
                c.put_str(0, 14, 8, "        ", main, BLACK);
            }
            c.put_str(
                y,
                x,
                instruments::LABEL.len(),
                instruments::LABEL,
                main,
                BAR,
            );
            let (x, y) = desk::button(c);
            text!(y, x, main, SELECT, " MIXER ");
        }
        self.draw_mix(c, d);
        if self.visual_ready(c)
            && self.order.is_none()
            && self.tempo.is_none()
            && !self.rec.active()
        {
            c.put_str(20, c.cols - 11, 11, " # VISUALS ", WHITE, SELECT);
        }
        if self.has_panel(c) {
            self.draw_panel(c, d);
            return;
        }
        if selection.is_some() {
            text!(
                25,
                1,
                main,
                dark,
                "Arrows resize    F9 copy    Backspace cut    F10 paste    Del clear"
            );
            text!(26,1,grey,dark,"- / =  down / up a semitone      , / slash  down / up an octave      1 or Esc exit");
        } else if self.roll.is_some() {
            text!(25,1,grey,dark,"Left/Right step   Up/Down pitch   4 place   Del erase step   PgUp/Dn lane   8 tracker");
            text!(26,1,grey,dark,"Bar width = gate   Thin lines = other lanes   Tab field   - = adjust   1 block in grid");
        } else {
            text!(25,1,grey,dark,"Z S X D C V G B H N J M   /   Q 2 W 3 E R 5 T 6 Y 7 U      , / octave     0 step     . skip");
            text!(26,1,grey,dark,"Arrows move   PgUp/Dn pattern   Tab field   - = change   [ ] lock slot   9 unlock   Del erase");
        }
        text!(27,1,grey,dark,"Space run/pause    F5 loop    F6 play song once    F7 mute    F9 copy   F10 paste    F11 order");
        #[cfg(feature = "workstation-release")]
        text!(
            28,
            1,
            grey,
            dark,
            "F2 save song   F4 load   F3 power   F8 clear pattern   F12 clear bank   P record WAV"
        );
        #[cfg(not(feature = "workstation-release"))]
        text!(
            28,
            1,
            grey,
            dark,
            "F2 save song    F4 load    F3 shell / mixer    F8 clear pattern    F12 clear bank   P record WAV"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat_fs::MemFatVolume;

    #[cfg(feature = "workstation-release")]
    #[test]
    fn tracker_only_navigation() {
        let mut c = WorkstationConsole::new(None);
        let mut ed = Editor::default();
        let mut d = Dsp::new_boot_demo();
        let mut disk = MemFatVolume::new();
        ed.start_workstation(&mut d, &mut disk);
        for k in [F3, Escape, F11, Escape, F2, F4, F4] {
            assert!(ed.input(k, &mut d, &mut disk, &mut c));
            assert!(ed.visible());
            assert_eq!(ed.can_power_off(), k != F11);
        }
        assert_eq!(ed.msg, "Score restored. F6 to play.");
    }

    #[test]
    fn live_tempo_and_save() {
        let mut c = WorkstationConsole::new(None);
        let mut ed = Editor::default();
        let mut d = Dsp::new_boot_demo();
        let mut disk = MemFatVolume::new();
        for key in [
            F3,
            F6,
            Enter,
            Char(b'1'),
            Char(b'2'),
            Char(b'8'),
            Char(b'.'),
            Char(b'5'),
            Enter,
            Char(b'O'),
        ] {
            assert!(ed.input(key, &mut d, &mut disk, &mut c));
        }
        assert_eq!(d.bpm_tenths(), 1295);
        assert!(d.playing() && ed.follow);
        assert_eq!((ed.row, ed.lane, ed.step), (0, 0, 0));
        for key in [Char(b'i'), Char(b' '), F2, Char(b'o'), F4, F4] {
            ed.input(key, &mut d, &mut disk, &mut c);
        }
        assert_eq!(d.bpm_tenths(), 1285);
        assert!(!d.playing());
        ed.draw(&mut c, &d, AudioTiming::default());
        let mut buf = [0; MAX_GRID_COLS];
        c.copy_back_row_ascii(0, &mut buf);
        assert!(buf.windows(9).any(|w| w == b"BPM 128.5"));
    }

    #[test]
    fn tempo_entry_is_modal_and_bounded() {
        let mut c = WorkstationConsole::new(None);
        let mut ed = Editor::default();
        let mut d = Dsp::new_boot_demo();
        let mut disk = MemFatVolume::new();
        let original = d.bpm_tenths();
        let mut press = |ed: &mut Editor, d: &mut Dsp, key| {
            assert!(ed.input(key, d, &mut disk, &mut c));
        };
        press(&mut ed, &mut d, F3);
        for invalid in ["", "19.9", "300.1", "12..3", "99.99", "120.00"] {
            press(&mut ed, &mut d, Enter);
            for ch in invalid.bytes() {
                press(&mut ed, &mut d, Char(ch));
            }
            for k in [Enter, Char(b'o'), F12, F12] {
                press(&mut ed, &mut d, k);
            }
            assert!(ed.tempo.is_some());
            #[cfg(feature = "workstation-release")]
            assert!(!ed.can_power_off());
            press(&mut ed, &mut d, Escape);
            assert_eq!(d.bpm_tenths(), original);
        }
        for key in [
            Enter,
            Char(b'9'),
            Delete,
            Char(b'2'),
            Char(b'1'),
            Backspace,
            Char(b'0'),
            Enter,
            Char(b'i'),
        ] {
            press(&mut ed, &mut d, key);
        }
        assert_eq!(d.bpm_tenths(), MIN_BPM_TENTHS);
        for key in [
            Enter,
            Char(b'3'),
            Char(b'0'),
            Char(b'0'),
            Enter,
            Char(b'o'),
            F11,
            Delete,
            Char(b'1'),
            Enter,
        ] {
            press(&mut ed, &mut d, key);
        }
        assert_eq!(d.bpm_tenths(), MAX_BPM_TENTHS);
        assert_eq!(d.order(), [1]);
        assert!(ed.tempo.is_none());
    }

    #[test]
    fn keyboard_round_trip() {
        let mut c = WorkstationConsole::new(None);
        let mut ed = Editor::default();
        let mut d = Dsp::new_boot_demo();
        let mut disk = MemFatVolume::new();
        for key in [
            F3,
            F12,
            F12,
            Right,
            Right,
            Char(b'z'),
            Up,
            Char(b'-'),
            Char(b']'),
            Char(b'='),
            F9,
            PageDown,
            F10,
            F11,
            Delete,
            Char(b'f'),
            Char(b'1'),
            Enter,
            F2,
            F12,
            F12,
            F4,
            F4,
        ] {
            assert!(ed.input(key, &mut d, &mut disk, &mut c));
        }
        assert_eq!(d.order(), [15, 1]);
        let n = d.patterns[1].lanes[2][0];
        assert_eq!(n, d.patterns[0].lanes[2][0]);
        assert_eq!((n.active, n.midi, n.velocity), (true, 60, 95));
        assert!(n.lock.has_param(1));
        assert_eq!(n.lock.values[1], 0.55);
        assert!(!d.score_snapshot().playing);
        ed.draw(&mut c, &d, AudioTiming::default());
        let mut buf = [0; MAX_GRID_COLS];
        c.copy_back_row_ascii(0, &mut buf);
        assert!(buf.windows(7).any(|w| w == b"TRACKER"));
    }

    #[test]
    fn play_once_counts_repeated_patterns_and_stops_at_wrap() {
        let mut d = Dsp::new_boot_demo();
        d.set_bpm_tenths(3000);
        d.patterns[0].rate = PlaybackRate::EightX;
        assert!(d.set_chain_entries(&[0, 0]));
        d.play_once();
        let mut pcm = [[0i16; 2]; 64];
        for _ in 0..149 {
            d.render_quantum(None, &mut pcm, None);
        }
        assert!(d.score_snapshot().playing);
        assert_eq!(d.score_snapshot().chain_entry, Some(1));
        for _ in 0..2 {
            d.render_quantum(None, &mut pcm, None);
        }
        assert!(!d.score_snapshot().playing);
    }
}
