// SPDX-License-Identifier: BSD-3-Clause
//! Reversible tracker edits. Captures only fields the editor changes, never
//! synthesized audio, transport state, disk contents or recorder buffers.
use super::*;
use crate::dsp_engine::automation::{Bank, Curve};
use alloc::collections::VecDeque;
use core::mem::swap;

const LIMIT: usize = 32;
// A bank clear costs sixteen pattern buffers. Bound retained bulk data
// separately so a long session still leaves room for the 24 MiB recorder.
const PATTERN_LIMIT: usize = 32;

#[derive(Debug)]
pub(super) struct PatternData {
    pub(super) curves: Bank,
    notes: Vec<NoteCell>,
    automation: Vec<AutomationRow>,
    rate: PlaybackRate,
    swing: f32,
}

impl PatternData {
    pub(super) fn capture_full(d: &Dsp, p: usize) -> Self {
        Self {
            curves: d.curves[p].clone(),
            ..Self::capture(&d.patterns[p])
        }
    }
    pub(super) fn capture(p: &leviathan_core::Pattern) -> Self {
        let mut notes = Vec::with_capacity(p.lanes.len() * 16);
        for lane in &p.lanes {
            notes.extend_from_slice(&lane[..16]);
        }
        Self {
            curves: Default::default(),
            notes,
            automation: p.automation[..16].to_vec(),
            rate: p.rate,
            swing: p.swing,
        }
    }

    pub(super) fn paste(&self, p: &mut leviathan_core::Pattern) {
        for (lane, notes) in p.lanes.iter_mut().zip(self.notes.chunks_exact(16)) {
            lane[..16].copy_from_slice(notes);
        }
        p.automation[..16].copy_from_slice(&self.automation);
        p.rate = self.rate;
        p.swing = self.swing;
    }

    fn matches(&self, p: &leviathan_core::Pattern) -> bool {
        self.rate == p.rate
            && self.swing == p.swing
            && self.automation == p.automation[..16]
            && p.lanes
                .iter()
                .zip(self.notes.chunks_exact(16))
                .all(|(lane, notes)| &lane[..16] == notes)
    }

    fn exchange(&mut self, p: &mut leviathan_core::Pattern) {
        for (lane, notes) in p.lanes.iter_mut().zip(self.notes.chunks_exact_mut(16)) {
            lane[..16].swap_with_slice(notes);
        }
        p.automation[..16].swap_with_slice(&mut self.automation);
        swap(&mut self.rate, &mut p.rate);
        swap(&mut self.swing, &mut p.swing);
    }
}

#[derive(Debug)]
pub(super) enum Value {
    Curve(usize, Curve),
    Note(NoteCell),
    Block(block::Block),
    Timing(PlaybackRate, f32),
    Patch(leviathan_dsp::LanePatch),
    Level(i32),
    Fx(crate::dsp_engine::fx::Settings),
    Mix(desk::Control, i32),
    Audible(bool),
    Tempo(u32),
    Order(Vec<u8>),
    Patterns {
        first: usize,
        data: Vec<PatternData>,
        order: Option<Vec<u8>>,
    },
}

type Cursor = (usize, usize, usize);

impl Value {
    fn weight(&self) -> usize {
        match self {
            Self::Block(_) => 1,
            Self::Patterns { data, .. } => data.len(),
            _ => 0,
        }
    }

    fn changed(&self, d: &Dsp, (p, l, r): Cursor) -> bool {
        let pat = &d.patterns[p];
        match self {
            Self::Block(b) => b.changed(pat),
            Self::Curve(k, v) => *v != d.curves[p].get(l, *k),
            Self::Note(n) => *n != pat.lanes[l][r],
            Self::Timing(rate, swing) => *rate != pat.rate || *swing != pat.swing,
            Self::Patch(patch) => *patch != d.lane_patch(l),
            Self::Fx(v) => *v != d.fx,
            Self::Mix(field, v) => *v != field.get(d.lane_snapshot(l).unwrap()),
            Self::Level(v) => *v != d.lane_snapshot(l).unwrap().level_millis,
            Self::Audible(v) => *v != (d.audible_mask() & (1 << l) != 0),
            Self::Tempo(v) => *v != d.bpm_tenths(),
            Self::Order(v) => v != d.order(),
            Self::Patterns { first, data, order } => {
                order.as_deref().is_some_and(|o| o != d.order())
                    || data
                        .iter()
                        .zip(&d.patterns[*first..])
                        .enumerate()
                        .any(|(i, (old, pat))| {
                            old.curves != d.curves[*first + i] || !old.matches(pat)
                        })
            }
        }
    }

    fn exchange(&mut self, d: &mut Dsp, (p, l, r): Cursor) {
        fn exchange_order(d: &mut Dsp, saved: &mut Vec<u8>) {
            let current = d.order().to_vec();
            d.set_chain_entries(saved);
            *saved = current;
        }
        match self {
            Self::Block(b) => b.exchange(&mut d.patterns[p]),
            Self::Curve(k, v) => {
                let old = d.curves[p].get(l, *k);
                d.curves[p].set(l, *k, *v);
                *v = old;
            }
            Self::Note(n) => swap(n, &mut d.patterns[p].lanes[l][r]),
            Self::Timing(rate, swing) => {
                swap(rate, &mut d.patterns[p].rate);
                swap(swing, &mut d.patterns[p].swing);
                d.player.invalidate_pattern_timing(p);
            }
            Self::Patch(patch) => {
                let current = d.lane_patch(l);
                d.replace_lane_patch(l, *patch);
                *patch = current;
            }
            Self::Fx(v) => {
                let old = d.fx;
                d.set_fx(*v);
                *v = old;
            }
            Self::Mix(field, v) => {
                let current = field.get(d.lane_snapshot(l).unwrap());
                field.set(d, l, *v);
                *v = current;
            }
            Self::Level(v) => {
                let old = d.lane_snapshot(l).unwrap().level_millis;
                d.set_lane_level_millis(l, *v);
                *v = old;
            }
            Self::Audible(v) => {
                let old = d.audible_mask() & (1 << l) != 0;
                d.set_lane_audible(l, *v);
                *v = old;
            }
            Self::Tempo(v) => {
                let old = d.bpm_tenths();
                d.set_bpm_tenths(*v);
                *v = old;
            }
            Self::Order(saved) => exchange_order(d, saved),
            Self::Patterns { first, data, order } => {
                if let Some(saved) = order {
                    d.set_playing(false);
                    exchange_order(d, saved);
                }
                for (i, old) in data.iter_mut().enumerate() {
                    swap(&mut old.curves, &mut d.curves[*first + i]);
                    old.exchange(&mut d.patterns[*first + i]);
                    d.player.invalidate_pattern_timing(*first + i);
                }
            }
        }
    }
}

#[derive(Debug)]
struct Edit {
    before: Cursor,
    after: Cursor,
    value: Value,
}

#[derive(Debug, Default)]
pub(super) struct History {
    edits: VecDeque<Edit>,
    // Entries before this position contain the old value, the rest contain redo values.
    position: usize,
}

impl History {
    pub(super) fn counts(&self) -> (usize, usize) {
        (self.position, self.edits.len() - self.position)
    }
}

impl Editor {
    fn cursor(&self) -> Cursor {
        (self.pat, self.lane, self.row)
    }

    pub(super) fn before_edit(&self, key: ConsoleKey, d: &Dsp) -> Option<Value> {
        let (p, l, r) = self.cursor();
        let pat = &d.patterns[p];
        Some(match key {
            F7 => Value::Audible(d.audible_mask() & (1 << l) != 0),
            F10 if self.clipboard.is_none() => return None,
            F8 | F10 | F12 => {
                let all = key == F12;
                let range = if all { 0..BOOT_PATTERN_COUNT } else { p..p + 1 };
                Value::Patterns {
                    first: range.start,
                    data: range.map(|i| PatternData::capture_full(d, i)).collect(),
                    order: all.then(|| d.order().to_vec()),
                }
            }
            Char(b'i' | b'o') => Value::Tempo(d.bpm_tenths()),
            Char(b'-' | b'=') if matches!(self.field, 4 | 5) => Value::Timing(pat.rate, pat.swing),
            Char(b'-' | b'=') if self.field == 6 => {
                Value::Level(d.lane_snapshot(l).unwrap().level_millis)
            }
            Delete | Backspace | Char(b'9' | b'-' | b'=') => Value::Note(pat.lanes[l][r]),
            Char(ch) if NOTES.contains(&ch) => Value::Note(pat.lanes[l][r]),
            _ => return None,
        })
    }

    pub(super) fn remember(&mut self, d: &Dsp, before: Cursor, value: Value) {
        if !value.changed(d, before) {
            return;
        }
        let after = self.cursor();
        let h = &mut self.history;
        h.edits.truncate(h.position);
        let mut weight = value.weight() + h.edits.iter().map(|e| e.value.weight()).sum::<usize>();
        while h.edits.len() >= LIMIT || weight > PATTERN_LIMIT {
            weight -= h.edits.pop_front().unwrap().value.weight();
        }
        h.edits.push_back(Edit {
            before,
            after,
            value,
        });
        h.position = h.edits.len();
    }

    pub(super) fn history_step(&mut self, d: &mut Dsp, redo: bool) {
        let h = &mut self.history;
        let index = if redo {
            h.position
        } else {
            h.position.wrapping_sub(1)
        };
        let Some(edit) = h.edits.get_mut(index) else {
            self.msg = if redo {
                "Nothing to redo"
            } else {
                "Nothing to undo"
            };
            return;
        };
        edit.value.exchange(d, edit.before);
        if let Value::Curve(k, _) = &edit.value {
            self.param = *k;
        }
        h.position = index + usize::from(redo);
        (self.pat, self.lane, self.row) = if redo { edit.after } else { edit.before };
        self.msg = if redo { "Redone" } else { "Undone" };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat_fs::MemFatVolume;
    const UNDO: ConsoleKey = Char(b'a');
    const REDO: ConsoleKey = Char(b'f');

    struct Session {
        editor: Editor,
        dsp: Dsp,
        disk: MemFatVolume,
        console: WorkstationConsole,
    }

    impl Session {
        fn new() -> Self {
            let mut s = Self {
                editor: Editor::default(),
                dsp: Dsp::new_boot_demo(),
                disk: MemFatVolume::new(),
                console: WorkstationConsole::new(None),
            };
            s.press(&[F3]);
            s
        }

        fn press(&mut self, keys: &[ConsoleKey]) {
            for &key in keys {
                assert!(self
                    .editor
                    .input(key, &mut self.dsp, &mut self.disk, &mut self.console));
            }
        }
    }

    impl Session {
        fn point(&mut self, col: usize, row: usize, left: bool, right: bool) {
            let (x, y) = self
                .console
                .pointer
                .unwrap_or((self.console.cols * 4, self.console.rows * 6));
            self.editor.pointer(
                &mut self.console,
                &mut self.dsp,
                (col * 8 + 4) as i32 - x as i32,
                (row * 12 + 6) as i32 - y as i32,
                left,
                right,
            );
        }
        fn click(&mut self, col: usize, row: usize) {
            self.point(col, row, true, false);
            self.point(col, row, false, false);
            if let Some(key) = self.editor.take_file_key() {
                self.press(&[key]);
            }
        }
    }

    #[test]
    fn navigation_keeps_cursor_transport_and_editor_guards() {
        let mut s = Session::new();
        s.console.cols = 116;
        s.console.rows = 40;
        s.editor.prepare_visuals(&s.console);
        s.dsp.set_playing(false);
        s.press(&[Down, Right, Char(b':'), Right, Enter]);
        assert!(s.editor.roll.is_some());
        s.click(15, 0);
        s.click(32, 6);
        assert_eq!(s.editor.pat, 1);
        assert!(!s.dsp.playing());
        s.press(&[F5]);
        assert!(s.dsp.playing());
        s.click(68, 0);
        assert!(s.editor.shell.dashboard());
        s.click(47, 0);
        assert!(s.editor.desk.open);
        s.click(53, 0);
        assert!(s.editor.desk.rack);
        s.click(60, 0);
        assert!(s.editor.visual.open);
        s.click(74, 0);
        assert!(s.editor.shell.dashboard() && !s.editor.visual.open);
        s.press(&[Escape]);
        assert!(s.editor.roll.is_some() && s.dsp.playing());
        assert_eq!((s.editor.pat, s.editor.lane, s.editor.row), (1, 1, 1));
        s.click(91, 0);
        assert!(!s.dsp.playing());
        s.click(68, 0);
        assert!(s.editor.files.open);
        s.click(24, 0);
        assert!(!s.editor.browsing() && s.editor.roll.is_none());
        s.press(&[Enter]);
        s.click(15, 0);
        assert!(s.editor.tempo.is_some() && !s.editor.shell.dashboard());
        s.press(&[Escape]);
        s.click(15, 0);
        let note = s.dsp.patterns[1].lanes[1][4];
        s.click(34, 29);
        assert!(s.editor.roll.is_some());
        assert_eq!((s.editor.lane, s.editor.row), (1, 4));
        assert_eq!(s.dsp.patterns[1].lanes[1][4], note);
        s.click(41, 0);
        let old = s.dsp.lane_patch(1);
        s.click(37, 27);
        assert_ne!(s.dsp.lane_patch(1), old);
        s.click(47, 0);
        assert!(s.editor.picker.is_some() && !s.editor.desk.open);
        s.press(&[Escape]);
        assert_eq!(s.dsp.lane_patch(1), old);
    }
    #[test]
    fn automation_drag_erase_and_pattern_history() {
        let mut s = Session::new();
        s.console.cols = 116;
        s.console.rows = 40;
        s.press(&[Char(b'8')]);
        for k in 0..8 {
            s.click(14 * k + 2, 26);
            s.point(6, 36, true, false);
            s.point(96, 28, true, false);
            s.point(96, 28, false, false);
            let c = s.dsp.curves[0].get(0, k);
            assert!(c.points.windows(2).all(|w| w[0] < w[1]));
            s.press(&[UNDO]);
            assert_eq!(s.dsp.curves[0].get(0, k), Curve::default());
            s.press(&[REDO]);
            s.point(30, 32, false, true);
            s.point(30, 32, false, false);
            assert_eq!(s.dsp.curves[0].get(0, k).points[4], 255);
            s.press(&[UNDO]);
            assert_eq!(s.dsp.curves[0].get(0, k), c);
        }
        s.press(&[Char(b'8'), F9, PageDown, F10]);
        assert_eq!(s.dsp.curves[0], s.dsp.curves[1]);
        s.press(&[UNDO]);
        assert!(!s.dsp.curves[1].active());
    }
    #[test]
    fn mixer_gestures_are_lane_local_and_undoable() {
        let mut s = Session::new();
        s.console.cols = 116;
        s.console.rows = 40;
        let snapshot = |s: &Session, l| s.dsp.lane_snapshot(l).unwrap();
        let untouched = snapshot(&s, 1);
        let original = snapshot(&s, 0);
        s.click(84, 22);
        assert!(s.editor.desk.open);
        s.point(8, 33, true, false);
        s.point(22, 27, true, false);
        s.point(62, 4, true, false);
        s.point(62, 4, false, false);
        assert_eq!(snapshot(&s, 0).level_millis, 1250);
        assert_eq!(snapshot(&s, 1), untouched);
        assert_eq!(s.editor.history.counts(), (1, 0));
        s.press(&[UNDO]);
        assert_eq!(snapshot(&s, 0), original);
        s.press(&[REDO]);
        s.click(2, 6);
        s.click(14, 9);
        s.click(8, 12);
        s.click(8, 34);
        let edited = snapshot(&s, 0);
        assert_eq!(
            (
                edited.pan_millis,
                edited.delay_send_millis,
                edited.fx_send_millis,
                edited.audible
            ),
            (-1000, 1000, 500, false)
        );
        s.press(&[UNDO; 5]);
        assert_eq!(snapshot(&s, 0), original);
        s.press(&[REDO; 5]);
        assert_eq!(snapshot(&s, 0), edited);
        for row in [6, 9, 12, 22] {
            s.point(8, row, false, true);
            s.point(8, row, false, false);
        }
        let reset = snapshot(&s, 0);
        assert_eq!(
            (
                reset.level_millis,
                reset.pan_millis,
                reset.delay_send_millis,
                reset.fx_send_millis
            ),
            (1000, 0, 0, 0)
        );
        assert!(!reset.audible);
        assert_eq!(snapshot(&s, 1), untouched);
    }

    #[test]
    fn mixer_compact_all_strips_and_roll_return() {
        let mut s = Session::new();
        s.console.cols = 64;
        s.console.rows = 22;
        s.press(&[Char(b'8')]);
        s.click(16, 0);
        for lane in 0..8 {
            let x = 8 * lane;
            s.click(x + 6, 5);
            s.click(x + 3, 7);
            s.click(x + 6, 9);
            s.click(x + 3, 17);
            s.click(x + 3, 18);
            let st = s.dsp.lane_snapshot(lane).unwrap();
            assert_eq!(
                (
                    st.pan_millis,
                    st.delay_send_millis,
                    st.fx_send_millis,
                    st.level_millis,
                    st.audible
                ),
                (1000, 500, 1000, 0, false)
            );
        }
        s.editor
            .draw(&mut s.console, &s.dsp, AudioTiming::default());
        s.press(&[Up, Tab, Down, Char(b'm'), Escape]);
        assert!(!s.editor.browsing());
        assert!(s.editor.roll.is_some());
        let last = s.dsp.lane_snapshot(7).unwrap();
        assert_eq!(
            (last.level_millis, last.pan_millis, last.audible),
            (10, 990, true)
        );
    }

    #[test]
    fn rack_drag_history_bypass_and_mixer_sends() {
        let mut s = Session::new();
        s.console.cols = 116;
        s.console.rows = 40;
        s.press(&[Char(b'!')]);
        s.click(44, 1);
        assert!(s.editor.desk.rack);
        let old = s.dsp.fx;
        s.point(16, 23, true, false);
        s.point(110, 34, true, false);
        s.point(110, 34, false, false);
        assert_eq!(s.dsp.fx.values[5], 12);
        s.click(16, 1);
        assert_eq!(s.dsp.fx, old);
        s.click(24, 1);
        assert_eq!(s.dsp.fx.values[5], 12);
        s.click(51, 21);
        assert!(!s.dsp.fx.on(2));
        assert_eq!(s.dsp.fx.values[5], 12);
        s.click(47, 14);
        s.click(51, 6);
        assert!(!s.dsp.fx.on(0));
        assert_eq!(s.dsp.lane_snapshot(0).unwrap().delay_send_millis, 1000);
        s.click(44, 1);
        assert!(!s.editor.desk.rack);
        s.click(2, 9);
        assert_eq!(s.dsp.lane_snapshot(0).unwrap().delay_send_millis, 0);
    }
    #[test]
    fn rack_modules_change_rendered_audio() {
        for (x, y) in [(30, 11), (98, 8), (43, 23), (95, 32)] {
            let mut s = Session::new();
            let mut reference = Session::new();
            s.console.cols = 116;
            s.console.rows = 40;
            s.press(&[Char(b'!'), Char(b'x')]);
            s.click(x, y);
            if y == 32 {
                s.click(92, 26);
            }
            s.dsp.set_playing(true);
            reference.dsp.set_playing(true);
            let mut a = [[0; 2]; crate::hda::HDA_QUANTUM_FRAMES];
            let mut b = a;
            assert!(
                (0..256).any(|_| {
                    s.dsp.render_quantum(None, &mut a, None);
                    reference.dsp.render_quantum(None, &mut b, None);
                    a != b
                }),
                "rack {x},{y}"
            );
        }
    }
    #[test]
    fn mixer_send_changes_rendered_audio() {
        for row in [9, 12] {
            let mut s = Session::new();
            let mut reference = Session::new();
            s.console.cols = 116;
            s.console.rows = 40;
            s.press(&[Char(b'!')]);
            s.click(14, row);
            s.dsp.set_playing(true);
            reference.dsp.set_playing(true);
            let mut a = [[0; 2]; crate::hda::HDA_QUANTUM_FRAMES];
            let mut b = a;
            let mut changed = false;
            for _ in 0..256 {
                s.dsp.render_quantum(None, &mut a, None);
                reference.dsp.render_quantum(None, &mut b, None);
                if a != b {
                    changed = true;
                    break;
                }
            }
            assert!(changed, "No audible DSP change for send row {row}");
        }
    }

    #[test]
    fn sliders_capture_drag_and_commit_one_exact_patch() {
        let mut s = Session::new();
        s.console.cols = 116;
        s.console.rows = 40;
        let mut old = s.dsp.lane_patch(0);
        old.params[2] = 0.123456;
        s.dsp.replace_lane_patch(0, old);
        let pattern = PatternData::capture(&s.dsp.patterns[0]);
        s.click(5, 3);
        s.point(19, 27, true, false);
        assert_eq!(s.dsp.lane_patch(0).params[0], 0.);
        s.point(101, 30, true, false);
        s.point(101, 30, false, false);
        assert_eq!(s.dsp.lane_patch(0).params[0], 1.);
        assert_eq!(s.dsp.lane_patch(0).params[7], old.params[7]);
        s.click(42, 27);
        let edited = s.dsp.lane_patch(0);
        assert_eq!(edited.params[1], 0.34);
        assert_eq!(edited.params[2], old.params[2]);
        s.press(&[Down, Char(b'6')]);
        s.click(108, 36);
        assert_eq!(s.editor.history.counts(), (1, 0));
        assert_eq!(s.dsp.lane_patch(0), edited);
        s.press(&[UNDO]);
        assert_eq!(s.dsp.lane_patch(0), old);
        s.press(&[REDO]);
        assert_eq!(s.dsp.lane_patch(0), edited);
        assert!(pattern.matches(&s.dsp.patterns[0]));
    }

    #[test]
    fn compact_preview_reset_revert_and_cancel() {
        let mut s = Session::new();
        s.console.cols = 64;
        s.console.rows = 22;
        let old = s.dsp.lane_patch(0);
        s.press(&[Char(b'?'), End]);
        s.click(60, 2);
        s.editor
            .draw(&mut s.console, &s.dsp, AudioTiming::default());
        s.click(60, 12);
        assert_eq!(s.dsp.lane_patch(0).params[7], 1.);
        s.point(60, 12, false, true);
        s.point(60, 12, false, false);
        assert_eq!(
            s.dsp.lane_patch(0),
            leviathan_dsp::LanePatch::for_machine_with_calibration(MACHINE_SPECS[37].kind)
        );
        s.click(6, 18);
        assert_eq!(s.dsp.lane_patch(0), old);
        s.click(19, 6);
        s.press(&[Escape]);
        assert_eq!(s.dsp.lane_patch(0), old);
        assert_eq!(s.editor.history.counts(), (0, 0));
    }

    #[test]
    fn live_control_changes_pcm_before_apply() {
        let mut s = Session::new();
        let mut reference = Session::new();
        s.dsp.set_playing(false);
        reference.dsp.set_playing(false);
        s.console.cols = 116;
        s.console.rows = 40;
        let old = s.dsp.lane_patch(0);
        s.press(&[Char(b'?'), Char(b' ')]);
        reference.dsp.set_playing(true);
        s.click(62, 27);
        let mut a = [[0; 2]; crate::hda::HDA_QUANTUM_FRAMES];
        let mut b = a;
        for _ in 0..8 {
            s.dsp.render_quantum(None, &mut a, None);
            reference.dsp.render_quantum(None, &mut b, None);
        }
        assert_ne!(a, b);
        s.press(&[Escape]);
        assert_eq!(s.dsp.lane_patch(0), old);
        assert!(s.dsp.playing());
    }

    #[test]
    fn instrument_catalog_mouse_round_trip() {
        use leviathan_dsp::LanePatch;
        let mut s = Session::new();
        s.console.cols = 116;
        s.console.rows = 40;
        let mut old = s.dsp.lane_patch(1);
        old.params[0] = 0.123;
        s.dsp.replace_lane_patch(1, old);
        let mix = s.dsp.lane_channel(1);
        let pattern = PatternData::capture(&s.dsp.patterns[0]);
        s.click(20, 3);
        s.click(71, 23);
        s.click(96, 36);
        assert_eq!(s.editor.lane, 0);
        assert_eq!(s.dsp.lane_patch(1), old);
        assert_eq!(s.editor.history.counts(), (0, 0));
        for (i, spec) in MACHINE_SPECS.iter().enumerate() {
            s.click(20, 3);
            s.click(20 + 50 * (i / 19), 5 + i % 19);
            s.editor
                .draw(&mut s.console, &s.dsp, AudioTiming::default());
            assert_eq!(s.dsp.lane_patch(1), old);
            s.click(108, 36);
            let new = LanePatch::for_machine_with_calibration(spec.kind);
            assert_eq!(s.dsp.lane_patch(1), new);
            s.press(&[UNDO]);
            assert_eq!(s.dsp.lane_patch(1), old);
            s.press(&[REDO]);
            assert_eq!(s.dsp.lane_patch(1), new);
            assert_eq!(s.dsp.lane_channel(1), mix);
            assert!(pattern.matches(&s.dsp.patterns[0]));
            s.dsp.set_playing(true);
            s.dsp
                .render_quantum(None, &mut [[0; 2]; crate::hda::HDA_QUANTUM_FRAMES], None);
            s.dsp.set_playing(false);
            old = new;
        }
    }

    #[test]
    fn instruments_compact_paging_and_modal_keys() {
        let mut s = Session::new();
        s.console.cols = 64;
        s.console.rows = 22;
        s.press(&[Char(b'8'), Char(b'?'), Char(b'7'), Home, F12, F12]);
        s.editor
            .draw(&mut s.console, &s.dsp, AudioTiming::default());
        for _ in 0..3 {
            s.click(12, 18);
        }
        s.click(22, 9);
        s.click(56, 18);
        assert_eq!(s.dsp.lane_patch(7).machine, MACHINE_SPECS[37].kind);
        assert!(s.editor.roll.is_some());
        s.press(&[Char(b'?'), Enter, UNDO]);
        assert_eq!(s.dsp.lane_patch(7).machine, MACHINE_SPECS[0].kind);
        s.press(&[Char(b'?'), End, Escape, REDO]);
        assert_eq!(s.dsp.lane_patch(7).machine, MACHINE_SPECS[37].kind);
    }

    #[test]
    fn file_browser_cancel_corrupt_and_restore() {
        let mut s = Session::new();
        let level = |s: &Session| s.dsp.lane_snapshot(0).unwrap().level_millis;
        s.disk.write_file("/SONG00.LVT", b"bad").unwrap();
        s.disk.write_file("/OTHER.LVT", b"ignored").unwrap();
        s.disk.write_file("/TAKE01.WAV", b"audio").unwrap();
        assert_eq!(s.disk.tracker_files().unwrap().0.len(), 2);
        s.dsp.set_playing(true);
        s.click(95, 22);
        assert!(!s.editor.browsing());
        s.dsp.set_playing(false);
        s.click(95, 22);
        assert!(s.editor.browsing());
        s.click(80, 2);
        assert_eq!(s.disk.read_file("/SONG00.LVT", &mut [0; 3]), Ok(3));
        s.press(&[Escape, Char(b'<'), Char(b'`'), Char(b'3'), Enter, Enter]);
        assert!(s.editor.browsing());
        s.press(&[Escape, UNDO]);
        assert_eq!(level(&s), 780);
        s.press(&[REDO, Char(b'`'), Char(b'4'), Enter, Enter]);
        assert!(s.editor.browsing());
        s.click(5, 8);
        s.click(24, 7);
        s.click(90, 30);
        s.click(78, 30);
        assert!(s.editor.browsing());
        assert_eq!(level(&s), 730);
        s.press(&[Enter, Enter, UNDO]);
        assert!(!s.editor.browsing());
        assert_eq!(level(&s), 780);
    }

    #[test]
    fn paged_snapshot_and_full_directory() {
        let mut s = Session::new();
        for i in 0..63 {
            s.disk
                .write_file(&alloc::format!("/SONG{i:02}.LVT"), b"x")
                .unwrap();
        }
        s.console.cols = 64;
        s.console.rows = 22;
        s.click(60, 1);
        s.press(&[F2, F2]);
        assert_eq!(s.disk.tracker_files().unwrap().0.len(), 64);
        assert!(s.disk.read_file("/SONG64.LVT", &mut [0]).is_err());
        s.press(&[Home, PageDown, End, Enter, Enter]);
        assert!(!s.editor.browsing());
    }

    #[test]
    fn mixer_shortcuts_share_history_disk_and_pointer() {
        let mut s = Session::new();
        let level = |s: &Session, l| s.dsp.lane_snapshot(l).unwrap().level_millis;
        s.press(&[Char(b'<'), Right, Char(b'>')]);
        assert_eq!((level(&s, 0), level(&s, 1)), (730, 700));
        s.press(&[Char(b'a')]);
        assert_eq!(level(&s, 1), 650);
        s.press(&[Char(b'f'), Char(b'8')]);
        s.click(55, 22);
        assert_eq!(level(&s, 1), 650);
        s.click(61, 22);
        assert_eq!(level(&s, 1), 700);
        s.press(&[F2]);
        s.press(&[Char(b'<'); 30]);
        assert_eq!(level(&s, 1), 0);
        s.press(&[Char(b'>'); 30]);
        assert_eq!(level(&s, 1), 1250);
        s.press(&[F4, F4]);
        assert_eq!(level(&s, 1), 700);
    }

    #[test]
    fn mouse_grid_selection_and_erase_are_lane_local() {
        let mut s = Session::new();
        s.press(&[F12, F12]);
        s.console.cols = 116;
        s.click(20, 6);
        s.press(&[Char(b'z')]);
        s.point(34, 7, true, false);
        s.point(20, 6, true, false);
        s.point(20, 6, false, false);
        let area = s.editor.selection().unwrap();
        assert_eq!((area.width, area.height), (2, 2));
        s.point(20, 6, false, true);
        s.point(20, 6, false, false);
        assert!(s.editor.selection().is_none());
        assert!(!s.dsp.patterns[0].lanes[1][2].active);
        s.click(35, 22);
        assert_eq!(s.dsp.patterns[0].lanes[1][2].midi, 60);
        s.click(45, 22);
        assert!(!s.dsp.patterns[0].lanes[1][2].active);
    }

    #[test]
    fn mouse_roll_drag_commits_once_and_preserves_cell() {
        let mut s = Session::new();
        s.console.cols = 116;
        s.press(&[F12, F12, Char(b'z'), Home, Char(b']'), Char(b'=')]);
        let old = s.dsp.patterns[0].lanes[0][0];
        let count = s.editor.history.counts().0;
        s.click(5, 22);
        s.point(8, 13, true, false);
        s.point(14, 11, true, false);
        s.point(20, 8, true, false);
        assert_eq!(s.dsp.patterns[0].lanes[0][0], old);
        s.point(20, 8, false, false);
        let mut moved = old;
        moved.midi = 65;
        assert_eq!(s.dsp.patterns[0].lanes[0][2], moved);
        assert!(!s.dsp.patterns[0].lanes[0][0].active);
        assert_eq!(s.editor.history.counts().0, count + 1);
        s.press(&[Char(b'8'), UNDO]);
        assert_eq!(s.dsp.patterns[0].lanes[0][0], old);
        assert!(!s.dsp.patterns[0].lanes[0][2].active);
        s.press(&[REDO]);
        assert_eq!(s.dsp.patterns[0].lanes[0][2], moved);
    }

    #[test]
    fn mouse_roll_rejects_collisions_outside_drops_and_modal_edits() {
        let mut s = Session::new();
        s.console.cols = 116;
        s.press(&[F12, F12, Char(b'8')]);
        s.click(104, 5);
        assert_eq!(s.editor.lane, 1);
        s.click(8, 13);
        s.click(14, 10);
        let before = s.dsp.patterns[0].lanes[1];
        let count = s.editor.history.counts();
        s.point(8, 13, true, false);
        s.point(14, 11, false, false);
        s.point(8, 13, true, false);
        s.point(8, 21, false, false);
        s.point(8, 12, false, true);
        s.point(8, 12, false, false);
        s.point(8, 13, true, false);
        s.press(&[Enter]);
        s.point(26, 10, false, false);
        s.click(20, 10);
        s.press(&[Escape]);
        assert_eq!(s.editor.history.counts(), count);
        assert_eq!(s.dsp.patterns[0].lanes[1], before);
        s.click(20, 22);
        assert!(s.dsp.playing());
        s.click(20, 22);
        assert!(!s.dsp.playing());
    }

    #[test]
    fn piano_roll_shares_history_and_preserves_note_data() {
        let mut s = Session::new();
        s.press(&[
            F12,
            F12,
            Char(b'z'),
            Home,
            Char(b'='),
            Tab,
            Char(b'-'),
            Tab,
            Char(b'-'),
            Char(b']'),
            Char(b'='),
        ]);
        let old = s.dsp.patterns[0].lanes[0][0];
        let counts = s.editor.history.counts();
        s.press(&[Char(b'8'), Up, Up]);
        assert_eq!(s.editor.history.counts(), counts);
        s.press(&[Char(b'4'), Char(b'8')]);
        assert_eq!(s.editor.row, 1);
        let mut expected = old;
        expected.midi = 62;
        assert_eq!(s.dsp.patterns[0].lanes[0][0], expected);
        s.press(&[UNDO]);
        assert_eq!(s.editor.row, 0);
        assert_eq!(s.dsp.patterns[0].lanes[0][0], old);
        s.press(&[Char(b'8'), REDO, Home]);
        assert_eq!(s.editor.roll.as_ref().unwrap().pitch, 62);
        s.press(&[F2, Delete, F4, F4]);
        assert_eq!(s.dsp.patterns[0].lanes[0][0].midi, 62);
        assert_eq!(s.editor.history.counts(), (0, 0));
    }

    #[test]
    fn piano_roll_bounds_lanes_and_block_handoff() {
        let mut s = Session::new();
        s.press(&[F12, F12, Char(b'8'), PageUp, Left]);
        assert_eq!((s.editor.lane, s.editor.row), (7, 15));
        s.press(&[Up; 130]);
        s.press(&[Char(b'4')]);
        assert_eq!(s.dsp.patterns[0].lanes[7][15].midi, 127);
        assert_eq!(s.editor.row, 0);
        s.press(&[Down; 130]);
        s.press(&[PageDown, Char(b'4'), Home]);
        let note = s.dsp.patterns[0].lanes[0][0];
        assert!(note.active && note.midi == 0);
        s.press(&[Char(b'1'), F9, Char(b'8'), Right, F10]);
        assert!(s.editor.roll.is_none() && s.editor.selection().is_some());
        assert_eq!(s.dsp.patterns[0].lanes[0][1], note);
        s.press(&[Char(b'8'), Escape]);
        assert!(s.editor.visible() && s.editor.selection().is_none());
    }

    #[test]
    fn piano_roll_draw_and_transport_use_existing_player() {
        let mut s = Session::new();
        s.press(&[
            F12,
            F12,
            Char(b'z'),
            Home,
            Right,
            Char(b'x'),
            Home,
            Left,
            Char(b'8'),
            F5,
        ]);
        assert!(s.dsp.playing());
        let before = s.editor.history.counts();
        for width in [64, 100, 116] {
            s.console.cols = width;
            s.editor
                .draw(&mut s.console, &s.dsp, AudioTiming::default());
            let grid = &s.console.grid.back;
            assert_eq!(grid[13][7].ch, 0x88);
            assert_eq!(grid[11][7].ch, 0x8a);
            assert_eq!(grid[3][6].bg, SAGE);
        }
        s.press(&[Char(b'8')]);
        assert!(s.dsp.playing());
        s.press(&[Char(b' ')]);
        assert!(!s.dsp.playing());
        assert_eq!(before, s.editor.history.counts());
    }

    #[test]
    fn reverse_selection_cut_paste_and_history() {
        let mut s = Session::new();
        s.press(&[
            F12,
            F12,
            Char(b'z'),
            Char(b'x'),
            Home,
            Char(b']'),
            Char(b'='),
            Right,
            Down,
            Char(b'1'),
            Up,
            Left,
        ]);
        let n = s.dsp.patterns[0].lanes[0][0];
        assert!(n.lock.has_param(1));
        let area = s.editor.selection().unwrap();
        assert_eq!((area.width, area.height), (2, 2));
        // Selecting at the grid edge must not wrap to the opposite corner.
        s.press(&[Left, Up, Backspace]);
        assert!(!s.dsp.patterns[0].lanes[0][0].active);
        s.press(&[UNDO]);
        assert_eq!(s.dsp.patterns[0].lanes[0][0], n);
        s.press(&[REDO, PageDown, Right, Down, F10]);
        assert_eq!(s.dsp.patterns[1].lanes[1][1], n);
        assert_eq!(s.dsp.patterns[1].lanes[1][2].midi, 62);
        s.press(&[Char(b'/'), Char(b'-')]);
        assert_eq!(s.dsp.patterns[1].lanes[1][1], NoteCell { midi: 71, ..n });
        assert_eq!(s.dsp.patterns[1].lanes[2][1], NoteCell::default());
        s.press(&[UNDO, UNDO, UNDO]);
        assert!(!s.dsp.patterns[1].lanes[1][1].active);
        s.press(&[REDO, REDO, REDO]);
        assert_eq!(s.dsp.patterns[1].lanes[1][1], NoteCell { midi: 71, ..n });
    }

    #[test]
    fn graphite_block_keeps_cursor_distinct_from_selection() {
        let mut s = Session::new();
        s.press(&[F12, F12, Char(b'1'), Down, Right]);
        for cols in [64, 100, 116] {
            s.console.cols = cols;
            s.editor
                .draw(&mut s.console, &s.dsp, AudioTiming::default());
            let grid = &s.console.grid.back;
            let lane = 4 + grid_width(cols);
            assert_eq!(grid[4][4].bg, SELECT);
            assert_eq!(grid[4][4].fg, WHITE);
            assert_eq!(grid[5][lane].bg, SAND);
            assert_eq!(grid[5][lane].fg, BASE);
            assert_eq!(grid[3][lane].bg, SELECT);
        }
    }

    #[test]
    fn block_range_failures_are_atomic() {
        let mut s = Session::new();
        s.press(&[F12, F12, Char(b'z'), Char(b'x'), Home]);
        s.dsp.patterns[0].lanes[0][1].midi = 127;
        let old = PatternData::capture(&s.dsp.patterns[0]);
        let counts = s.editor.history.counts();
        s.press(&[Char(b'1'), Down, Right, Char(b'='), Char(b'/')]);
        assert!(old.matches(&s.dsp.patterns[0]));
        s.press(&[F9, End, F10, Home, Left, F10]);
        assert!(old.matches(&s.dsp.patterns[0]));
        assert_eq!(s.editor.history.counts(), counts);
        s.dsp.patterns[0].lanes[0][1].midi = 0;
        s.press(&[Right, Char(b'1'), Down, Char(b','), Char(b'-'), Escape]);
        assert_eq!(s.dsp.patterns[0].lanes[0][0].midi, 60);
        assert_eq!(s.editor.history.counts(), counts);
        assert!(s.editor.visible() && s.editor.selection().is_none());
    }

    #[test]
    fn block_paste_overlaps_and_preserves_automation() {
        let mut s = Session::new();
        s.press(&[F12, F12, Char(b'z'), Char(b'x'), Char(b'c'), Home]);
        s.dsp.patterns[0].automation[1].byte_word = 42;
        s.dsp.patterns[0].swing = 0.65;
        s.press(&[Char(b'1'), Down, F9, Down, F10]);
        let p = &s.dsp.patterns[0];
        assert_eq!(p.lanes[0][1].midi, 60);
        assert_eq!(p.lanes[0][2].midi, 62);
        assert_eq!(p.automation[1].byte_word, 42);
        assert_eq!(p.swing, 0.65);
        s.press(&[Delete, Right, F10]);
        assert_eq!(s.dsp.patterns[0].lanes[0][1], NoteCell::default());
        assert_eq!(s.dsp.patterns[0].lanes[1][1].midi, 60);
        s.press(&[Escape, F9, PageDown, F10]);
        assert_eq!(s.dsp.patterns[1].automation[1].byte_word, 42);
        assert_eq!(s.dsp.patterns[1].swing, 0.65);
    }

    #[test]
    fn branch_and_score_boundaries() {
        let mut s = Session::new();
        s.press(&[F12, F12, Right, Char(b'z'), Char(b'x'), Char(b'A')]);
        assert_eq!(s.editor.cursor(), (0, 1, 1));
        assert!(!s.dsp.patterns[0].lanes[1][1].active);
        // Empty delete, failed load, navigation, copy and save preserve redo.
        s.press(&[Delete, F4, F4, PageDown, F9, F2, Char(b'F')]);
        assert_eq!(s.editor.cursor(), (0, 1, 2));
        assert_eq!(s.dsp.patterns[0].lanes[1][1].midi, 62);
        s.press(&[UNDO, Char(b'c'), REDO]);
        assert_eq!(s.editor.msg, "Nothing to redo");
        assert_eq!(s.dsp.patterns[0].lanes[1][1].midi, 64);
        s.press(&[F4, F4, UNDO]);
        assert_eq!(s.editor.history.counts(), (0, 0));
        assert!(!s.dsp.patterns[0].lanes[1][1].active);
        assert!(s.dsp.patterns[0].lanes[1][0].active);
    }

    #[test]
    fn bank_clear_order_clipboard_and_timing() {
        let mut s = Session::new();
        let order = s.dsp.order().to_vec();
        s.press(&[F11, Delete, UNDO, REDO, Enter]);
        assert_eq!(s.dsp.order(), [10, 15]);
        s.press(&[UNDO]);
        assert_eq!(s.dsp.order(), order);
        s.press(&[REDO, PageDown, F9]);
        let clip = PatternData::capture(&s.dsp.patterns[1]);
        let original = PatternData::capture(&s.dsp.patterns[2]);
        s.press(&[PageDown, F10]);
        assert!(clip.matches(&s.dsp.patterns[2]));
        s.press(&[UNDO, F9, REDO]);
        assert!(clip.matches(&s.dsp.patterns[2]));
        s.press(&[UNDO]);
        assert!(original.matches(&s.dsp.patterns[2]));
        s.press(&[REDO, F8, F8, UNDO]);
        assert!(clip.matches(&s.dsp.patterns[2]));
        let bank: Vec<_> = s.dsp.patterns.iter().map(PatternData::capture).collect();
        s.press(&[F12, F12, UNDO]);
        assert_eq!(s.dsp.order(), [10, 15]);
        assert!(!s.dsp.playing());
        assert!(bank
            .iter()
            .zip(s.dsp.patterns.iter())
            .all(|(saved, p)| saved.matches(p)));
        s.press(&[REDO]);
        assert_eq!(s.dsp.order(), [0]);
        assert!(!s.dsp.patterns[2].lanes.iter().flatten().any(|n| n.active));
    }

    #[test]
    fn parameter_and_live_edits() {
        let mut s = Session::new();
        let bpm = s.dsp.bpm_tenths();
        let audible = s.dsp.audible_mask();
        let level = s.dsp.lane_snapshot(0).unwrap().level_millis;
        let before = PatternData::capture(&s.dsp.patterns[0]);
        s.press(&[
            F5,
            Char(b'-'),
            Tab,
            Char(b'-'),
            Tab,
            Char(b'-'),
            Tab,
            Char(b'='),
            Tab,
            Char(b'='),
            Tab,
            Char(b'='),
            Tab,
            Char(b'-'),
            F7,
            Enter,
            Char(b'9'),
            Char(b'7'),
            Enter,
        ]);
        let after = PatternData::capture(&s.dsp.patterns[0]);
        let count = s.editor.history.counts().0;
        assert!(count >= 7);
        s.press(&[UNDO; 10]);
        assert!(before.matches(&s.dsp.patterns[0]));
        assert_eq!(s.dsp.bpm_tenths(), bpm);
        assert_eq!(s.dsp.audible_mask(), audible);
        assert_eq!(s.dsp.lane_snapshot(0).unwrap().level_millis, level);
        s.press(&[REDO; 10]);
        assert_eq!(s.editor.history.counts(), (count, 0));
        assert!(after.matches(&s.dsp.patterns[0]));
        assert_eq!(s.dsp.bpm_tenths(), 970);
        assert_ne!(s.dsp.audible_mask(), audible);
        assert_ne!(s.dsp.lane_snapshot(0).unwrap().level_millis, level);
        assert!(s.dsp.playing());
    }

    #[test]
    fn edit_and_pattern_caps() {
        let mut s = Session::new();
        let start = s.dsp.bpm_tenths();
        s.press(&[Char(b'o'); LIMIT + 1]);
        s.press(&[UNDO; LIMIT + 1]);
        assert_eq!(s.editor.history.counts(), (0, LIMIT));
        assert_eq!(s.dsp.bpm_tenths(), start + 10);
        for _ in 0..4 {
            s.press(&[Char(b'x'), F12, F12]);
        }
        let retained: usize = s
            .editor
            .history
            .edits
            .iter()
            .map(|e| e.value.weight())
            .sum();
        assert_eq!(retained, PATTERN_LIMIT);
        s.press(&[UNDO]);
        assert!(s.dsp.patterns[0].lanes[0][0].active);
    }
}
