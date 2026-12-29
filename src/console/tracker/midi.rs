// SPDX-License-Identifier: BSD-3-Clause
//! MIDI audition and explicit stopped-transport step entry share the grid cursor.
use super::*;

impl Editor {
    pub fn midi_available(&mut self, available: bool, c: &mut WorkstationConsole) {
        if self.midi_present != available {
            self.midi_present = available;
            self.midi_step = false;
            c.ui_dirty = true;
        }
    }
    pub(super) fn toggle_midi(&mut self, c: &mut WorkstationConsole, d: &mut Dsp) {
        self.midi_step = !self.midi_step;
        d.midi_silence();
        self.msg = if self.midi_step {
            "MIDI step entry when stopped. Playback is live only."
        } else {
            "MIDI live audition"
        };
        c.ui_dirty = true;
    }
    pub fn midi_input(
        &mut self,
        c: &mut WorkstationConsole,
        d: &mut Dsp,
        channel: u8,
        note: u8,
        velocity: u8,
    ) {
        if channel > 15
            || note > 127
            || !(1..=127).contains(&velocity)
            || !self.midi_present
            || !self.open
            || self.rec.active()
            || self.tempo.is_some()
            || self.order.is_some()
            || self.picker.is_some()
            || self.browsing()
            || self.desk.open
            || self.confirm.is_some()
            || self.anchor.is_some()
            || self.mouse.pressed()
        {
            return;
        }
        d.midi_on(self.lane, channel, note, velocity);
        c.ui_dirty = true;
        if self.visual.open {
            self.visual.midi = (note, velocity.saturating_mul(2));
        }
        if !self.shell.dashboard() && !self.visual.open && self.midi_step && !d.playing() {
            self.follow = false;
            let pos = (self.pat, self.lane, self.row);
            let cell = &mut d.patterns[self.pat].lanes[self.lane][self.row];
            let old = *cell;
            cell.active = true;
            cell.air = false;
            cell.midi = note;
            cell.velocity = velocity;
            if let Some(roll) = &mut self.roll {
                roll.focus(note);
            }
            self.advance();
            self.remember(d, pos, Value::Note(old));
            self.msg = "MIDI step entered";
        }
    }

    pub(super) fn draw_midi(&self, c: &mut WorkstationConsole, d: &Dsp) {
        if !self.midi_present || c.cols < 64 || c.rows <= 21 {
            return;
        }
        let mut line = StackStr::<24>::new();
        let mode = if self.midi_step && !d.playing() {
            "STEP"
        } else {
            "LIVE"
        };
        let _ = write!(line, " @ MIDI {} ", mode);
        if let Some(key) = d.midi_key() {
            let _ = write!(
                line,
                "{}{:2}",
                NAMES[(key % 12) as usize],
                i16::from(key / 12) - 1
            );
        }
        c.put_span_bg(21, c.cols - 18, 17, BAR);
        c.put_str(
            21,
            c.cols - 18,
            17,
            line.as_str(),
            if mode == "STEP" { SAND } else { ICE },
            BAR,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audition_does_not_run_transport_or_edit_and_off_matches_key() {
        let mut e = Editor::default();
        e.open = true;
        e.lane = 2;
        let mut c = WorkstationConsole::new(None);
        let mut d = Dsp::new_boot_demo();
        d.set_playing(false);
        let old = d.patterns[0].lanes[2][0];
        e.midi_available(true, &mut c);
        e.midi_input(&mut c, &mut d, 2, 67, 96);
        let mut pcm = [[0i16; 2]; crate::hda::HDA_QUANTUM_FRAMES];
        assert!((0..20).any(|_| {
            d.render_quantum(None, &mut pcm, None);
            pcm.iter().any(|&p| p != [0; 2])
        }));
        assert!(!d.playing());
        assert_eq!(d.patterns[0].lanes[2][0], old);
        assert_eq!(e.row, 0);
        e.midi_input(&mut c, &mut d, 3, 72, 90);
        d.midi_off(2, 67);
        d.midi_off(2, 72);
        assert_eq!(d.midi_key(), Some(72));
        d.midi_off(3, 72);
        assert_eq!(d.midi_key(), None);
        for _ in 0..375 {
            d.render_quantum(None, &mut pcm, None);
        }
        assert!(!d.midi_monitor());
    }
    #[test]
    fn step_entry_undo_roll_playback_and_dialog_guards() {
        let mut e = Editor::default();
        e.open = true;
        let mut c = WorkstationConsole::new(None);
        let mut d = Dsp::new_boot_demo();
        d.set_playing(false);
        let old = d.patterns[0].lanes[0][0];
        e.midi_available(true, &mut c);
        e.toggle_midi(&mut c, &mut d);
        e.roll_key(Char(b'8'), &mut d);
        e.midi_input(&mut c, &mut d, 0, 127, 111);
        let new = d.patterns[0].lanes[0][0];
        assert_eq!(
            (new.active, new.midi, new.velocity, e.row),
            (true, 127, 111, 1)
        );
        assert_eq!(new.lock, old.lock);
        e.history_step(&mut d, false);
        assert_eq!(d.patterns[0].lanes[0][0], old);
        e.history_step(&mut d, true);
        assert_eq!(d.patterns[0].lanes[0][0], new);
        let pos = e.row;
        d.set_playing(true);
        e.midi_input(&mut c, &mut d, 1, 43, 75);
        assert_eq!(e.row, pos);
        d.set_playing(false);
        e.confirm = Some(F12);
        e.midi_input(&mut c, &mut d, 1, 48, 75);
        assert_eq!(e.row, pos);
        e.confirm = None;
        e.midi_input(&mut c, &mut d, 16, 0, 0);
        assert_eq!(e.row, pos);
        d.midi_silence();
        assert!(!d.midi_monitor());
    }
}
