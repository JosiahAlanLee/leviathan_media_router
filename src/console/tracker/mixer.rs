// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use crate::router::LEVEL_MAX_MILLIS;

impl Editor {
    pub(super) fn bump_gain(&mut self, d: &mut Dsp, up: bool) {
        let old = d.lane_snapshot(self.lane).unwrap().level_millis;
        let next = (old + if up { 50 } else { -50 }).clamp(0, LEVEL_MAX_MILLIS);
        if old != next && d.set_lane_level_millis(self.lane, next) {
            self.remember(d, (self.pat, self.lane, self.row), Value::Level(old));
        }
    }

    pub(super) fn draw_mix(&self, c: &mut WorkstationConsole, d: &Dsp) {
        let row = if c.rows >= 24 { 23 } else { 2 };
        if row == 2 && (self.tempo.is_some() || self.order.is_some() || self.rec.active()) {
            return;
        }
        self.draw_meters(c, d, row);
    }
    pub(super) fn draw_meters(&self, c: &mut WorkstationConsole, d: &Dsp, row: usize) {
        c.fill_row_bg(row, SIDE);
        let mut line = StackStr::<64>::new();
        let width = (c.cols.saturating_sub(32) / 2).clamp(6, 22);
        let bg = SIDE;
        c.put_str(row, 1, 3, "MIX", ICE, bg);
        for ch in 0..2 {
            let x = 5 + ch * (width + 13);
            let (db, clip) = d.meter.reading(ch);
            c.put_str(
                row,
                x,
                1,
                if ch == 0 { "L" } else { "R" },
                COL_FG_PRIMARY,
                bg,
            );
            for i in 0..width {
                let threshold = -40 + ((i * 39) / (width - 1)) as i32;
                let lit = db.is_some_and(|v| v >= threshold);
                let color = if !lit {
                    BLACK
                } else if threshold >= -3 {
                    COL_FG_ERR
                } else if threshold >= -9 {
                    COL_FG_WARN
                } else {
                    SAGE
                };
                c.put_span_bg(row, x + 2 + i, 1, color);
            }
            line.clear();
            if let Some(db) = db {
                let _ = write!(line, "{db:3}");
            } else {
                let _ = write!(line, " --");
            }
            c.put_str(row, x + width + 3, 3, line.as_str(), COL_FG_PRIMARY, bg);
            c.put_str(
                row,
                x + width + 7,
                4,
                if clip { "CLIP" } else { "dBFS" },
                if clip { COL_FG_PRIMARY } else { DIM },
                if clip { COL_FG_ERR } else { bg },
            );
        }
        if self.desk.open {
            return;
        }
        let x = 5 + 2 * (width + 13);
        line.clear();
        let _ = write!(
            line,
            "OCT {} STEP {} LANE {} ROW {:02} COPY {}",
            4 + self.octave,
            [1, 2, 4, 8, 0][self.step],
            self.lane,
            self.row,
            self.copied.map_or('-', |i| b"0123456789ABCDEF"[i] as char)
        );
        if c.cols >= x + line.as_str().len() {
            c.put_str(row, x, 64, line.as_str(), ICE, bg);
        }
    }
}
