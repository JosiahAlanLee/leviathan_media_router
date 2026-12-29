// SPDX-License-Identifier: BSD-3-Clause
//! Cursor coordinates use the same unscaled 8 by 12 tile grid as hit testing.
use super::*;

impl WorkstationConsole {
    fn invalidate_arrow(&mut self) {
        if let Some((x, y)) = self.pointer {
            for row in y / 12..=(y + 11) / 12 {
                for col in x / 8..=(x + 7) / 8 {
                    if row < self.rows && col < self.cols {
                        self.grid.front[row][col] = Cell::UNPAINTED;
                    }
                }
            }
        }
    }

    pub fn hide_pointer(&mut self) {
        self.invalidate_arrow();
        self.pointer = None;
    }

    pub(super) fn move_pointer(&mut self, dx: i32, dy: i32) -> (usize, usize) {
        let w = self.cols * 8;
        let h = self.rows * 12;
        let (x, y) = self.pointer.unwrap_or((w / 2, h / 2));
        let x = x
            .saturating_add_signed(dx as isize)
            .min(w.saturating_sub(1));
        let y = y
            .saturating_add_signed(dy as isize)
            .min(h.saturating_sub(1));
        if self.pointer != Some((x, y)) {
            self.invalidate_arrow();
            self.pointer = Some((x, y));
            self.invalidate_arrow();
        }
        (x / 8, y / 12)
    }

    // Composite only the part of the arrow in this dirty tile. No VRAM reads
    // or unbounded framebuffer sweeps, even when dragging during playback.
    pub(super) fn paint_arrow(&self, fb: GopFbInfo, row: usize, col: usize) {
        let Some((x, y)) = self.pointer else { return };
        let (left, top) = (8 * col, 12 * row);
        if left >= x + 8 || top >= y + 12 || x >= left + 8 || y >= top + 12 {
            return;
        }
        const OUTER: [u8; 12] = [128, 192, 224, 240, 248, 252, 254, 255, 252, 222, 142, 6];
        const INNER: [u8; 12] = [0, 0, 64, 96, 112, 120, 124, 96, 80, 12, 4, 0];
        for py in top.max(y)..(top + 12).min(y + 12) {
            for px in left.max(x)..(left + 8).min(x + 8) {
                let mask = 128 >> (px - x);
                if OUTER[py - y] & mask == 0 {
                    continue;
                }
                let color = if INNER[py - y] & mask == 0 {
                    COL_BG_DARK
                } else {
                    COL_FG_PRIMARY
                };
                self.fill_rect_mmio(
                    fb,
                    self.origin_x + px as u32 * self.scale,
                    self.origin_y + py as u32 * self.scale,
                    self.scale,
                    self.scale,
                    self.palette[color as usize],
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn mouse_overlay_restores_pixels_at_both_scales() {
    use rnet_efi::uefi_ffi::GopPixelFormat;
    for (w, h) in [(800u32, 600u32), (1920, 1080)] {
        let mut pixels = alloc::vec![0u32;(w*h) as usize];
        let fb = GopFbInfo {
            fb_base_phys: pixels.as_mut_ptr() as u64,
            fb_size_bytes: pixels.len() * 4,
            width: w,
            height: h,
            stride_pixels: w,
            format: GopPixelFormat::Bgrx8,
        };
        let mut c = WorkstationConsole::new(Some(fb));
        while c.flush_dirty_to_gop(32) > 0 {}
        let baseline = pixels.clone();
        c.move_pointer(5, 6);
        assert!((1..=4).contains(&c.flush_dirty_to_gop(32)));
        assert!(pixels != baseline);
        assert_eq!(c.move_pointer(i32::MAX, i32::MAX), (c.cols - 1, c.rows - 1));
        assert!(c.flush_dirty_to_gop(32) <= 8);
        c.hide_pointer();
        while c.flush_dirty_to_gop(32) > 0 {}
        assert!(pixels == baseline);
    }
}
