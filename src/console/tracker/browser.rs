// SPDX-License-Identifier: BSD-3-Clause
//! Boot-volume project picker. Pointer events queue actions for the gated control turn.
use super::*;
use crate::fat_fs::FatFsError;
use alloc::format;

const BLACK: u8 = 10;
const BASE: u8 = 11;
const SIDE: u8 = 12;
const BAR: u8 = 13;
const SELECT: u8 = 14;
const DIM: u8 = 15;
const WHITE: u8 = COL_FG_PRIMARY;
const FIRST: usize = 6;
const PLACES: [&str; 4] = ["All files", "Recovery", "Snapshots", "Recordings"];

pub(super) fn button(c: &WorkstationConsole) -> (usize, usize) {
    if c.cols >= 100 && c.rows > 22 {
        (93, 22)
    } else {
        (c.cols.saturating_sub(7), 1)
    }
}

#[derive(Debug, Default)]
pub(super) struct Files {
    pub(super) pending: Option<ConsoleKey>,
    open: bool,
    ram: bool,
    full: bool,
    entries: Vec<FatDirEntry>,
    place: usize,
    index: usize,
    confirm: bool,
    status: &'static str,
}

fn kind(name: &str) -> usize {
    if name.starts_with("SCORE") {
        1
    } else if name.starts_with("SONG") {
        2
    } else {
        3
    }
}

fn page(c: &WorkstationConsole) -> usize {
    c.rows.saturating_sub(FIRST + 6).max(1)
}

impl Files {
    fn visible(&self) -> impl Iterator<Item = &FatDirEntry> {
        self.entries
            .iter()
            .filter(|e| self.place == 0 || kind(e.name()) == self.place)
    }
    fn selected(&self) -> Option<&str> {
        self.visible().nth(self.index).map(FatDirEntry::name)
    }
    fn start(&self, c: &WorkstationConsole) -> usize {
        self.index / page(c) * page(c)
    }

    pub(super) fn click(&mut self, x: usize, y: usize, c: &mut WorkstationConsole) {
        if c.cols < 60 || c.rows < 18 {
            self.pending = Some(Escape);
            return;
        }
        c.ui_dirty = true;
        let right = c.cols.saturating_sub(x);
        self.pending = match (y, x, right) {
            (0, _, 1..=7) => Some(Escape),
            (2, _, 1..=12) => Some(F5),
            (2, _, 14..=26) => Some(F2),
            (6..=9, 0..=17, _) => Some(Char(b'1' + (y - 6) as u8)),
            (_, _, _) if y + 4 == c.rows && right <= 14 => Some(Enter),
            (_, _, 16..=27) if y + 4 == c.rows => Some(Escape),
            (_, 1..=8, _) if y + 4 == c.rows => Some(PageUp),
            (_, 10..=17, _) if y + 4 == c.rows => Some(PageDown),
            _ => {
                self.confirm = false;
                if x >= 18 && (FIRST..FIRST + page(c)).contains(&y) {
                    let i = self.start(c) + y - FIRST;
                    if i < self.visible().count() {
                        self.index = i;
                        self.status = "";
                    }
                }
                None
            }
        };
    }
    fn refresh(&mut self, vol: &mut dyn FatVolume) -> Result<(), &'static str> {
        self.entries.clear();
        self.index = 0;
        self.full = false;
        (self.entries, self.full) = vol
            .tracker_files()
            .map_err(|_| "Cannot read the boot volume.")?;
        Ok(())
    }
    fn save(&mut self, d: &Dsp, vol: &mut dyn FatVolume) -> Result<(), &'static str> {
        self.refresh(vol)?;
        if self.full {
            return Err("Root listing full. Cannot create a snapshot.");
        }
        for n in 0..100 {
            let path = format!("/SONG{n:02}.LVT");
            if self.entries.iter().any(|e| e.name() == &path[1..]) {
                continue;
            }
            // Never rely on a cached enumeration to decide that a name is free.
            match vol.read_file(&path, &mut [0]) {
                Err(FatFsError::NotFound) => {}
                Ok(_) | Err(FatFsError::TooLarge | FatFsError::IsDirectory) => continue,
                Err(_) => return Err("Cannot verify free slot. Nothing written."),
            }
            d.write_score(vol, &path, 1)?;
            self.refresh(vol)?;
            self.place = 2;
            let selected = self
                .visible()
                .position(|e| e.name() == &path[1..])
                .ok_or("Copy verified but missing from listing.")?;
            self.index = selected;
            self.status = if self.ram {
                "Copy verified in RAM only. Lost on shutdown."
            } else {
                "Saved and verified a new snapshot."
            };
            return Ok(());
        }
        Err("No free snapshot slots")
    }
    pub(super) fn draw(&self, c: &mut WorkstationConsole) {
        let w = c.cols;
        let h = c.rows;
        let put =
            |c: &mut WorkstationConsole, y, x, s: &str, fg, bg| c.put_str(y, x, 116, s, fg, bg);
        for y in 0..h {
            c.fill_row_bg(y, BASE);
            if y >= 4 && y + 6 < h {
                c.put_span_bg(y, 0, 18, SIDE);
            }
        }
        if w < 60 || h < 18 {
            put(c, 0, 0, "Display too small. Esc closes.", WHITE, BASE);
            return;
        }
        c.fill_row_bg(0, BLACK);
        put(c, 0, 1, "#!   LEVIATHAN    /    File Manager", WHITE, BLACK);
        put(c, 0, w - 7, "   x   ", WHITE, BAR);
        c.fill_row_bg(2, SIDE);
        put(
            c,
            2,
            2,
            if self.ram { "RAM  /" } else { "Boot volume  /" },
            DIM,
            SIDE,
        );
        put(c, 2, 18, PLACES[self.place], WHITE, SIDE);
        put(c, 2, w - 26, "  Save copy  ", WHITE, BAR);
        put(c, 2, w - 12, "  Refresh   ", WHITE, BAR);
        put(c, 4, 2, "PLACES", DIM, SIDE);
        for (i, s) in PLACES.iter().enumerate() {
            let bg = if i == self.place { SELECT } else { SIDE };
            c.put_span_bg(FIRST + i, 0, 18, bg);
            put(
                c,
                FIRST + i,
                2,
                if i == self.place { ">" } else { "-" },
                DIM,
                bg,
            );
            put(c, FIRST + i, 5, s, WHITE, bg);
        }
        c.put_span_bg(4, 18, w - 18, BAR);
        for (x, s) in [(20, "Name  ^"), (w - 28, "Type"), (w - 13, "Bytes")] {
            put(c, 4, x, s, DIM, BAR);
        }
        let count = self.visible().count();
        let start = self.start(c);
        if count == 0 {
            put(c, 7, 21, "No files here.", DIM, BASE);
        }
        for (i, e) in self.visible().enumerate().skip(start).take(page(c)) {
            let y = FIRST + i - start;
            let bg = if i == self.index {
                SELECT
            } else if i % 2 == 0 {
                BASE
            } else {
                SIDE
            };
            c.put_span_bg(y, 18, w - 18, bg);
            put(c, y, 20, e.name(), WHITE, bg);
            put(
                c,
                y,
                w - 28,
                ["", "Recovery", "Snapshot", "WAV audio"][kind(e.name())],
                WHITE,
                bg,
            );
            put(c, y, w - 14, &format!("{:>12}", e.size_bytes), WHITE, bg);
        }
        c.fill_row_bg(h - 6, BLACK);
        put(
            c,
            h - 6,
            2,
            &format!(
                "{} files    /    page {} of {}",
                count,
                start / page(c) + 1,
                count.div_ceil(page(c)).max(1)
            ),
            DIM,
            BLACK,
        );
        put(c, h - 4, 1, " < Prev ", WHITE, BAR);
        put(c, h - 4, 10, " Next > ", WHITE, BAR);
        put(
            c,
            h - 4,
            w - 27,
            if self.confirm {
                "   Cancel   "
            } else {
                "   Close    "
            },
            WHITE,
            BAR,
        );
        let audio = self.selected().is_some_and(|s| kind(s) == 3);
        let enabled = !audio && count > 0;
        put(
            c,
            h - 4,
            w - 14,
            if self.confirm {
                "   Replace    "
            } else {
                "     Open     "
            },
            if enabled { WHITE } else { DIM },
            if enabled { SELECT } else { SIDE },
        );
        let status = if self.confirm {
            "Replace your edits and undo history with the selected score?"
        } else if !self.status.is_empty() {
            self.status
        } else if self.full {
            "Showing first 64 root entries only. Save copy disabled."
        } else if audio {
            "Recording details only. Open accepts LVT scores."
        } else {
            "Save copy creates a new SONGnn.LVT snapshot."
        };
        put(
            c,
            h - 2,
            1,
            status,
            if self.confirm { COL_FG_WARN } else { WHITE },
            BASE,
        );
        c.fill_row_bg(h - 1, BLACK);
        put(
            c,
            h - 1,
            1,
            "1-4 Places   F2 Save copy   F5 Refresh   Enter Open   Esc Back",
            DIM,
            BLACK,
        );
    }
}

impl Editor {
    pub fn browsing(&self) -> bool {
        self.files.open
    }
    pub fn take_file_key(&mut self) -> Option<ConsoleKey> {
        self.files.pending.take()
    }
    pub(super) fn file_input(
        &mut self,
        key: ConsoleKey,
        d: &mut Dsp,
        vol: &mut dyn FatVolume,
        c: &mut WorkstationConsole,
    ) {
        c.ui_dirty = true;
        self.confirm = None;
        let f = &mut self.files;
        let armed = core::mem::take(&mut f.confirm);
        if matches!(key, Escape | F3) || (key == Char(b'`') && f.open) {
            if !armed {
                f.open = false;
            }
            return;
        }
        if !vol.available() || d.playing() {
            self.msg = "Stop playback and wait for silence before browsing.";
            f.status = self.msg;
            return;
        }
        f.status = "";
        let last = f.visible().count().saturating_sub(1);
        match key {
            Char(b'`') | F5 => {
                f.open = true;
                f.ram = vol.volatile();
                if let Err(e) = f.refresh(vol) {
                    f.status = e
                }
            }
            Char(n @ b'1'..=b'4') => {
                f.place = (n - b'1') as usize;
                f.index = 0;
            }
            Up => f.index = f.index.saturating_sub(1),
            Down => f.index = (f.index + 1).min(last),
            PageUp => f.index = f.index.saturating_sub(page(c)),
            PageDown => f.index = (f.index + page(c)).min(last),
            Home => f.index = 0,
            End => f.index = last,
            F2 => {
                if let Err(e) = f.save(d, vol) {
                    f.status = e
                }
            }
            Enter => {
                let Some(name) = f.selected() else { return };
                if kind(name) == 3 {
                    return;
                }
                if !armed {
                    f.confirm = true;
                    return;
                }
                match d.load_slots(vol, &[&format!("/{name}")]) {
                    Err(e) => f.status = e,
                    Ok(()) => {
                        f.open = false;
                        self.follow = false;
                        self.history = History::default();
                        self.anchor = None;
                        self.pat = d.order()[0] as usize;
                        self.lane = 0;
                        self.row = 0;
                        self.focus_roll(d);
                        self.msg = "Score opened. F2 saves to recovery slots.";
                    }
                }
            }
            _ => {}
        }
    }
}
