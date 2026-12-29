// SPDX-License-Identifier: BSD-3-Clause
//! Local performance view. Render small slices between HDA polls, never inside the mixer.
mod palette;
mod render;
mod trig;
use super::*;
use crate::dsp_engine::visual::{Signal, Tap};
use crate::hda::HDA_QUANTUM_FRAMES;
const INTERNAL_W: usize = 480;
const INTERNAL_H: usize = 160;
const PIXELS: usize = INTERNAL_W * INTERNAL_H;
const NAMES: [&str; 3] = ["GYRE", "SCOPE", "FX RIBBON"];
const CONTROL: [&str; 5] = ["Warp", "Decay", "Kick zoom", "FX glow", "Floor"];
const DEFAULT: [u8; 5] = [45, 82, 65, 50, 18];
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum VisualPreset {
    #[default]
    GyreFeedback,
    CrunchBangScope,
    FxSendRibbon,
}
const PRESETS: [VisualPreset; 3] = [
    VisualPreset::GyreFeedback,
    VisualPreset::CrunchBangScope,
    VisualPreset::FxSendRibbon,
];
#[derive(Clone, Copy, Debug)]
struct Patch {
    preset: VisualPreset,
    sliders_pct: [u8; 5],
}
impl Default for Patch {
    fn default() -> Self {
        Self {
            preset: Default::default(),
            sliders_pct: DEFAULT,
        }
    }
}
impl Patch {
    fn enabled(self, i: usize) -> bool {
        match self.preset {
            VisualPreset::GyreFeedback => true,
            VisualPreset::CrunchBangScope => i == 1,
            VisualPreset::FxSendRibbon => i == 3,
        }
    }
}
#[derive(Default)]
pub(super) struct View {
    pub(super) open: bool,
    pub(super) drag: Option<usize>,
    pub(super) midi: (u8, u8),
    patch: Patch,
    latched: Patch,
    tap: Option<Tap>,
    signal: Signal,
    front: Vec<u32>,
    back: Vec<u32>,
    row: usize,
    next: u64,
    frame: u32,
    counts: [u32; 3],
}
impl core::fmt::Debug for View {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("View").field("patch", &self.patch).finish()
    }
}
impl Editor {
    pub fn prepare_visuals(&mut self, c: &WorkstationConsole) {
        if c.cols >= 100 && c.rows >= 25 {
            self.visual.front = alloc::vec![0;PIXELS];
            self.visual.back = alloc::vec![0;PIXELS];
            self.visual.tap = Some(Tap::new());
        }
    }
    pub(super) fn visual_ready(&self, _: &WorkstationConsole) -> bool {
        self.visual.tap.is_some()
    }
    pub fn visual_frames(&self) -> [u32; 3] {
        self.visual.counts
    }
    pub fn render_local(&mut self, d: &mut Dsp, pcm: &mut [[i16; 2]; HDA_QUANTUM_FRAMES]) {
        if self.visual.open {
            if let Some(t) = &mut self.visual.tap {
                t.render(d, pcm);
                return;
            }
        }
        d.render_quantum(None, pcm, None);
    }
    pub(super) fn open_visual(&mut self, c: &mut WorkstationConsole) {
        if !self.visual_ready(c) {
            return;
        }
        self.cancel_drag();
        self.confirm = None;
        self.anchor = None;
        self.msg = "";
        self.visual.open = true;
        self.visual.row = 0;
        c.ui_dirty = true;
    }
    pub(super) fn close_visual(&mut self, c: &mut WorkstationConsole) {
        self.visual.open = false;
        self.cancel_drag();
        c.ui_dirty = true;
        // The pixel canvas bypasses the text cache. Force a bounded repaint on return.
        for row in &mut c.grid.front[5..19] {
            row[2..62].fill(Cell::UNPAINTED);
        }
    }
    pub(super) fn visual_key(&mut self, key: ConsoleKey, c: &mut WorkstationConsole, d: &mut Dsp) {
        match key {
            Escape | Char(b'#') => self.close_visual(c),
            Char(b' ') => d.set_playing(!d.playing()),
            Char(k @ b'1'..=b'3') => self.visual.patch.preset = PRESETS[(k - b'1') as usize],
            _ => {}
        }
        c.ui_dirty = true;
    }
    pub(super) fn visual_pointer(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        x: usize,
        y: usize,
        press: bool,
        buttons: u8,
    ) {
        if buttons == 0 {
            self.visual.drag = None;
            return;
        }
        if press {
            if y == 2 && buttons == 1 {
                match x {
                    2..=15 => self.visual_key(Char(b'1'), c, d),
                    18..=31 => self.visual_key(Char(b'2'), c, d),
                    34..=47 => self.visual_key(Char(b'3'), c, d),
                    51..=62 => self.visual_key(Char(b' '), c, d),
                    _ if x >= c.cols - 13 => self.close_visual(c),
                    _ => {}
                }
            }
            if (6..=18).contains(&y) && (y - 6) % 3 == 0 && (66..c.cols - 2).contains(&x) {
                let i = (y - 6) / 3;
                if self.visual.patch.enabled(i) {
                    if buttons == 2 {
                        self.visual.patch.sliders_pct[i] = DEFAULT[i];
                        c.ui_dirty = true;
                    } else {
                        self.visual.drag = Some(i);
                    }
                }
            }
        }
        if let Some(i) = self.visual.drag {
            let end = c.cols - 3 - 66;
            self.visual.patch.sliders_pct[i] = (100 * x.saturating_sub(66).min(end) / end) as u8;
            c.ui_dirty = true;
        }
    }
    pub fn visual_slice(&mut self, c: &mut WorkstationConsole, d: &Dsp, now: u64) {
        let v = &mut self.visual;
        if !v.open || now < v.next {
            return;
        }
        let Some(fb) = c.fb else { return };
        v.next = now.saturating_add(1100);
        if v.row == 0 {
            v.latched = v.patch;
            v.tap.as_mut().unwrap().latch(d, &mut v.signal);
            (v.signal.note, v.signal.velocity) = v.midi;
            v.midi.1 = v.midi.1.saturating_sub(25);
        }
        let end = v.row + 4;
        render::rows(
            v.frame,
            v.signal,
            v.latched,
            &v.front,
            &mut v.back,
            v.row,
            end,
        );
        let scale = c.scale;
        for y in v.row..end {
            let py = c.origin_y + (64 + y as u32) * scale;
            for x in 0..INTERNAL_W {
                let pixel = v.back[y * INTERNAL_W + x];
                let raw = pack_rgb(
                    fb.format,
                    (pixel >> 16) as u8,
                    (pixel >> 8) as u8,
                    pixel as u8,
                );
                let px = c.origin_x + (16 + x as u32) * scale;
                for dy in 0..scale {
                    for dx in 0..scale {
                        put_pixel_mmio(fb, px + dx, py + dy, raw);
                    }
                }
            }
        }
        if let Some((x, y)) = c.pointer {
            for row in y / 12..=(y + 11) / 12 {
                if row == (64 + v.row) / 12 {
                    for col in x / 8..=(x + 7) / 8 {
                        c.paint_arrow(fb, row, col);
                    }
                }
            }
        }
        v.row = end;
        if end == INTERNAL_H {
            core::mem::swap(&mut v.front, &mut v.back);
            v.frame = v.frame.wrapping_add(1);
            v.counts[v.latched.preset as usize] =
                v.counts[v.latched.preset as usize].saturating_add(1);
            v.row = 0;
        }
    }
    pub(super) fn draw_visual(&self, c: &mut WorkstationConsole, d: &Dsp, t: AudioTiming) {
        let v = &self.visual;
        let index = v.patch.preset as usize;
        for y in 0..c.rows {
            c.fill_row_bg(y, BASE);
        }
        c.fill_row_bg(0, BLACK);
        let mut line = StackStr::<128>::new();
        let _ = write!(
            line,
            "#!   LEVIATHAN   /   VISUALS      {}     BPM {}.{}     PAT {:X}     XR {}    LATE {}",
            if d.playing() { "RUN" } else { "OFF" },
            d.bpm_tenths() / 10,
            d.bpm_tenths() % 10,
            d.active_pattern(),
            t.xruns.unwrap_or(0),
            t.deadline_misses.unwrap_or(0)
        );
        c.put_str(0, 1, c.cols - 1, line.as_str(), ICE, BLACK);
        for (i, name) in NAMES.iter().enumerate() {
            let x = 2 + i * 16;
            let bg = if index == i { SELECT } else { BAR };
            c.put_span_bg(2, x, 14, bg);
            line.clear();
            let _ = write!(line, " {}  {}", i + 1, name);
            c.put_str(2, x, 14, line.as_str(), WHITE, bg);
        }
        c.put_str(
            2,
            51,
            12,
            if d.playing() {
                "   PAUSE    "
            } else {
                "    PLAY    "
            },
            BLACK,
            SAGE,
        );
        c.put_str(2, c.cols - 13, 12, "  ESC BACK  ", WHITE, BAR);
        c.put_str(
            4,
            2,
            60,
            [
                "GYRE     /   Feedback field",
                "SCOPE    /   Lane envelopes",
                "FX RIBBON    /   Lane levels and send glow",
            ][index],
            SAND,
            BASE,
        );
        let width = c.cols - 68;
        for (i, name) in CONTROL.iter().enumerate() {
            let y = 5 + i * 3;
            let on = v.patch.enabled(i);
            let pct = v.patch.sliders_pct[i] as usize;
            c.put_str(y, 66, 14, name, if on { WHITE } else { FAINT }, BASE);
            line.clear();
            if on {
                let _ = write!(line, "{:3}%", pct);
            } else {
                let _ = write!(line, "  --");
            }
            c.put_str(
                y,
                c.cols - 6,
                4,
                line.as_str(),
                if on { ICE } else { FAINT },
                BASE,
            );
            c.put_span_bg(y + 1, 66, width, if on { BAR } else { SIDE });
            if on {
                let n = (width - 1) * pct / 100;
                c.put_span_bg(y + 1, 66, n, SELECT);
                c.put_span_bg(y + 1, 66 + n, 1, SAND);
            }
        }
        c.put_str(20,2,95,"1 / 2 / 3   preset       Space   transport       Drag   adjust       Right-click   reset",DIM,BASE);
        c.put_str(21, 2, c.cols - 2, self.msg, SAND, BASE);
        self.draw_meters(c, d, 23);
        if c.rows >= 36 {
            c.put_str(
                26,
                2,
                78,
                "LANE ACTIVITY     /     Post-fader stems",
                ICE,
                BASE,
            );
            for l in 0..8 {
                let x = 2 + l * ((c.cols - 4) / 8);
                c.put_str(
                    35,
                    x,
                    10,
                    MACHINE_SPECS[d.lane_patch(l).machine as usize].badge,
                    WHITE,
                    BASE,
                );
                for j in 0..6 {
                    c.put_span_bg(
                        33 - j,
                        x,
                        9,
                        if v.signal.levels[l] as usize > j * 42 {
                            if j >= 5 {
                                SAND
                            } else {
                                SAGE
                            }
                        } else {
                            SIDE
                        },
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slices_match_whole_frame_and_respond_to_sound() {
        let mut outputs = Vec::new();
        let previous = alloc::vec![0;PIXELS];
        let mut sliced = previous.clone();
        let signal = Signal {
            levels: [180, 36, 20, 84, 54, 10, 99, 200],
            send: 64,
            kick: 180,
            ..Default::default()
        };
        for preset in PRESETS {
            let patch = Patch {
                preset,
                ..Default::default()
            };
            let mut full = previous.clone();
            render::rows(10, signal, patch, &previous, &mut full, 0, INTERNAL_H);
            for y in (0..INTERNAL_H).step_by(4) {
                render::rows(10, signal, patch, &previous, &mut sliced, y, y + 4);
            }
            assert!(sliced == full);
            render::rows(
                10,
                Signal::default(),
                patch,
                &previous,
                &mut sliced,
                0,
                INTERNAL_H,
            );
            assert!(sliced != full);
            assert!(!outputs.contains(&full));
            outputs.push(full);
        }
    }
    #[test]
    fn pointer_controls_are_modal_and_preserve_roll() {
        let mut ed = Editor::default();
        let mut c = WorkstationConsole::new(None);
        c.cols = 116;
        c.rows = 40;
        let mut d = Dsp::new_boot_demo();
        let mut disk = crate::fat_fs::MemFatVolume::new();
        ed.prepare_visuals(&c);
        for key in [F3, Char(b'8'), Char(b'#')] {
            ed.input(key, &mut d, &mut disk, &mut c);
        }
        assert!(ed.visual.open);
        let note = d.patterns[0].lanes[0][0];
        ed.input(Char(b'z'), &mut d, &mut disk, &mut c);
        assert_eq!(d.patterns[0].lanes[0][0], note);
        ed.visual_pointer(&mut c, &mut d, 66, 6, true, 1);
        ed.visual_pointer(&mut c, &mut d, 115, 6, false, 1);
        assert_eq!(ed.visual.patch.sliders_pct[0], 100);
        ed.visual_pointer(&mut c, &mut d, 110, 6, false, 0);
        ed.visual_pointer(&mut c, &mut d, 110, 6, true, 2);
        assert_eq!(ed.visual.patch.sliders_pct, DEFAULT);
        ed.input(Escape, &mut d, &mut disk, &mut c);
        assert!(!ed.visual.open && ed.roll.is_some());
    }
}
