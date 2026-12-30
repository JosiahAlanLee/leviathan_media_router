// SPDX-License-Identifier: BSD-3-Clause
// Adapted from leviathan-visual-deck 0.2.0.

use super::{palette::*, trig::*, Patch, VisualPreset, INTERNAL_H, INTERNAL_W};
use crate::dsp_engine::visual::Signal;

pub(super) fn rows(
    frame: u32,
    tel: Signal,
    patch: Patch,
    prev_fb: &[u32],
    next_fb: &mut [u32],
    y_start: usize,
    y_end: usize,
) {
    let t = (frame & 0xff) as u8;
    let beat_ang = (tel.beat >> 8) as u8;

    let warp_amp: i32 =
        1 + ((patch.sliders_pct[0] as i32 * 14) / 100) + ((tel.level(2) as i32) >> 5);
    let decay_q8: u32 = 180 + ((patch.sliders_pct[1] as u32 * 72) / 100);
    let kick_pull: i32 = ((tel.kick as i32) * (patch.sliders_pct[2] as i32)) / (100 * 14);
    let zoom_q8: i32 = (253 - kick_pull).clamp(228, 255);
    let fx_gain_q8: u32 = ((patch.sliders_pct[3] as u32) * 255) / 100;

    let floor_luma: u32 = ((patch.sliders_pct[4] as u32) * 36) / 100;

    let over_flash: u32 = if tel.clip { 42 } else { 0 };
    let midi_boost: u32 = (tel.velocity as u32) >> 3;
    let midi_hue_rot: u8 = tel.note.wrapping_mul(7);

    let cx = (INTERNAL_W / 2) as i32;
    let cy = (INTERNAL_H / 2) as i32;

    for y in y_start..y_end {
        let row_off = y * INTERNAL_W;
        let dy = (y as i32) - cy;
        let y_sin = sin_q15(((y << 1) as u8).wrapping_add(t));

        for x in 0..INTERNAL_W {
            let idx = row_off + x;
            let px = match patch.preset {
                VisualPreset::GyreFeedback => {
                    let dx = (x as i32) - cx;
                    let x_cos = cos_q15(((x << 1) as u8).wrapping_add(beat_ang));
                    let wx = ((y_sin * warp_amp) >> 15) + ((dx * zoom_q8) >> 8) + cx;
                    let wy = ((x_cos * warp_amp) >> 15) + ((dy * zoom_q8) >> 8) + cy;

                    let sx = wx.clamp(0, (INTERNAL_W - 1) as i32) as usize;
                    let sy = wy.clamp(0, (INTERNAL_H - 1) as i32) as usize;

                    let fb_r = rgb_red(prev_fb[sy * INTERNAL_W + sx]);
                    let fb_g = rgb_green(prev_fb[sy * INTERNAL_W + sx]);
                    let fb_b = rgb_blue(prev_fb[sy * INTERNAL_W + sx]);

                    let seed = ((x ^ y) as u8).wrapping_add(t).wrapping_add(midi_hue_rot);
                    let osc = ((sin_q15(seed) + 32768) >> 9) as u32;
                    let fx_drive =
                        (((tel.send as u32 + tel.drive as u32) * fx_gain_q8) >> 10).min(64);

                    let r = ((fb_r * decay_q8) >> 8)
                        + (((tel.level(0) as u32) * osc) >> 10)
                        + over_flash
                        + (fx_drive >> 1);
                    let g = ((fb_g * (decay_q8.saturating_sub(3))) >> 8)
                        + ((tel.level(3) as u32) >> 4)
                        + (midi_boost >> 1);
                    let b = ((fb_b * decay_q8) >> 8)
                        + (((tel.level(4) as u32) * (128u32.saturating_sub(osc))) >> 10)
                        + fx_drive
                        + midi_boost;

                    pack_rgb(
                        r.max(floor_luma).min(255),
                        g.max(floor_luma).min(255),
                        b.max(floor_luma + 4).min(255),
                    )
                }
                VisualPreset::CrunchBangScope => {
                    let prev = prev_fb[idx];
                    let pr = (rgb_red(prev) * decay_q8) >> 8;
                    let pg = (rgb_green(prev) * decay_q8) >> 8;
                    let pb = (rgb_blue(prev) * decay_q8) >> 8;

                    let lane = (x * 8) / INTERNAL_W;
                    let env = tel.level(lane) as i32;
                    let wave_ang = ((x as u8).wrapping_mul(3)).wrapping_add(t.wrapping_mul(4));
                    let trace_y =
                        (INTERNAL_H as i32 / 2) + ((sin_q15(wave_ang) * (4 + (env >> 2))) >> 15);
                    let dist = ((y as i32) - trace_y).abs();

                    if dist <= 1 && env > 0 {
                        if tel.clip {
                            CB_OVER_CORAL
                        } else if lane <= 2 {
                            CB_AMBER_HOT
                        } else {
                            CB_CYAN_SIGNAL
                        }
                    } else if (x % 60) == 0 || (y & 31) == 0 {
                        pack_rgb(pr.max(0x1e), pg.max(0x25), pb.max(0x30))
                    } else {
                        pack_rgb(
                            pr.max(rgb_red(CB_SLATE_BG)),
                            pg.max(rgb_green(CB_SLATE_BG)),
                            pb.max(rgb_blue(CB_SLATE_BG)),
                        )
                    }
                }
                VisualPreset::FxSendRibbon => {
                    let lane = (x * 8) / INTERNAL_W;
                    let level = tel.level(lane) as usize;
                    let bar_h = (level * (INTERNAL_H - 16)) / 255;
                    let inv_y = INTERNAL_H - 1 - y;
                    let fx_halo =
                        (((tel.send as u32 + tel.drive as u32) * fx_gain_q8) >> 9).min(90);

                    if inv_y < bar_h && (x % (INTERNAL_W / 8)) > 3 {
                        if tel.clip && inv_y + 12 >= bar_h {
                            CB_OVER_CORAL
                        } else if lane <= 2 {
                            CB_AMBER_HOT
                        } else {
                            CB_STEEL_ACTIVE
                        }
                    } else {
                        pack_rgb(
                            (rgb_red(CB_SLATE_BG) + (fx_halo >> 1)).min(255),
                            (rgb_green(CB_SLATE_BG) + (fx_halo >> 2)).min(255),
                            (rgb_blue(CB_SLATE_BG) + fx_halo).min(255),
                        )
                    }
                }
            };

            next_fb[idx] = px;
        }
    }
}
