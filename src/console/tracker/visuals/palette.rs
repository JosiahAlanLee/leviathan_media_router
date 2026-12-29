// SPDX-License-Identifier: BSD-3-Clause
// Adapted from leviathan-visual-deck 0.2.0.
//! Unified CrunchBang (`#!`) Graphite Palette (`0x00RRGGBB`) shared with tracker,
//! piano roll, 8-ch mixer, FX rack, and file/instrument browsers (`0fa3552`).

pub const CB_SLATE_BG: u32 = 0x0012_151a;
pub const CB_STEEL_ACTIVE: u32 = 0x002f_628d;
pub const CB_AMBER_HOT: u32 = 0x00e8_a038;
pub const CB_CYAN_SIGNAL: u32 = 0x005b_c0eb;
pub const CB_OVER_CORAL: u32 = 0x00f0_544f;

#[inline]
pub const fn rgb_red(px: u32) -> u32 {
    (px >> 16) & 0xff
}

#[inline]
pub const fn rgb_green(px: u32) -> u32 {
    (px >> 8) & 0xff
}

#[inline]
pub const fn rgb_blue(px: u32) -> u32 {
    px & 0xff
}

#[inline]
pub const fn pack_rgb(r: u32, g: u32, b: u32) -> u32 {
    ((r & 0xff) << 16) | ((g & 0xff) << 8) | (b & 0xff)
}
