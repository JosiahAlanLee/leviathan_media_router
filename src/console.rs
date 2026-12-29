// SPDX-License-Identifier: BSD-3-Clause
//! Interactive UEFI GOP split-screen workstation console, `SimpleTextInput`
//! keyboard shell (sharing the `TCP :9480` command interpreter), and FAT32
//! file manager / `.CFG` script loader.
//!
//! Real-time audio protection: [`WorkstationConsole`] diffs an in-RAM character
//! cell shadow grid (`front` vs. `back`) and flushes at most
//! [`DEFAULT_DIRTY_CELL_BUDGET`] (`128`) modified `8×12` / `16×24` glyph cells
//! per main-loop turn via `write_volatile`. Background sweeps use separate bounded
//! strips so audio polling can run between framebuffer writes.

use alloc::boxed::Box;
mod cursor;
pub mod tracker;
use core::ffi::c_void;
use core::fmt::{self, Write as FmtWrite};
use core::ptr::write_volatile;

use leviathan_core::bytebus_lan::AudioTiming;
use rnet_efi::alloc_arena::ArenaStats;
use rnet_efi::gop_hud::pack_rgb;
use rnet_efi::uefi_ffi::{EfiStatus, GopFbInfo, EFI_SUCCESS};

use crate::fat_fs::{
    is_script_filename, resolve_fat_path, FatDirEntry, FatVolume, MAX_DIR_ENTRIES,
    MAX_FILE_READ_BYTES, MAX_PATH_BYTES,
};
use crate::router::{DualFabricRouter, ScoreControl, MAX_BLANK_TIMEOUT_SECS};

/// UEFI `EFI_NOT_READY` (`(1 << 63) | 6`) returned when no keystroke is queued.
pub const EFI_NOT_READY: EfiStatus = (1usize << 63) | 6;

/// Maximum character grid dimensions (`116 × 40` fits `928×480` at `1x` and `1856×960` at `2x`).
pub const MAX_GRID_COLS: usize = 116;
pub const MAX_GRID_ROWS: usize = 40;
/// Default maximum dirty glyph cells blitted to GOP VRAM MMIO in a single loop turn.
pub const DEFAULT_DIRTY_CELL_BUDGET: usize = 128;

const CMD_CAP: usize = 160;
const HISTORY_LEN: usize = 8;
const LOG_RING_LINES: usize = 32;
const LOG_LINE_COLS: usize = 114;
const MAX_SCRIPT_DEPTH: usize = 2;

const COL_BG_DARK: u8 = 0;
const COL_BG_PANEL: u8 = 1;
const COL_BG_HEADER: u8 = 2;
const COL_BG_SELECT: u8 = 3;
const COL_FG_PRIMARY: u8 = 4;
const COL_FG_MUTED: u8 = 5;
const COL_FG_ACCENT: u8 = 6;
const COL_FG_OK: u8 = 7;
const COL_FG_WARN: u8 = 8;
const COL_FG_ERR: u8 = 9;
// Shared workstation palette. Keep the router console's original colors.
mod graphite {
    use super::COL_FG_PRIMARY;
    pub const BLACK: u8 = 10;
    pub const BASE: u8 = 11;
    pub const SIDE: u8 = 12;
    pub const BAR: u8 = 13;
    pub const SELECT: u8 = 14;
    pub const DIM: u8 = 15;
    pub const WHITE: u8 = COL_FG_PRIMARY;
    pub const ICE: u8 = 16;
    pub const SAGE: u8 = 17;
    pub const SAND: u8 = 18;
    pub const FAINT: u8 = 19;
}
const PALETTE_LEN: usize = 20;

/// UEFI 2.10 `EFI_INPUT_KEY` (`UefiSpec.h` §12.3).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EfiInputKey {
    pub scan_code: u16,
    pub unicode_char: u16,
}

/// UEFI 2.10 `EFI_SIMPLE_TEXT_INPUT_PROTOCOL` (`UefiSpec.h` §12.3).
#[repr(C)]
pub struct EfiSimpleTextInputProtocol {
    pub reset: unsafe extern "win64" fn(this: *mut Self, extended_verification: u8) -> EfiStatus,
    pub read_key_stroke:
        unsafe extern "win64" fn(this: *mut Self, key: *mut EfiInputKey) -> EfiStatus,
    pub wait_for_key: *mut c_void,
}

impl fmt::Debug for EfiSimpleTextInputProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EfiSimpleTextInputProtocol")
            .field("wait_for_key", &(self.wait_for_key as usize))
            .finish()
    }
}

/// Normalized keyboard event decoded from UEFI `EFI_INPUT_KEY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleKey {
    Char(u8),
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    PageUp,
    PageDown,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
}

/// Translates a UEFI `EFI_INPUT_KEY` (`scan_code`, `unicode_char`) into [`ConsoleKey`].
#[inline]
pub const fn decode_efi_key(raw: EfiInputKey) -> Option<ConsoleKey> {
    match raw.unicode_char {
        0x0008 | 0x007f => Some(ConsoleKey::Backspace),
        0x0009 => Some(ConsoleKey::Tab),
        0x000a | 0x000d => Some(ConsoleKey::Enter),
        0x001b => Some(ConsoleKey::Escape),
        0x0020..=0x007e => Some(ConsoleKey::Char(raw.unicode_char as u8)),
        0x0000 => match raw.scan_code {
            0x0001 => Some(ConsoleKey::Up),
            0x0002 => Some(ConsoleKey::Down),
            0x0003 => Some(ConsoleKey::Right),
            0x0004 => Some(ConsoleKey::Left),
            0x0005 => Some(ConsoleKey::Home),
            0x0006 => Some(ConsoleKey::End),
            0x0008 => Some(ConsoleKey::Delete),
            0x0009 => Some(ConsoleKey::PageUp),
            0x000a => Some(ConsoleKey::PageDown),
            0x000b => Some(ConsoleKey::F1),
            0x000c => Some(ConsoleKey::F2),
            0x000d => Some(ConsoleKey::F3),
            0x000e => Some(ConsoleKey::F4),
            0x000f => Some(ConsoleKey::F5),
            0x0010 => Some(ConsoleKey::F6),
            0x0011 => Some(ConsoleKey::F7),
            0x0013 => Some(ConsoleKey::F9),
            0x0014 => Some(ConsoleKey::F10),
            0x0015 => Some(ConsoleKey::F11),
            0x0012 => Some(ConsoleKey::F8),
            0x0016 => Some(ConsoleKey::F12),
            0x0017 => Some(ConsoleKey::Escape),
            _ => None,
        },
        _ => None,
    }
}

/// Polls `(*system_table).con_in` once without blocking, returning `None` when
/// `con_in` is null, returns `EFI_NOT_READY`, or yields an unmapped key.
///
/// # Safety
/// `con_in` must either be null or point to a valid `EFI_SIMPLE_TEXT_INPUT_PROTOCOL`
/// while UEFI `BootServices` remain active.
pub unsafe fn poll_con_in_key(con_in: *mut c_void) -> Option<ConsoleKey> {
    if con_in.is_null() {
        return None;
    }
    let proto = con_in.cast::<EfiSimpleTextInputProtocol>();
    let mut raw = EfiInputKey::default();
    // SAFETY: `proto` was checked non-null and points to `con_in` under BootServices.
    let st = unsafe { ((*proto).read_key_stroke)(proto, &mut raw) };
    if st == EFI_SUCCESS {
        decode_efi_key(raw)
    } else {
        None
    }
}

/// Active keyboard focus pane in the split-screen workstation UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusPane {
    /// Bottom command prompt (`Up`/`Down` recalls command history, `Enter` runs command).
    Shell,
    /// Right-hand FAT32 file manager (`Up`/`Down` moves cursor, `Enter` opens dir/loads `.CFG`).
    Browser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    ch: u8,
    fg: u8,
    bg: u8,
}

impl Cell {
    const BLANK: Self = Self {
        ch: b' ',
        fg: COL_FG_PRIMARY,
        bg: COL_BG_DARK,
    };
    const UNPAINTED: Self = Self {
        ch: 0,
        fg: 0xff,
        bg: 0xff,
    };
}

struct GridBuffers {
    front: [[Cell; MAX_GRID_COLS]; MAX_GRID_ROWS],
    back: [[Cell; MAX_GRID_COLS]; MAX_GRID_ROWS],
}

/// Heap-backed split-screen UEFI GOP workstation console, interactive command
/// shell, and FAT32 file browser.
pub struct WorkstationConsole {
    fb: Option<GopFbInfo>,
    scale: u32,
    cols: usize,
    rows: usize,
    origin_x: u32,
    origin_y: u32,
    palette: [u32; PALETTE_LEN],
    margin_y: u32,
    screen_blanked: bool,
    blank_clear_y: u32,
    blank_timeout_secs: u32,
    last_input_us: u64,
    scan_cursor: usize,
    pointer: Option<(usize, usize)>,
    grid: Box<GridBuffers>,

    focus: FocusPane,
    ui_dirty: bool,

    cwd: [u8; MAX_PATH_BYTES],
    cwd_len: usize,
    dir_entries: [FatDirEntry; MAX_DIR_ENTRIES],
    dir_count: usize,
    browser_sel: usize,
    browser_scroll: usize,

    cmd_buf: [u8; CMD_CAP],
    cmd_len: usize,
    confirm_delete: bool,
    cmd_cursor: usize,
    history: [[u8; CMD_CAP]; HISTORY_LEN],
    history_lens: [usize; HISTORY_LEN],
    history_count: usize,
    history_browse: Option<usize>,

    log_lines: [[u8; LOG_LINE_COLS]; LOG_RING_LINES],
    log_lens: [usize; LOG_RING_LINES],
    log_count: usize,
    log_scroll: usize,
}

impl fmt::Debug for WorkstationConsole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkstationConsole")
            .field("has_fb", &self.fb.is_some())
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("focus", &self.focus)
            .field("screen_blanked", &self.screen_blanked)
            .field("blank_timeout_secs", &self.blank_timeout_secs)
            .field("cwd", &self.cwd_str())
            .field("dir_count", &self.dir_count)
            .finish()
    }
}

impl WorkstationConsole {
    /// Allocates the console grid on the active global allocator (`ReclaimingArenaAllocator`
    /// on UEFI) and configures integer glyph scaling + centered viewport geometry for `fb`.
    pub fn new(fb: Option<GopFbInfo>) -> Self {
        let (scale, cols, rows, origin_x, origin_y, palette) = match fb {
            Some(info) => {
                let s = if info.width >= 1600 && info.height >= 960 {
                    2u32
                } else {
                    1u32
                };
                let cell_w = 8 * s;
                let cell_h = 12 * s;
                let fit_cols = (info.width / cell_w) as usize;
                let fit_rows = (info.height / cell_h) as usize;
                let c = fit_cols.clamp(64, MAX_GRID_COLS).min(fit_cols.max(1));
                let r = fit_rows.clamp(22, MAX_GRID_ROWS).min(fit_rows.max(1));
                let used_w = (c as u32).saturating_mul(cell_w);
                let used_h = (r as u32).saturating_mul(cell_h);
                let ox = info.width.saturating_sub(used_w) / 2;
                let oy = info.height.saturating_sub(used_h) / 2;
                let pal = [
                    pack_rgb(info.format, 0x0b, 0x0f, 0x14), // COL_BG_DARK
                    pack_rgb(info.format, 0x13, 0x19, 0x22), // COL_BG_PANEL
                    pack_rgb(info.format, 0x1b, 0x26, 0x36), // COL_BG_HEADER
                    pack_rgb(info.format, 0x1f, 0x4b, 0x7a), // COL_BG_SELECT
                    pack_rgb(info.format, 0xe6, 0xed, 0xf3), // COL_FG_PRIMARY
                    pack_rgb(info.format, 0x84, 0x92, 0xa6), // COL_FG_MUTED
                    pack_rgb(info.format, 0x58, 0xa6, 0xff), // COL_FG_ACCENT
                    pack_rgb(info.format, 0x2e, 0xcc, 0x71), // COL_FG_OK
                    pack_rgb(info.format, 0xf3, 0x9c, 0x12), // COL_FG_WARN
                    pack_rgb(info.format, 0xe7, 0x4c, 0x3c), // COL_FG_ERR
                    pack_rgb(info.format, 20, 21, 22),
                    pack_rgb(info.format, 36, 37, 38),
                    pack_rgb(info.format, 46, 47, 48),
                    pack_rgb(info.format, 62, 64, 66),
                    pack_rgb(info.format, 75, 99, 115),
                    pack_rgb(info.format, 181, 185, 188),
                    pack_rgb(info.format, 172, 207, 225), // ICE
                    pack_rgb(info.format, 171, 211, 180), // SAGE
                    pack_rgb(info.format, 239, 205, 151), // SAND
                    pack_rgb(info.format, 133, 140, 145), // FAINT
                ];
                (s, c, r, ox, oy, pal)
            }
            None => (1, 100, 34, 0, 0, [0u32; PALETTE_LEN]),
        };

        let mut cwd = [0u8; MAX_PATH_BYTES];
        cwd[0] = b'/';

        let mut console = Self {
            fb,
            scale,
            cols,
            rows,
            origin_x,
            origin_y,
            palette,
            margin_y: 0,
            screen_blanked: false,
            blank_clear_y: 0,
            blank_timeout_secs: 0,
            last_input_us: 0,
            scan_cursor: 0,
            pointer: None,
            grid: Box::new(GridBuffers {
                front: [[Cell::UNPAINTED; MAX_GRID_COLS]; MAX_GRID_ROWS],
                back: [[Cell::BLANK; MAX_GRID_COLS]; MAX_GRID_ROWS],
            }),
            focus: FocusPane::Shell,
            ui_dirty: true,
            cwd,
            cwd_len: 1,
            dir_entries: [FatDirEntry::empty(); MAX_DIR_ENTRIES],
            dir_count: 0,
            browser_sel: 0,
            browser_scroll: 0,
            cmd_buf: [0u8; CMD_CAP],
            cmd_len: 0,
            confirm_delete: false,
            cmd_cursor: 0,
            history: [[0u8; CMD_CAP]; HISTORY_LEN],
            history_lens: [0usize; HISTORY_LEN],
            history_count: 0,
            history_browse: None,
            log_lines: [[b' '; LOG_LINE_COLS]; LOG_RING_LINES],
            log_lens: [0usize; LOG_RING_LINES],
            log_count: 0,
            log_scroll: 0,
        };
        if !cfg!(feature = "workstation-release") {
            console.push_log_line(
            "LEVIATHAN-EFI WORKSTATION READY  [TAB: Shell/Files | F3: Tracker | F2: Save LIVE.CFG]",
        );
        }
        console
    }

    #[inline]
    pub const fn focus(&self) -> FocusPane {
        self.focus
    }

    #[inline]
    pub const fn is_ui_dirty(&self) -> bool {
        self.ui_dirty
    }

    #[inline]
    pub const fn is_screen_blanked(&self) -> bool {
        self.screen_blanked
    }

    /// Configured idle keyboard timeout in seconds before the GOP screen blanks
    /// automatically (`0` = disabled).
    #[inline]
    pub const fn blank_timeout_secs(&self) -> u32 {
        self.blank_timeout_secs
    }

    #[inline]
    pub const fn last_input_us(&self) -> u64 {
        self.last_input_us
    }

    /// Configures the automatic idle screen-blanking timeout (`0` disables; clamped
    /// to [`MAX_BLANK_TIMEOUT_SECS`]) and resets the idle countdown anchor to `now_us`.
    pub fn set_blank_timeout_secs(&mut self, secs: u32, now_us: u64) {
        self.blank_timeout_secs = secs.min(MAX_BLANK_TIMEOUT_SECS);
        self.last_input_us = now_us;
        self.ui_dirty = true;
    }

    /// Applies any pending `BLANK` or `BLANK TIMEOUT` mutations queued in `router`
    /// (from either `TCP :9480` or `exec_command_line`) and pushes live console blank
    /// state back to `router`.
    pub fn sync_from_router(&mut self, router: &mut DualFabricRouter, now_us: u64) {
        if let Some((secs, armed_us)) = router.take_pending_blank_timeout() {
            self.blank_timeout_secs = secs.min(MAX_BLANK_TIMEOUT_SECS);
            self.last_input_us = armed_us.max(now_us);
            self.ui_dirty = true;
        }
        if let Some(target_blank) = router.take_pending_blank_target() {
            if !target_blank {
                self.last_input_us = now_us;
            }
            self.set_screen_blanked(target_blank);
        }
        router.sync_console_blank_state(
            self.screen_blanked,
            self.blank_timeout_secs,
            self.last_input_us,
        );
    }

    /// Run before dispatch to either view. A wake key never edits the song.
    pub fn key_activity(&mut self, router: &mut DualFabricRouter, now_us: u64) -> bool {
        self.sync_from_router(router, now_us);
        self.last_input_us = now_us;
        let wake = self.screen_blanked;
        if wake {
            self.confirm_delete = false;
            self.set_screen_blanked(false);
            self.push_log_line("OK BLANK screen_wake");
        }
        router.sync_console_blank_state(false, self.blank_timeout_secs, now_us);
        wake
    }

    /// Polls for remote `TCP :9480` `BLANK` updates and checks whether `blank_timeout_secs`
    /// has elapsed without keyboard activity, entering bounded-strip GOP blackout when
    /// idle and returning `true` if auto-blank triggered on this call.
    pub fn poll_idle_blank(&mut self, router: &mut DualFabricRouter, now_us: u64) -> bool {
        self.sync_from_router(router, now_us);
        if !self.screen_blanked && self.blank_timeout_secs > 0 {
            let limit_us = u64::from(self.blank_timeout_secs).saturating_mul(1_000_000);
            if now_us.saturating_sub(self.last_input_us) >= limit_us {
                self.push_log_line("OK BLANK auto_timeout screen_off (press any key to wake)");
                self.set_screen_blanked(true);
                router.sync_console_blank_state(true, self.blank_timeout_secs, self.last_input_us);
                return true;
            }
        }
        false
    }

    /// Enables or disables the GOP LCD screen-saver blackout mode.
    ///
    /// Entering blank mode schedules an incremental bounded scanline wipe to
    /// `#000000` across subsequent [`Self::flush_dirty_to_gop`] calls so PCIe
    /// VRAM MMIO writes never stall the 48 kHz HDA DMA ring; exiting blank mode
    /// invalidates the `front` shadow grid so the split-screen TUI repaints cleanly.
    pub fn set_screen_blanked(&mut self, blanked: bool) {
        if self.screen_blanked == blanked {
            return;
        }
        self.screen_blanked = blanked;
        if blanked {
            self.blank_clear_y = 0;
        } else {
            self.margin_y = 0;
            self.scan_cursor = 0;
            for r in 0..MAX_GRID_ROWS {
                for c in 0..MAX_GRID_COLS {
                    self.grid.front[r][c] = Cell::UNPAINTED;
                }
            }
            self.ui_dirty = true;
        }
    }

    #[inline]
    pub const fn grid_size(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    #[inline]
    pub fn cwd_str(&self) -> &str {
        core::str::from_utf8(&self.cwd[..self.cwd_len]).unwrap_or("/")
    }

    #[inline]
    pub fn command_line_str(&self) -> &str {
        core::str::from_utf8(&self.cmd_buf[..self.cmd_len]).unwrap_or("")
    }

    /// Returns the most recent console log line (`offset = 0` is newest).
    pub fn recent_log_line(&self, offset_from_newest: usize) -> Option<&str> {
        if offset_from_newest >= self.log_count || offset_from_newest >= LOG_RING_LINES {
            return None;
        }
        let newest_slot = (self.log_count - 1) % LOG_RING_LINES;
        let slot = (newest_slot + LOG_RING_LINES - offset_from_newest) % LOG_RING_LINES;
        let len = self.log_lens[slot];
        core::str::from_utf8(&self.log_lines[slot][..len]).ok()
    }

    /// Copies the ASCII characters of shadow `back` row `row` into `out`, returning
    /// the trimmed length (useful for deterministic headless TUI unit assertions).
    pub fn copy_back_row_ascii(&self, row: usize, out: &mut [u8; MAX_GRID_COLS]) -> usize {
        if row >= self.rows {
            return 0;
        }
        for col in 0..self.cols {
            out[col] = self.grid.back[row][col].ch;
        }
        self.cols
    }

    /// Appends a single message line (or multi-line `\n`-separated block) into the
    /// rolling bottom shell output log.
    pub fn push_log_line(&mut self, text: &str) {
        for raw_line in text.split('\n') {
            let clean = raw_line.trim_end_matches('\r');
            if clean.is_empty() {
                continue;
            }
            let slot = self.log_count % LOG_RING_LINES;
            self.log_lines[slot].fill(b' ');
            let mut n = 0usize;
            for b in clean.bytes() {
                if n >= LOG_LINE_COLS {
                    break;
                }
                self.log_lines[slot][n] = if (0x20..=0x7e).contains(&b) { b } else { b'?' };
                n += 1;
            }
            self.log_lens[slot] = n;
            self.log_count = self.log_count.saturating_add(1);
        }
        self.log_scroll = 0;
        self.ui_dirty = true;
    }

    #[cfg(feature = "l14")]
    pub fn laptop_status(
        &mut self,
        audio: bool,
        gain: u8,
        muted: bool,
        route: Option<bool>,
        testing: bool,
        jack_open: bool,
    ) {
        let mut line = StackStr::<120>::new();
        let power = if cfg!(feature = "workstation-release") {
            "F3 F10 off"
        } else {
            "F3 F10 F10 off"
        };
        if audio {
            let mode = if cfg!(feature = "workstation-release") {
                "WORKSTATION"
            } else {
                match route {
                    None => "K check",
                    Some(false) => "K/L check [K]",
                    Some(true) => "K/L check [L]",
                }
            };
            let state = if gain == 0 {
                "MUTED"
            } else if testing {
                "TEST"
            } else if route.is_some() && !jack_open {
                "CLOSED"
            } else {
                ""
            };
            let _=write!(line,"HDA 48k  Monitor {gain:3}%  {mode} {state}   ; lower  ' raise   BACKSLASH cut audio   {power}");
        } else if muted {
            let _ = write!(
                line,
                "AUDIO CUT   Silent until reboot   See LEV log   {power}"
            );
        } else {
            let _ = write!(line, "EFI   USB    SILENT EDIT   See LEV log    {power}");
        }
        self.fill_row_bg(24, graphite::BLACK);
        let fg = if muted || testing || jack_open {
            COL_FG_WARN
        } else {
            graphite::DIM
        };
        self.put_str(24, 1, 115, line.as_str(), fg, graphite::BLACK);
    }

    /// Reloads the right-pane directory browser from `vol` at `self.cwd`.
    pub fn reload_browser(&mut self, vol: &mut dyn FatVolume) {
        let mut path_copy = [0u8; MAX_PATH_BYTES];
        path_copy[..self.cwd_len].copy_from_slice(&self.cwd[..self.cwd_len]);
        let cwd_s = core::str::from_utf8(&path_copy[..self.cwd_len]).unwrap_or("/");
        match vol.list_dir(cwd_s, &mut self.dir_entries) {
            Ok(n) => {
                self.dir_count = n;
                let total_vis = self.browser_item_count();
                if total_vis == 0 {
                    self.browser_sel = 0;
                } else if self.browser_sel >= total_vis {
                    self.browser_sel = total_vis - 1;
                }
            }
            Err(e) => {
                self.dir_count = 0;
                self.browser_sel = 0;
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR FS list {}: {}", cwd_s, e);
                self.push_log_line(msg.as_str());
            }
        }
        self.ui_dirty = true;
    }

    fn browser_has_parent(&self) -> bool {
        self.cwd_str() != "/"
    }

    fn browser_item_count(&self) -> usize {
        self.dir_count + usize::from(self.browser_has_parent())
    }

    /// Handles one decoded [`ConsoleKey`] across `FocusPane::Shell` or `FocusPane::Browser`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_key<S: ScoreControl>(
        &mut self,
        key: ConsoleKey,
        router: &mut DualFabricRouter,
        score: &mut S,
        vol: &mut dyn FatVolume,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) {
        if self.key_activity(router, now_us) {
            return;
        }
        self.ui_dirty = true;
        if !matches!(key, ConsoleKey::Delete | ConsoleKey::F8) {
            self.confirm_delete = false;
        }
        match key {
            ConsoleKey::F12 => {
                self.push_log_line("OK BLANK screen_off (press any key to wake)");
                self.set_screen_blanked(true);
                router.sync_console_blank_state(true, self.blank_timeout_secs, now_us);
                return;
            }
            ConsoleKey::Tab => {
                self.focus = match self.focus {
                    FocusPane::Shell => FocusPane::Browser,
                    FocusPane::Browser => FocusPane::Shell,
                };
                return;
            }
            ConsoleKey::F1 => {
                self.push_log_line(
                    "KEYS: TAB=Focus UP/DN=Nav PGUP/PGDN=Scroll ENTER=Run F2=Save F5=Ref F8=Del F12=Blank",
                );
                self.push_log_line(
                    "SHELL: STATUS NET_CFG CODEC HDA_PIN_MUX BPM PATTERN LANE ROUTE LS CD CAT LOAD SAVE BLANK",
                );
                return;
            }
            ConsoleKey::F2 => {
                self.cmd_save("LIVE.CFG", router, score, vol);
                return;
            }
            ConsoleKey::F5 => {
                if !vol.available() {
                    self.push_log_line("USB busy: stop playback before F5. Showing cached files.");
                    return;
                }
                self.reload_browser(vol);
                self.push_log_line("OK FS refreshed");
                return;
            }
            _ => {}
        }

        match self.focus {
            FocusPane::Shell => self.handle_shell_key(
                key,
                router,
                score,
                vol,
                local_word,
                audio_timing,
                heap_stats,
                now_us,
            ),
            FocusPane::Browser => self.handle_browser_key(
                key,
                router,
                score,
                vol,
                local_word,
                audio_timing,
                heap_stats,
                now_us,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_shell_key<S: ScoreControl>(
        &mut self,
        key: ConsoleKey,
        router: &mut DualFabricRouter,
        score: &mut S,
        vol: &mut dyn FatVolume,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) {
        match key {
            ConsoleKey::Char(b) => {
                if self.cmd_len < CMD_CAP {
                    if self.cmd_cursor < self.cmd_len {
                        self.cmd_buf
                            .copy_within(self.cmd_cursor..self.cmd_len, self.cmd_cursor + 1);
                    }
                    self.cmd_buf[self.cmd_cursor] = b;
                    self.cmd_len += 1;
                    self.cmd_cursor += 1;
                }
            }
            ConsoleKey::Backspace => {
                if self.cmd_cursor > 0 {
                    self.cmd_buf
                        .copy_within(self.cmd_cursor..self.cmd_len, self.cmd_cursor - 1);
                    self.cmd_len -= 1;
                    self.cmd_cursor -= 1;
                }
            }
            ConsoleKey::Delete => {
                if self.cmd_cursor < self.cmd_len {
                    self.cmd_buf
                        .copy_within(self.cmd_cursor + 1..self.cmd_len, self.cmd_cursor);
                    self.cmd_len -= 1;
                }
            }
            ConsoleKey::Left => {
                self.cmd_cursor = self.cmd_cursor.saturating_sub(1);
            }
            ConsoleKey::Right => {
                if self.cmd_cursor < self.cmd_len {
                    self.cmd_cursor += 1;
                }
            }
            ConsoleKey::Home => {
                self.cmd_cursor = 0;
            }
            ConsoleKey::End => {
                self.cmd_cursor = self.cmd_len;
            }
            ConsoleKey::PageUp => {
                let stored = self.log_count.min(LOG_RING_LINES);
                let vis = if self.rows >= 30 { 7 } else { 5 };
                let max_scroll = stored.saturating_sub(vis);
                self.log_scroll = (self.log_scroll + 4).min(max_scroll);
            }
            ConsoleKey::PageDown => {
                self.log_scroll = self.log_scroll.saturating_sub(4);
            }
            ConsoleKey::Escape => {
                self.cmd_len = 0;
                self.cmd_cursor = 0;
                self.history_browse = None;
            }
            ConsoleKey::Up => {
                let stored = self.history_count.min(HISTORY_LEN);
                if stored == 0 {
                    return;
                }
                let next_off = match self.history_browse {
                    None => 0,
                    Some(off) if off + 1 < stored => off + 1,
                    Some(off) => off,
                };
                self.history_browse = Some(next_off);
                let newest = (self.history_count - 1) % HISTORY_LEN;
                let slot = (newest + HISTORY_LEN - next_off) % HISTORY_LEN;
                let len = self.history_lens[slot];
                self.cmd_buf[..len].copy_from_slice(&self.history[slot][..len]);
                self.cmd_len = len;
                self.cmd_cursor = len;
            }
            ConsoleKey::Down => match self.history_browse {
                None => {}
                Some(0) => {
                    self.history_browse = None;
                    self.cmd_len = 0;
                    self.cmd_cursor = 0;
                }
                Some(off) => {
                    let prev_off = off - 1;
                    self.history_browse = Some(prev_off);
                    let newest = (self.history_count - 1) % HISTORY_LEN;
                    let slot = (newest + HISTORY_LEN - prev_off) % HISTORY_LEN;
                    let len = self.history_lens[slot];
                    self.cmd_buf[..len].copy_from_slice(&self.history[slot][..len]);
                    self.cmd_len = len;
                    self.cmd_cursor = len;
                }
            },
            ConsoleKey::Enter => {
                let mut line_copy = [0u8; CMD_CAP];
                let len = self.cmd_len;
                line_copy[..len].copy_from_slice(&self.cmd_buf[..len]);
                self.cmd_len = 0;
                self.cmd_cursor = 0;
                self.history_browse = None;

                let line_str = core::str::from_utf8(&line_copy[..len]).unwrap_or("").trim();
                if line_str.is_empty() {
                    return;
                }
                self.push_history(line_str);
                let mut echo = StackStr::<112>::new();
                let _ = write!(echo, "lev:{}> {}", self.cwd_str(), line_str);
                self.push_log_line(echo.as_str());
                let _ = self.execute_shell_line(
                    line_str,
                    router,
                    score,
                    vol,
                    local_word,
                    audio_timing,
                    heap_stats,
                    now_us,
                );
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_browser_key<S: ScoreControl>(
        &mut self,
        key: ConsoleKey,
        router: &mut DualFabricRouter,
        score: &mut S,
        vol: &mut dyn FatVolume,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) {
        let total = self.browser_item_count();
        match key {
            ConsoleKey::Up => {
                self.browser_sel = self.browser_sel.saturating_sub(1);
            }
            ConsoleKey::Down => {
                if self.browser_sel + 1 < total {
                    self.browser_sel += 1;
                }
            }
            ConsoleKey::PageUp => {
                self.browser_sel = self.browser_sel.saturating_sub(8);
            }
            ConsoleKey::PageDown => {
                if total > 0 {
                    self.browser_sel = (self.browser_sel + 8).min(total - 1);
                }
            }
            ConsoleKey::Home => {
                self.browser_sel = 0;
            }
            ConsoleKey::End => {
                if total > 0 {
                    self.browser_sel = total - 1;
                }
            }
            ConsoleKey::Backspace => {
                if self.browser_has_parent() {
                    self.cmd_cd("..", vol);
                }
            }
            ConsoleKey::Delete | ConsoleKey::F8 => {
                if !self.confirm_delete {
                    self.confirm_delete = true;
                    self.push_log_line("Press Delete again to remove the selected file");
                    return;
                }
                self.confirm_delete = false;
                if let Some(entry) = self.selected_dir_entry() {
                    let mut name_buf = [0u8; 48];
                    let n = entry.name().len().min(name_buf.len());
                    name_buf[..n].copy_from_slice(&entry.name().as_bytes()[..n]);
                    let name_s = core::str::from_utf8(&name_buf[..n]).unwrap_or("");
                    self.cmd_rm(name_s, vol);
                }
            }
            ConsoleKey::Enter => {
                if self.browser_has_parent() && self.browser_sel == 0 {
                    self.cmd_cd("..", vol);
                    return;
                }
                if let Some(entry) = self.selected_dir_entry() {
                    let is_dir = entry.is_dir;
                    let mut name_buf = [0u8; 48];
                    let n = entry.name().len().min(name_buf.len());
                    name_buf[..n].copy_from_slice(&entry.name().as_bytes()[..n]);
                    let name_s = core::str::from_utf8(&name_buf[..n]).unwrap_or("");
                    if is_dir {
                        self.cmd_cd(name_s, vol);
                    } else if is_script_filename(name_s) {
                        let _ = self.cmd_load_depth(
                            name_s,
                            0,
                            router,
                            score,
                            vol,
                            local_word,
                            audio_timing,
                            heap_stats,
                            now_us,
                        );
                    } else {
                        self.cmd_cat(name_s, vol);
                    }
                }
            }
            _ => {}
        }
    }

    fn selected_dir_entry(&self) -> Option<FatDirEntry> {
        let parent_off = usize::from(self.browser_has_parent());
        if self.browser_sel < parent_off {
            return None;
        }
        let idx = self.browser_sel - parent_off;
        if idx < self.dir_count {
            Some(self.dir_entries[idx])
        } else {
            None
        }
    }

    fn push_history(&mut self, line: &str) {
        let bytes = line.as_bytes();
        let take = bytes.len().min(CMD_CAP);
        if take == 0 {
            return;
        }
        let slot = self.history_count % HISTORY_LEN;
        self.history[slot][..take].copy_from_slice(&bytes[..take]);
        self.history_lens[slot] = take;
        self.history_count = self.history_count.saturating_add(1);
    }

    /// Executes a single local shell or script command line, supporting both
    /// FAT32 file-management verbs (`PWD`, `LS`, `CD`, `CAT`, `LOAD`, `SAVE`,
    /// `MKDIR`, `RM`, `CLEAR`) and every `TCP :9480` router/Score/SynthRack verb.
    /// Returns `true` when the command succeeded without an `ERR` response.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_shell_line<S: ScoreControl>(
        &mut self,
        line: &str,
        router: &mut DualFabricRouter,
        score: &mut S,
        vol: &mut dyn FatVolume,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) -> bool {
        self.execute_shell_line_depth(
            line,
            0,
            router,
            score,
            vol,
            local_word,
            audio_timing,
            heap_stats,
            now_us,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_shell_line_depth<S: ScoreControl>(
        &mut self,
        line: &str,
        depth: usize,
        router: &mut DualFabricRouter,
        score: &mut S,
        vol: &mut dyn FatVolume,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            return true;
        }
        self.ui_dirty = true;

        let mut words = trimmed.split_ascii_whitespace();
        let verb = match words.next() {
            Some(v) => v,
            None => return true,
        };

        // Loaded scripts may change the instrument but have no filesystem privileges.
        if depth > 0
            && ![
                "BPM",
                "CHAIN",
                "PATTERN",
                "LANE",
                "ROUTE",
                "RX",
                "RESET",
                "FILL",
                "PLAY",
                "STOP",
                "NET_CFG",
                "IFCONFIG",
                "NET",
                "BLANK",
                "HDA_PIN_MUX",
                "PIN_MUX",
            ]
            .iter()
            .any(|cmd| verb.eq_ignore_ascii_case(cmd))
        {
            self.push_log_line("ERR LOAD unsupported command in config");
            return false;
        }
        if verb.eq_ignore_ascii_case("CLEAR") || verb.eq_ignore_ascii_case("CLS") {
            self.log_count = 0;
            self.log_lens = [0; LOG_RING_LINES];
            self.log_scroll = 0;
            return true;
        }

        if verb.eq_ignore_ascii_case("PWD") {
            let mut msg = StackStr::<160>::new();
            let _ = write!(msg, "OK PWD {}", self.cwd_str());
            self.push_log_line(msg.as_str());
            return true;
        }

        if verb.eq_ignore_ascii_case("LS") || verb.eq_ignore_ascii_case("DIR") {
            let target = words.next().unwrap_or(".");
            return self.cmd_ls(target, vol);
        }

        if verb.eq_ignore_ascii_case("CD") {
            let target = words.next().unwrap_or("/");
            return self.cmd_cd(target, vol);
        }

        if verb.eq_ignore_ascii_case("CAT") || verb.eq_ignore_ascii_case("TYPE") {
            match (words.next(), words.next()) {
                (Some(path), None) => return self.cmd_cat(path, vol),
                _ => {
                    self.push_log_line("ERR CAT usage_cat_<path>");
                    return false;
                }
            }
        }

        if verb.eq_ignore_ascii_case("LOAD")
            || verb.eq_ignore_ascii_case("SOURCE")
            || verb.eq_ignore_ascii_case("EXEC")
        {
            match (words.next(), words.next()) {
                (Some(path), None) => {
                    return self.cmd_load_depth(
                        path,
                        depth,
                        router,
                        score,
                        vol,
                        local_word,
                        audio_timing,
                        heap_stats,
                        now_us,
                    );
                }
                _ => {
                    self.push_log_line("ERR LOAD usage_load_<path.cfg>");
                    return false;
                }
            }
        }

        if verb.eq_ignore_ascii_case("SAVE") {
            match (words.next(), words.next()) {
                (None, None) => return self.cmd_save("LIVE.CFG", router, score, vol),
                (Some(path), None) => return self.cmd_save(path, router, score, vol),
                _ => {
                    self.push_log_line("ERR SAVE usage_save_[path.cfg]");
                    return false;
                }
            }
        }

        if verb.eq_ignore_ascii_case("MKDIR") {
            match (words.next(), words.next()) {
                (Some(path), None) => return self.cmd_mkdir(path, vol),
                _ => {
                    self.push_log_line("ERR MKDIR usage_mkdir_<path>");
                    return false;
                }
            }
        }

        if verb.eq_ignore_ascii_case("RM") || verb.eq_ignore_ascii_case("DEL") {
            match (words.next(), words.next()) {
                (Some(path), None) => return self.cmd_rm(path, vol),
                _ => {
                    self.push_log_line("ERR RM usage_rm_<path>");
                    return false;
                }
            }
        }

        if verb.eq_ignore_ascii_case("HDA_DUMP")
            || verb.eq_ignore_ascii_case("CODEC")
            || verb.eq_ignore_ascii_case("HDA")
        {
            if let Some(sub) = words.next() {
                if sub.eq_ignore_ascii_case("SAVE") {
                    let tag = if verb.eq_ignore_ascii_case("HDA_DUMP") {
                        "HDA_DUMP"
                    } else {
                        "CODEC"
                    };
                    return match (words.next(), words.next()) {
                        (None, None) => self.cmd_save_hda(
                            "HDA_DUMP.TXT",
                            tag,
                            router,
                            score,
                            vol,
                            local_word,
                            audio_timing,
                            heap_stats,
                            now_us,
                        ),
                        (Some(path), None) => self.cmd_save_hda(
                            path,
                            tag,
                            router,
                            score,
                            vol,
                            local_word,
                            audio_timing,
                            heap_stats,
                            now_us,
                        ),
                        _ => {
                            self.push_log_line("ERR CODEC usage_codec_save_[path.txt]");
                            false
                        }
                    };
                }
            }
        }

        router.sync_console_blank_state(
            self.screen_blanked,
            self.blank_timeout_secs,
            self.last_input_us,
        );
        let mut reply = Box::new(HeapTextBuf::<8192>::new());
        router.exec_command_line(
            trimmed,
            score,
            local_word,
            audio_timing,
            heap_stats,
            now_us,
            &mut *reply,
        );
        self.sync_from_router(router, now_us);
        let text = reply.as_str();
        let ok = !text.starts_with("ERR ");
        if depth == 0 || !ok {
            self.push_log_line(text);
        }
        ok
    }

    fn resolve_against_cwd(&self, arg: &str, out: &mut [u8; MAX_PATH_BYTES]) -> Option<usize> {
        resolve_fat_path(self.cwd_str(), arg, out).ok()
    }

    fn cmd_ls(&mut self, arg: &str, vol: &mut dyn FatVolume) -> bool {
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR LS invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/");
        let mut tmp_entries = Box::new([FatDirEntry::empty(); MAX_DIR_ENTRIES]);
        match vol.list_dir(path_s, &mut *tmp_entries) {
            Ok(count) => {
                let mut line = StackStr::<112>::new();
                let _ = write!(line, "OK LS {} count={}:", path_s, count);
                for entry in &tmp_entries[..count.min(6)] {
                    if entry.is_dir {
                        let _ = write!(line, " [{}/]", entry.name());
                    } else {
                        let _ = write!(line, " {}({}B)", entry.name(), entry.size_bytes);
                    }
                }
                self.push_log_line(line.as_str());
                true
            }
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR LS {}: {}", path_s, e);
                self.push_log_line(msg.as_str());
                false
            }
        }
    }

    fn cmd_cd(&mut self, arg: &str, vol: &mut dyn FatVolume) -> bool {
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR CD invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/");
        match vol.list_dir(path_s, &mut self.dir_entries) {
            Ok(count) => {
                self.cwd[..n].copy_from_slice(&canon[..n]);
                self.cwd_len = n;
                self.dir_count = count;
                self.browser_sel = 0;
                self.browser_scroll = 0;
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "OK CD {} entries={}", self.cwd_str(), count);
                self.push_log_line(msg.as_str());
                true
            }
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR CD {}: {}", path_s, e);
                self.push_log_line(msg.as_str());
                false
            }
        }
    }

    fn cmd_cat(&mut self, arg: &str, vol: &mut dyn FatVolume) -> bool {
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR CAT invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/");
        let mut buf = Box::new([0u8; MAX_FILE_READ_BYTES]);
        match vol.read_file(path_s, &mut *buf) {
            Ok(len) => {
                let mut hdr = StackStr::<112>::new();
                let _ = write!(hdr, "OK CAT {} ({} bytes):", path_s, len);
                self.push_log_line(hdr.as_str());
                let preview_len = len.min(512);
                let mut line = StackStr::<112>::new();
                let mut shown = 0usize;
                for &b in &buf[..preview_len] {
                    if b == b'\r' {
                        continue;
                    }
                    if b == b'\n' {
                        if !line.as_str().is_empty() {
                            self.push_log_line(line.as_str());
                            line.clear();
                            shown += 1;
                            if shown >= 5 {
                                break;
                            }
                        }
                    } else {
                        let ch = if (0x20..=0x7e).contains(&b) {
                            b as char
                        } else {
                            '.'
                        };
                        let _ = line.write_char(ch);
                    }
                }
                if shown < 5 && !line.as_str().is_empty() {
                    self.push_log_line(line.as_str());
                }
                true
            }
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR CAT {}: {}", path_s, e);
                self.push_log_line(msg.as_str());
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn cmd_load_depth<S: ScoreControl>(
        &mut self,
        arg: &str,
        depth: usize,
        router: &mut DualFabricRouter,
        score: &mut S,
        vol: &mut dyn FatVolume,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) -> bool {
        if depth >= MAX_SCRIPT_DEPTH {
            self.push_log_line("ERR LOAD max_recursion_depth");
            return false;
        }
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR LOAD invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/");
        let mut buf = Box::new([0u8; MAX_FILE_READ_BYTES]);
        let len = match vol.read_file(path_s, &mut *buf) {
            Ok(l) => l,
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR LOAD {}: {}", path_s, e);
                self.push_log_line(msg.as_str());
                return false;
            }
        };
        let script = match core::str::from_utf8(&buf[..len]) {
            Ok(s) => s,
            Err(_) => {
                self.push_log_line("ERR LOAD non_utf8_script");
                return false;
            }
        };

        let mut applied = 0usize;
        let mut errors = 0usize;
        for raw_line in script.split('\n') {
            let clean = raw_line.trim();
            if clean.is_empty() || clean.starts_with('#') || clean.starts_with(';') {
                continue;
            }
            if self.execute_shell_line_depth(
                clean,
                depth + 1,
                router,
                score,
                vol,
                local_word,
                audio_timing,
                heap_stats,
                now_us,
            ) {
                applied += 1;
            } else {
                errors += 1;
            }
        }
        let mut msg = StackStr::<112>::new();
        let _ = write!(
            msg,
            "OK LOAD {} applied={} errors={}",
            path_s, applied, errors
        );
        self.push_log_line(msg.as_str());
        errors == 0
    }

    fn cmd_save<S: ScoreControl>(
        &mut self,
        arg: &str,
        router: &DualFabricRouter,
        score: &S,
        vol: &mut dyn FatVolume,
    ) -> bool {
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR SAVE invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/LIVE.CFG");
        if ["/SCOREA.LVT", "/SCOREB.LVT"]
            .iter()
            .any(|p| path_s.eq_ignore_ascii_case(p))
        {
            self.push_log_line("ERR reserved tracker slot");
            return false;
        }
        let mut snapshot = Box::new(HeapTextBuf::<8192>::new());
        router.format_current_config(score, &mut *snapshot);

        match vol.write_file(path_s, snapshot.as_bytes()) {
            Ok(()) => {
                self.reload_browser(vol);
                let mut msg = StackStr::<112>::new();
                let _ = write!(
                    msg,
                    "OK SAVE {} bytes={}",
                    path_s,
                    snapshot.as_bytes().len()
                );
                self.push_log_line(msg.as_str());
                true
            }
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR SAVE {}: {}", path_s, e);
                self.push_log_line(msg.as_str());
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn cmd_save_hda<S: ScoreControl>(
        &mut self,
        arg: &str,
        tag: &str,
        router: &mut DualFabricRouter,
        score: &mut S,
        vol: &mut dyn FatVolume,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) -> bool {
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR CODEC invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/HDA_DUMP.TXT");
        if ["/SCOREA.LVT", "/SCOREB.LVT"]
            .iter()
            .any(|p| path_s.eq_ignore_ascii_case(p))
        {
            self.push_log_line("ERR reserved tracker slot");
            return false;
        }
        let mut dump = Box::new(HeapTextBuf::<8192>::new());
        let query = if tag == "HDA_DUMP" {
            "HDA_DUMP ALL"
        } else {
            "CODEC ALL"
        };
        router.exec_command_line(
            query,
            score,
            local_word,
            audio_timing,
            heap_stats,
            now_us,
            &mut *dump,
        );
        if dump.as_str().starts_with("ERR ") || dump.as_bytes().is_empty() {
            self.push_log_line("ERR CODEC report unavailable");
            return false;
        }
        match vol.write_file(path_s, dump.as_bytes()) {
            Ok(()) => {
                self.reload_browser(vol);
                let mut msg = StackStr::<112>::new();
                let _ = write!(
                    msg,
                    "OK {} SAVE {} bytes={}",
                    tag,
                    path_s,
                    dump.as_bytes().len()
                );
                self.push_log_line(msg.as_str());
                true
            }
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR {} SAVE {}: {}", tag, path_s, e);
                self.push_log_line(msg.as_str());
                false
            }
        }
    }

    fn cmd_mkdir(&mut self, arg: &str, vol: &mut dyn FatVolume) -> bool {
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR MKDIR invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/");
        match vol.mkdir(path_s) {
            Ok(()) => {
                self.reload_browser(vol);
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "OK MKDIR {}", path_s);
                self.push_log_line(msg.as_str());
                true
            }
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR MKDIR {}: {}", path_s, e);
                self.push_log_line(msg.as_str());
                false
            }
        }
    }

    fn cmd_rm(&mut self, arg: &str, vol: &mut dyn FatVolume) -> bool {
        let mut canon = [0u8; MAX_PATH_BYTES];
        let n = match self.resolve_against_cwd(arg, &mut canon) {
            Some(len) => len,
            None => {
                self.push_log_line("ERR RM invalid_path");
                return false;
            }
        };
        let path_s = core::str::from_utf8(&canon[..n]).unwrap_or("/");
        if ["/SCOREA.LVT", "/SCOREB.LVT"]
            .iter()
            .any(|p| path_s.eq_ignore_ascii_case(p))
        {
            self.push_log_line("ERR reserved tracker slot");
            return false;
        }
        match vol.delete_path(path_s) {
            Ok(()) => {
                self.reload_browser(vol);
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "OK RM {}", path_s);
                self.push_log_line(msg.as_str());
                true
            }
            Err(e) => {
                let mut msg = StackStr::<112>::new();
                let _ = write!(msg, "ERR RM {}: {}", path_s, e);
                self.push_log_line(msg.as_str());
                false
            }
        }
    }

    /// Rebuilds the in-RAM shadow character-cell `back` grid with live
    /// `SynthRack`, `DualFabricRouter`, `FatVolume` browser, and command prompt
    /// state (touching zero MMIO registers).
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_shadow_grid<S: ScoreControl>(
        &mut self,
        router: &DualFabricRouter,
        score: &S,
        physical_nic_ports: usize,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) {
        self.ui_dirty = false;
        let cols = self.cols;
        let rows = self.rows;
        for r in 0..rows {
            for c in 0..cols {
                self.grid.back[r][c] = Cell {
                    ch: b' ',
                    fg: COL_FG_PRIMARY,
                    bg: COL_BG_DARK,
                };
            }
        }

        // Row 0: Title bar + focus indicator
        self.fill_row_bg(0, COL_BG_HEADER);
        let mut line = StackStr::<120>::new();
        let focus_badge = match self.focus {
            FocusPane::Shell => "[FOCUS: SHELL]",
            FocusPane::Browser => "[FOCUS: FILES]",
        };
        let _ = write!(
            line,
            " LEVIATHAN-EFI v0.2 WORKSTATION  F3:Tracker F2:CFG F5:Ref F12:Blank TAB:Pane  {}",
            focus_badge
        );
        self.put_str(0, 0, cols, line.as_str(), COL_FG_ACCENT, COL_BG_HEADER);

        // Row 1: Live audio / Score / network / heap telemetry bar
        self.fill_row_bg(1, COL_BG_PANEL);
        let snap = score.score_snapshot();
        let xruns = audio_timing.xruns.unwrap_or(0);
        let p99_pct = audio_timing.load_p99_permille.unwrap_or(0) / 10;
        let m = router.metrics();
        let remote_w = router.synthesis_remote_word(now_us);
        line.clear();
        let _ = write!(
            line,
            " BPM {}.{} | PAT {}/{} {} {} | NIC {} | HDA 48k xr:{} p99:{}% | BBL tx:{} rx:{} w:{:?}/{:?} | HEAP {}K",
            snap.bpm_tenths / 10,
            snap.bpm_tenths % 10,
            snap.active_pattern,
            snap.pattern_count,
            if snap.playing { "PLAY" } else { "STOP" },
            if snap.fill_active { "FILL" } else { "----" },
            physical_nic_ports,
            xruns,
            p99_pct,
            m.bbl1_tx,
            m.bbl1_rx_accepted,
            local_word,
            remote_w,
            heap_stats.live_bytes / 1024,
        );
        let tel_fg = if xruns == 0 && heap_stats.oom_failures == 0 {
            COL_FG_OK
        } else {
            COL_FG_ERR
        };
        self.put_str(1, 0, cols, line.as_str(), tel_fg, COL_BG_PANEL);

        // Vertical layout split:
        // Rows 2 .. mid_end: Left (SynthRack + Routes) | Right (FAT32 Browser)
        // Row  mid_end: Horizontal shell header bar
        // Rows mid_end+1 .. rows-1: Rolling console output log
        // Row  rows-1: Interactive command prompt
        let shell_log_rows = if rows >= 30 { 7 } else { 5 };
        let mid_end = rows.saturating_sub(shell_log_rows + 2).max(12);
        let left_w = (cols * 56) / 100;
        let div_col = left_w;
        let right_col = div_col + 1;
        let right_w = cols.saturating_sub(right_col);

        // Pane headers (Row 2)
        self.put_span_bg(2, 0, left_w, COL_BG_HEADER);
        self.put_str(
            2,
            0,
            left_w,
            " SYNTHRACK 8-LANE MIXER & STUDIO ROUTES",
            COL_FG_ACCENT,
            COL_BG_HEADER,
        );

        let browser_hdr_bg = if self.focus == FocusPane::Browser {
            COL_BG_SELECT
        } else {
            COL_BG_HEADER
        };
        self.put_span_bg(2, right_col, right_w, browser_hdr_bg);
        line.clear();
        let _ = write!(line, " FAT32 {} ({} items)", self.cwd_str(), self.dir_count);
        self.put_str(
            2,
            right_col,
            right_w,
            line.as_str(),
            COL_FG_PRIMARY,
            browser_hdr_bg,
        );

        for r in 2..mid_end {
            if div_col < cols {
                self.grid.back[r][div_col] = Cell {
                    ch: b'|',
                    fg: COL_FG_MUTED,
                    bg: COL_BG_DARK,
                };
            }
        }

        // Left Pane: 8 SynthRack lanes (Rows 3..11)
        let lane_total = score.lane_count().min(8);
        for lane in 0..lane_total {
            let row = 3 + lane;
            if row >= mid_end {
                break;
            }
            if let Some(ls) = score.lane_snapshot(lane) {
                let bars = ((ls.level_millis.clamp(0, 1_250) * 6) / 1_250) as usize;
                let mut meter = [b'.'; 6];
                for slot in meter.iter_mut().take(bars) {
                    *slot = b'#';
                }
                let meter_s = core::str::from_utf8(&meter).unwrap_or("......");
                let pan_sign = if ls.pan_millis >= 0 { '+' } else { '-' };
                let pan_abs = ls.pan_millis.unsigned_abs();
                line.clear();
                let _ = write!(
                    line,
                    " L{} {} {:02}:{:<12} [{}] L:{}.{:02} P:{}{}.{:02} D:{}.{:02}",
                    ls.lane,
                    if ls.audible { "ON " } else { "MUT" },
                    ls.machine_id,
                    ls.machine_slug,
                    meter_s,
                    ls.level_millis / 1000,
                    (ls.level_millis.unsigned_abs() % 1000) / 10,
                    pan_sign,
                    pan_abs / 1000,
                    (pan_abs % 1000) / 10,
                    ls.delay_send_millis / 1000,
                    (ls.delay_send_millis.unsigned_abs() % 1000) / 10,
                );
                let fg = if ls.audible {
                    COL_FG_PRIMARY
                } else {
                    COL_FG_MUTED
                };
                self.put_str(row, 0, left_w, line.as_str(), fg, COL_BG_DARK);
            }
        }

        // Left Pane: Studio Routes sub-section (Row 11..mid_end)
        let route_hdr_row = 3 + lane_total;
        if route_hdr_row < mid_end {
            self.put_span_bg(route_hdr_row, 0, left_w, COL_BG_PANEL);
            line.clear();
            let _ = write!(
                line,
                " BYTEBUS STUDIO ROUTES ({}) RX:{} C0:{}",
                router.route_count(),
                if router.receive_selected() {
                    "ON"
                } else {
                    "OFF"
                },
                router.control_net().local_ip,
            );
            self.put_str(
                route_hdr_row,
                0,
                left_w,
                line.as_str(),
                COL_FG_WARN,
                COL_BG_PANEL,
            );
        }

        let mut r_row = route_hdr_row + 1;
        let mut shown_routes = 0usize;
        for (slot_idx, slot_opt) in router.routes().iter().enumerate() {
            if r_row >= mid_end {
                break;
            }
            if let Some(rt) = slot_opt {
                line.clear();
                let _ = write!(
                    line,
                    " R{} {}@{}#{}->{}#{} [{}] f:{}",
                    slot_idx,
                    rt.source_fabric.as_str(),
                    rt.source_peer,
                    rt.source_stream,
                    rt.dest_fabric.as_str(),
                    rt.dest_stream,
                    rt.op,
                    rt.forwarded(),
                );
                self.put_str(r_row, 0, left_w, line.as_str(), COL_FG_PRIMARY, COL_BG_DARK);
                r_row += 1;
                shown_routes += 1;
            }
        }
        if shown_routes == 0 && r_row < mid_end {
            self.put_str(
                r_row,
                0,
                left_w,
                " (no active Studio routes - use ROUTE SET)",
                COL_FG_MUTED,
                COL_BG_DARK,
            );
        }

        // Right Pane: Scrollable FAT32 Directory Browser (Rows 3..mid_end)
        let browser_rows = mid_end.saturating_sub(3);
        let total_items = self.browser_item_count();
        if self.browser_sel < self.browser_scroll {
            self.browser_scroll = self.browser_sel;
        } else if browser_rows > 0 && self.browser_sel >= self.browser_scroll + browser_rows {
            self.browser_scroll = self.browser_sel + 1 - browser_rows;
        }

        for vis in 0..browser_rows {
            let item_idx = self.browser_scroll + vis;
            if item_idx >= total_items {
                break;
            }
            let row = 3 + vis;
            let selected = item_idx == self.browser_sel;
            let row_bg = if selected && self.focus == FocusPane::Browser {
                COL_BG_SELECT
            } else if selected {
                COL_BG_PANEL
            } else {
                COL_BG_DARK
            };
            self.put_span_bg(row, right_col, right_w, row_bg);
            let marker = if selected { '>' } else { ' ' };

            if self.browser_has_parent() && item_idx == 0 {
                line.clear();
                let _ = write!(line, "{} [DIR] ..", marker);
                self.put_str(
                    row,
                    right_col,
                    right_w,
                    line.as_str(),
                    COL_FG_ACCENT,
                    row_bg,
                );
            } else {
                let e_idx = item_idx - usize::from(self.browser_has_parent());
                if e_idx < self.dir_count {
                    let entry = self.dir_entries[e_idx];
                    line.clear();
                    if entry.is_dir {
                        let _ = write!(line, "{} [DIR] {}", marker, entry.name());
                        self.put_str(
                            row,
                            right_col,
                            right_w,
                            line.as_str(),
                            COL_FG_ACCENT,
                            row_bg,
                        );
                    } else {
                        let fg = if is_script_filename(entry.name()) {
                            COL_FG_OK
                        } else {
                            COL_FG_PRIMARY
                        };
                        let _ = write!(
                            line,
                            "{} {:<22} {:>7}B",
                            marker,
                            entry.name(),
                            entry.size_bytes
                        );
                        self.put_str(row, right_col, right_w, line.as_str(), fg, row_bg);
                    }
                }
            }
        }
        if total_items == 0 && browser_rows > 0 {
            self.put_str(
                3,
                right_col,
                right_w,
                " (empty directory)",
                COL_FG_MUTED,
                COL_BG_DARK,
            );
        }

        // Bottom Shell Header (Row mid_end)
        let shell_hdr_bg = if self.focus == FocusPane::Shell {
            COL_BG_SELECT
        } else {
            COL_BG_HEADER
        };
        self.fill_row_bg(mid_end, shell_hdr_bg);
        let log_vis_rows = (rows - 1).saturating_sub(mid_end + 1);
        let stored_logs = self.log_count.min(LOG_RING_LINES);
        let max_scroll = stored_logs.saturating_sub(log_vis_rows);
        let eff_scroll = self.log_scroll.min(max_scroll);
        line.clear();
        if eff_scroll > 0 {
            let _ = write!(
                line,
                " INTERACTIVE SHELL & TCP :9480 LOG  (UP/DN: Hist | PGUP/PGDN: Scroll +{} | ENTER: Run)",
                eff_scroll
            );
        } else {
            let _ = line.write_str(
                " INTERACTIVE SHELL & TCP :9480 LOG  (UP/DN: History | PGUP/PGDN: Scroll | ENTER: Run)",
            );
        }
        if self.blank_timeout_secs > 0 {
            let idle_s = now_us.saturating_sub(self.last_input_us) / 1_000_000;
            let _ = write!(line, " [IDLE {}/{}s]", idle_s, self.blank_timeout_secs);
        }
        self.put_str(
            mid_end,
            0,
            cols,
            line.as_str(),
            COL_FG_PRIMARY,
            shell_hdr_bg,
        );

        // Rolling console output log (Rows mid_end+1 .. rows-1)
        let show_logs = stored_logs.saturating_sub(eff_scroll).min(log_vis_rows);
        for i in 0..show_logs {
            let offset_from_newest = eff_scroll + (show_logs - 1 - i);
            if let Some(txt) = self.recent_log_line(offset_from_newest) {
                line.clear();
                let _ = line.write_str(txt);
                let row = mid_end + 1 + i;
                let s = line.as_str();
                let fg = if s.starts_with("ERR ") {
                    COL_FG_ERR
                } else if s.starts_with("OK ") {
                    COL_FG_OK
                } else if s.starts_with("lev:") {
                    COL_FG_ACCENT
                } else {
                    COL_FG_PRIMARY
                };
                self.put_str(row, 0, cols, s, fg, COL_BG_DARK);
            }
        }

        // Bottom Row (rows - 1): Editable prompt with block cursor highlight
        let prompt_row = rows - 1;
        self.fill_row_bg(prompt_row, COL_BG_PANEL);
        let mut prompt = StackStr::<64>::new();
        let _ = write!(prompt, "lev:{}> ", self.cwd_str());
        let p_len = prompt.as_str().len().min(cols.saturating_sub(8));
        self.put_str(
            prompt_row,
            0,
            p_len,
            prompt.as_str(),
            COL_FG_ACCENT,
            COL_BG_PANEL,
        );

        let avail_cmd = cols.saturating_sub(p_len + 1);
        let view_start = if self.cmd_cursor >= avail_cmd && avail_cmd > 0 {
            self.cmd_cursor + 1 - avail_cmd
        } else {
            0
        };
        let cmd_bytes = &self.cmd_buf[..self.cmd_len];
        for vis_i in 0..avail_cmd {
            let buf_i = view_start + vis_i;
            let col = p_len + vis_i;
            if col >= cols {
                break;
            }
            let ch = cmd_bytes.get(buf_i).copied().unwrap_or(b' ');
            let is_cursor = self.focus == FocusPane::Shell && buf_i == self.cmd_cursor;
            self.grid.back[prompt_row][col] = if is_cursor {
                Cell {
                    ch,
                    fg: COL_BG_DARK,
                    bg: COL_FG_ACCENT,
                }
            } else {
                Cell {
                    ch,
                    fg: COL_FG_PRIMARY,
                    bg: COL_BG_PANEL,
                }
            };
        }
    }

    /// Return work units (scanlines during background passes, otherwise glyphs).
    /// Zero means synchronized or no budget. Never combine both passes in one turn.
    pub fn flush_dirty_to_gop(&mut self, max_cells: usize) -> usize {
        let fb = match self.fb {
            Some(info) if max_cells > 0 => info,
            _ => return 0,
        };
        let blank = self.screen_blanked;
        let y = if blank {
            self.blank_clear_y
        } else {
            self.margin_y
        };
        if y < fb.height {
            // Budget for full-width writes even on rows with narrow sidebars.
            let pixels = max_cells.saturating_mul(96 * (self.scale as usize).pow(2));
            let rows = (pixels / fb.width.max(1) as usize).clamp(1, 32) as u32;
            let end = y.saturating_add(rows).min(fb.height);
            if blank {
                self.fill_rect_mmio(fb, 0, y, fb.width, end - y, pack_rgb(fb.format, 0, 0, 0));
                self.blank_clear_y = end;
            } else {
                self.paint_margins(fb, y, end);
                self.margin_y = end;
            }
            return (end - y) as usize;
        }
        if blank {
            return 0;
        }
        let total = self.rows.saturating_mul(self.cols);
        if total == 0 || max_cells == 0 {
            return 0;
        }

        let mut flushed = 0usize;
        let mut checked = 0usize;
        let mut idx = self.scan_cursor % total;

        while checked < total && flushed < max_cells {
            let row = idx / self.cols;
            let col = idx % self.cols;
            let desired = self.grid.back[row][col];
            if self.grid.front[row][col] != desired {
                self.grid.front[row][col] = desired;
                self.blit_cell(fb, row, col, desired);
                self.paint_arrow(fb, row, col);
                flushed += 1;
            }
            idx += 1;
            if idx >= total {
                idx = 0;
            }
            checked += 1;
        }
        self.scan_cursor = idx;
        flushed
    }

    fn fill_row_bg(&mut self, row: usize, bg: u8) {
        if row >= self.rows {
            return;
        }
        for c in 0..self.cols {
            self.grid.back[row][c].bg = bg;
            self.grid.back[row][c].ch = b' ';
        }
    }

    fn put_span_bg(&mut self, row: usize, start_col: usize, width: usize, bg: u8) {
        if row >= self.rows {
            return;
        }
        let end = start_col.saturating_add(width).min(self.cols);
        for c in start_col..end {
            self.grid.back[row][c].bg = bg;
            self.grid.back[row][c].ch = b' ';
        }
    }

    fn put_str(&mut self, row: usize, start_col: usize, max_w: usize, s: &str, fg: u8, bg: u8) {
        if row >= self.rows || start_col >= self.cols {
            return;
        }
        let limit = start_col.saturating_add(max_w).min(self.cols);
        let mut col = start_col;
        for b in s.bytes() {
            if col >= limit {
                break;
            }
            self.grid.back[row][col] = Cell {
                ch: if (0x20..=0x7e).contains(&b) { b } else { b'?' },
                fg,
                bg,
            };
            col += 1;
        }
    }

    fn paint_margins(&self, fb: GopFbInfo, start: u32, end: u32) {
        let right = self.origin_x + self.cols as u32 * 8 * self.scale;
        let bottom = self.origin_y + self.rows as u32 * 12 * self.scale;
        let bg = self.palette[COL_BG_DARK as usize];
        for y in start..end {
            if y < self.origin_y || y >= bottom {
                self.fill_rect_mmio(fb, 0, y, fb.width, 1, bg);
            } else {
                self.fill_rect_mmio(fb, 0, y, self.origin_x, 1, bg);
                self.fill_rect_mmio(fb, right, y, fb.width.saturating_sub(right), 1, bg);
            }
        }
    }

    fn blit_cell(&self, fb: GopFbInfo, row: usize, col: usize, cell: Cell) {
        let s = self.scale;
        let cell_w = 8 * s;
        let cell_h = 12 * s;
        let x0 = self
            .origin_x
            .saturating_add((col as u32).saturating_mul(cell_w));
        let y0 = self
            .origin_y
            .saturating_add((row as u32).saturating_mul(cell_h));
        let fg = self.palette.get(cell.fg as usize).copied().unwrap_or(0);
        let bg = self.palette.get(cell.bg as usize).copied().unwrap_or(0);

        let g_idx = if (0x20..=0x7e).contains(&cell.ch) {
            (cell.ch - 0x20) as usize
        } else {
            (b'?' - 0x20) as usize
        };
        let glyph = if cell.ch >= 0x80 {
            tracker::roll_glyph(cell.ch)
        } else {
            FONT8X8_ASCII[g_idx]
        };

        let top_pad = 2 * s;
        for py in 0..top_pad {
            for px in 0..cell_w {
                put_pixel_mmio(fb, x0 + px, y0 + py, bg);
            }
        }
        for gy in 0..8u32 {
            let bits = glyph[gy as usize];
            for gx in 0..8u32 {
                let pix = if ((bits >> (7 - gx)) & 1) != 0 {
                    fg
                } else {
                    bg
                };
                for dy in 0..s {
                    for dx in 0..s {
                        put_pixel_mmio(fb, x0 + gx * s + dx, y0 + top_pad + gy * s + dy, pix);
                    }
                }
            }
        }
        for py in (top_pad + 8 * s)..cell_h {
            for px in 0..cell_w {
                put_pixel_mmio(fb, x0 + px, y0 + py, bg);
            }
        }
    }

    fn fill_rect_mmio(&self, fb: GopFbInfo, x0: u32, y0: u32, w: u32, h: u32, raw_pix: u32) {
        let x_end = x0.saturating_add(w).min(fb.width);
        let y_end = y0.saturating_add(h).min(fb.height);
        let mut y = y0;
        while y < y_end {
            let mut x = x0;
            while x < x_end {
                put_pixel_mmio(fb, x, y, raw_pix);
                x += 1;
            }
            y += 1;
        }
    }
}

#[inline]
fn put_pixel_mmio(fb: GopFbInfo, x: u32, y: u32, raw_pixel: u32) {
    if x >= fb.width || y >= fb.height {
        return;
    }
    let pix_idx = (y as usize)
        .saturating_mul(fb.stride_pixels as usize)
        .saturating_add(x as usize);
    let byte_off = pix_idx.saturating_mul(4);
    if byte_off.saturating_add(4) <= fb.fb_size_bytes {
        let dst = (fb.fb_base_phys as usize).saturating_add(byte_off) as *mut u32;
        // SAFETY: Bounds verified against `width`, `height`, `stride_pixels`, and `fb_size_bytes`;
        // `write_volatile` prevents `&mut` aliasing over linear GOP VRAM MMIO.
        unsafe {
            write_volatile(dst, raw_pixel);
        }
    }
}

#[derive(Debug)]
struct StackStr<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackStr<N> {
    const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> FmtWrite for StackStr<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if self.len >= N {
                break;
            }
            self.buf[self.len] = if (0x20..=0x7e).contains(&b) { b } else { b'?' };
            self.len += 1;
        }
        Ok(())
    }
}

struct HeapTextBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> HeapTextBuf<N> {
    const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> FmtWrite for HeapTextBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let avail = N.saturating_sub(self.len);
        let take = s.len().min(avail);
        if take > 0 {
            self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
            self.len += take;
        }
        Ok(())
    }
}

/// Clean-room 8×8 printable ASCII (`0x20..=0x7E`, MSB = left pixel) bitmap font.
const FONT8X8_ASCII: [[u8; 8]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // ' '
    [0x18, 0x3c, 0x3c, 0x18, 0x18, 0x00, 0x18, 0x00], // '!'
    [0x6c, 0x6c, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00], // '"'
    [0x6c, 0x6c, 0xfe, 0x6c, 0xfe, 0x6c, 0x6c, 0x00], // '#'
    [0x18, 0x3e, 0x60, 0x3c, 0x06, 0x7c, 0x18, 0x00], // '$'
    [0x00, 0xc6, 0xcc, 0x18, 0x30, 0x66, 0xc6, 0x00], // '%'
    [0x38, 0x6c, 0x38, 0x76, 0xdc, 0xcc, 0x76, 0x00], // '&'
    [0x18, 0x18, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00], // '\''
    [0x0c, 0x18, 0x30, 0x30, 0x30, 0x18, 0x0c, 0x00], // '('
    [0x30, 0x18, 0x0c, 0x0c, 0x0c, 0x18, 0x30, 0x00], // ')'
    [0x00, 0x66, 0x3c, 0xff, 0x3c, 0x66, 0x00, 0x00], // '*'
    [0x00, 0x18, 0x18, 0x7e, 0x18, 0x18, 0x00, 0x00], // '+'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30], // ','
    [0x00, 0x00, 0x00, 0x7e, 0x00, 0x00, 0x00, 0x00], // '-'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00], // '.'
    [0x06, 0x0c, 0x18, 0x30, 0x60, 0xc0, 0x80, 0x00], // '/'
    [0x3c, 0x66, 0x6e, 0x76, 0x66, 0x66, 0x3c, 0x00], // '0'
    [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7e, 0x00], // '1'
    [0x3c, 0x66, 0x06, 0x1c, 0x30, 0x66, 0x7e, 0x00], // '2'
    [0x3c, 0x66, 0x06, 0x1c, 0x06, 0x66, 0x3c, 0x00], // '3'
    [0x0c, 0x1c, 0x3c, 0x6c, 0x7e, 0x0c, 0x1e, 0x00], // '4'
    [0x7e, 0x60, 0x7c, 0x06, 0x06, 0x66, 0x3c, 0x00], // '5'
    [0x1c, 0x30, 0x60, 0x7c, 0x66, 0x66, 0x3c, 0x00], // '6'
    [0x7e, 0x66, 0x06, 0x0c, 0x18, 0x18, 0x18, 0x00], // '7'
    [0x3c, 0x66, 0x66, 0x3c, 0x66, 0x66, 0x3c, 0x00], // '8'
    [0x3c, 0x66, 0x66, 0x3e, 0x06, 0x0c, 0x38, 0x00], // '9'
    [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00], // ':'
    [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x30], // ';'
    [0x0c, 0x18, 0x30, 0x60, 0x30, 0x18, 0x0c, 0x00], // '<'
    [0x00, 0x00, 0x7e, 0x00, 0x00, 0x7e, 0x00, 0x00], // '='
    [0x30, 0x18, 0x0c, 0x06, 0x0c, 0x18, 0x30, 0x00], // '>'
    [0x3c, 0x66, 0x06, 0x0c, 0x18, 0x00, 0x18, 0x00], // '?'
    [0x3e, 0x63, 0x7b, 0x7b, 0x7b, 0x60, 0x3e, 0x00], // '@'
    [0x18, 0x3c, 0x66, 0x66, 0x7e, 0x66, 0x66, 0x00], // 'A'
    [0x7c, 0x66, 0x66, 0x7c, 0x66, 0x66, 0x7c, 0x00], // 'B'
    [0x3c, 0x66, 0x60, 0x60, 0x60, 0x66, 0x3c, 0x00], // 'C'
    [0x78, 0x6c, 0x66, 0x66, 0x66, 0x6c, 0x78, 0x00], // 'D'
    [0x7e, 0x60, 0x60, 0x7c, 0x60, 0x60, 0x7e, 0x00], // 'E'
    [0x7e, 0x60, 0x60, 0x7c, 0x60, 0x60, 0x60, 0x00], // 'F'
    [0x3c, 0x66, 0x60, 0x6e, 0x66, 0x66, 0x3e, 0x00], // 'G'
    [0x66, 0x66, 0x66, 0x7e, 0x66, 0x66, 0x66, 0x00], // 'H'
    [0x3c, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3c, 0x00], // 'I'
    [0x1e, 0x0c, 0x0c, 0x0c, 0xcc, 0xcc, 0x78, 0x00], // 'J'
    [0x66, 0x6c, 0x78, 0x70, 0x78, 0x6c, 0x66, 0x00], // 'K'
    [0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7e, 0x00], // 'L'
    [0xc6, 0xee, 0xfe, 0xd6, 0xc6, 0xc6, 0xc6, 0x00], // 'M'
    [0xc6, 0xe6, 0xf6, 0xde, 0xce, 0xc6, 0xc6, 0x00], // 'N'
    [0x3c, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3c, 0x00], // 'O'
    [0x7c, 0x66, 0x66, 0x7c, 0x60, 0x60, 0x60, 0x00], // 'P'
    [0x3c, 0x66, 0x66, 0x66, 0x6e, 0x3c, 0x0e, 0x00], // 'Q'
    [0x7c, 0x66, 0x66, 0x7c, 0x78, 0x6c, 0x66, 0x00], // 'R'
    [0x3c, 0x66, 0x60, 0x3c, 0x06, 0x66, 0x3c, 0x00], // 'S'
    [0x7e, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00], // 'T'
    [0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3c, 0x00], // 'U'
    [0x66, 0x66, 0x66, 0x66, 0x66, 0x3c, 0x18, 0x00], // 'V'
    [0xc6, 0xc6, 0xc6, 0xd6, 0xfe, 0xee, 0xc6, 0x00], // 'W'
    [0x66, 0x66, 0x3c, 0x18, 0x3c, 0x66, 0x66, 0x00], // 'X'
    [0x66, 0x66, 0x66, 0x3c, 0x18, 0x18, 0x18, 0x00], // 'Y'
    [0x7e, 0x06, 0x0c, 0x18, 0x30, 0x60, 0x7e, 0x00], // 'Z'
    [0x3c, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3c, 0x00], // '['
    [0xc0, 0x60, 0x30, 0x18, 0x0c, 0x06, 0x02, 0x00], // '\\'
    [0x3c, 0x0c, 0x0c, 0x0c, 0x0c, 0x0c, 0x3c, 0x00], // ']'
    [0x10, 0x38, 0x6c, 0xc6, 0x00, 0x00, 0x00, 0x00], // '^'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff], // '_'
    [0x30, 0x18, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00], // '`'
    [0x00, 0x00, 0x3c, 0x06, 0x3e, 0x66, 0x3e, 0x00], // 'a'
    [0x60, 0x60, 0x7c, 0x66, 0x66, 0x66, 0x7c, 0x00], // 'b'
    [0x00, 0x00, 0x3c, 0x66, 0x60, 0x66, 0x3c, 0x00], // 'c'
    [0x06, 0x06, 0x3e, 0x66, 0x66, 0x66, 0x3e, 0x00], // 'd'
    [0x00, 0x00, 0x3c, 0x66, 0x7e, 0x60, 0x3c, 0x00], // 'e'
    [0x1c, 0x36, 0x30, 0x7c, 0x30, 0x30, 0x30, 0x00], // 'f'
    [0x00, 0x00, 0x3e, 0x66, 0x66, 0x3e, 0x06, 0x3c], // 'g'
    [0x60, 0x60, 0x7c, 0x66, 0x66, 0x66, 0x66, 0x00], // 'h'
    [0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x3c, 0x00], // 'i'
    [0x06, 0x00, 0x0e, 0x06, 0x06, 0x66, 0x66, 0x3c], // 'j'
    [0x60, 0x60, 0x66, 0x6c, 0x78, 0x6c, 0x66, 0x00], // 'k'
    [0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3c, 0x00], // 'l'
    [0x00, 0x00, 0xec, 0xfe, 0xd6, 0xc6, 0xc6, 0x00], // 'm'
    [0x00, 0x00, 0x7c, 0x66, 0x66, 0x66, 0x66, 0x00], // 'n'
    [0x00, 0x00, 0x3c, 0x66, 0x66, 0x66, 0x3c, 0x00], // 'o'
    [0x00, 0x00, 0x7c, 0x66, 0x66, 0x7c, 0x60, 0x60], // 'p'
    [0x00, 0x00, 0x3e, 0x66, 0x66, 0x3e, 0x06, 0x06], // 'q'
    [0x00, 0x00, 0x7c, 0x66, 0x60, 0x60, 0x60, 0x00], // 'r'
    [0x00, 0x00, 0x3e, 0x60, 0x3c, 0x06, 0x7c, 0x00], // 's'
    [0x18, 0x18, 0x7e, 0x18, 0x18, 0x18, 0x0e, 0x00], // 't'
    [0x00, 0x00, 0x66, 0x66, 0x66, 0x66, 0x3e, 0x00], // 'u'
    [0x00, 0x00, 0x66, 0x66, 0x66, 0x3c, 0x18, 0x00], // 'v'
    [0x00, 0x00, 0xc6, 0xc6, 0xd6, 0xfe, 0x6c, 0x00], // 'w'
    [0x00, 0x00, 0x66, 0x3c, 0x18, 0x3c, 0x66, 0x00], // 'x'
    [0x00, 0x00, 0x66, 0x66, 0x66, 0x3e, 0x06, 0x7c], // 'y'
    [0x00, 0x00, 0x7e, 0x0c, 0x18, 0x30, 0x7e, 0x00], // 'z'
    [0x0e, 0x18, 0x18, 0x70, 0x18, 0x18, 0x0e, 0x00], // '{'
    [0x18, 0x18, 0x18, 0x00, 0x18, 0x18, 0x18, 0x00], // '|'
    [0x70, 0x18, 0x18, 0x0e, 0x18, 0x18, 0x70, 0x00], // '}'
    [0x76, 0xdc, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // '~'
];

#[cfg(test)]
mod tests {
    use alloc::vec;
    use core::net::{Ipv4Addr, SocketAddrV4};

    use rnet_efi::uefi_ffi::GopPixelFormat;

    use super::*;
    use crate::dsp_engine::BareMetalDspEngine;
    use crate::fat_fs::MemFatVolume;
    use crate::router::{RouterConfig, SynthFabricConfig, DEFAULT_BYTEBUS_PORT};

    fn make_test_router() -> DualFabricRouter {
        DualFabricRouter::new(RouterConfig {
            control_ip: Ipv4Addr::new(192, 168, 77, 2),
            bytebus_port: DEFAULT_BYTEBUS_PORT,
            control_peer: SocketAddrV4::new(Ipv4Addr::new(192, 168, 77, 1), 9_488),
            synth_fabric: Some(SynthFabricConfig {
                local_ip: Ipv4Addr::new(192, 168, 78, 2),
                synth_peer: SocketAddrV4::new(Ipv4Addr::new(192, 168, 78, 1), DEFAULT_BYTEBUS_PORT),
                prf_secret: [0x78; 16],
            }),
            tx_stream: 1,
            rx_stream: 3,
            receive_selected: true,
            session_entropy: 0x1234_5678,
            control_prf_secret: [0x42; 16],
        })
        .unwrap()
    }

    #[test]
    fn decode_efi_key_maps_ascii_control_and_function_scan_codes() {
        assert_eq!(
            decode_efi_key(EfiInputKey {
                scan_code: 0,
                unicode_char: b'B' as u16
            }),
            Some(ConsoleKey::Char(b'B'))
        );
        assert_eq!(
            decode_efi_key(EfiInputKey {
                scan_code: 0,
                unicode_char: 0x0009
            }),
            Some(ConsoleKey::Tab)
        );
        assert_eq!(
            decode_efi_key(EfiInputKey {
                scan_code: 0,
                unicode_char: 0x000d
            }),
            Some(ConsoleKey::Enter)
        );
        assert_eq!(
            decode_efi_key(EfiInputKey {
                scan_code: 0x0001,
                unicode_char: 0
            }),
            Some(ConsoleKey::Up)
        );
        assert_eq!(
            decode_efi_key(EfiInputKey {
                scan_code: 0x000c,
                unicode_char: 0
            }),
            Some(ConsoleKey::F2)
        );
        assert_eq!(
            decode_efi_key(EfiInputKey {
                scan_code: 0x0012,
                unicode_char: 0
            }),
            Some(ConsoleKey::F8)
        );
    }

    #[test]
    fn hp_initial_and_wake_background_are_incremental() {
        let mut vram = vec![u32::MAX; 1376 * 768];
        let fb = GopFbInfo {
            fb_base_phys: vram.as_mut_ptr() as u64,
            fb_size_bytes: vram.len() * 4,
            width: 1366,
            height: 768,
            stride_pixels: 1376,
            format: GopPixelFormat::Bgrx8,
        };
        let mut console = WorkstationConsole::new(Some(fb));
        for _ in 0..2 {
            vram.fill(u32::MAX);
            assert_eq!(console.flush_dirty_to_gop(0), 0);
            assert_eq!(console.margin_y, 0);
            let rows = console.flush_dirty_to_gop(32);
            assert!((1..=32).contains(&rows));
            assert!(vram[rows * 1376..].iter().all(|&x| x == u32::MAX));
            for _ in 0..1200 {
                if console.flush_dirty_to_gop(32) == 0 {
                    break;
                }
            }
            assert_eq!(console.flush_dirty_to_gop(32), 0);
            for row in vram.chunks_exact(1376) {
                assert!(row[..1366].iter().all(|&x| x != u32::MAX));
                assert!(row[1366..].iter().all(|&x| x == u32::MAX));
            }
            console.set_screen_blanked(true);
            console.set_screen_blanked(false);
        }
    }

    #[test]
    fn shell_and_browser_save_load_navigate_and_flush_bounded_gop_cells() {
        let mut vram = vec![0u32; 800 * 600];
        let fb = GopFbInfo {
            fb_base_phys: vram.as_mut_ptr() as u64,
            fb_size_bytes: vram.len() * 4,
            width: 800,
            height: 600,
            stride_pixels: 800,
            format: GopPixelFormat::Bgrx8,
        };
        let mut console = WorkstationConsole::new(Some(fb));
        let mut router = make_test_router();
        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let mut vol = MemFatVolume::new_with_boot_layout(b"LEVIATHAN-LIVE-1");
        console.reload_browser(&mut vol);

        let timing = dsp.audio_timing(0);
        let heap = ArenaStats::default();

        // Type `BPM 136.5` via simulated SimpleTextInput keystrokes + Enter!
        for &b in b"BPM 136.5" {
            console.handle_key(
                ConsoleKey::Char(b),
                &mut router,
                &mut dsp,
                &mut vol,
                Some(0x55),
                timing,
                heap,
                100_000,
            );
        }
        console.handle_key(
            ConsoleKey::Enter,
            &mut router,
            &mut dsp,
            &mut vol,
            Some(0x55),
            timing,
            heap,
            100_000,
        );
        assert_eq!(dsp.bpm_tenths(), 1_365);
        // Local shell STATUS must never increment remote wire `tcp_inspections`.
        assert!(console.execute_shell_line(
            "STATUS",
            &mut router,
            &mut dsp,
            &mut vol,
            Some(0x55),
            timing,
            heap,
            100_000
        ));
        assert_eq!(router.metrics().tcp_inspections, 0);
        assert!(router.metrics().local_commands >= 2);

        // Configure lane 0 + route, mkdir /SETS, and SAVE /SETS/CLUB.CFG.
        assert!(console.execute_shell_line(
            "LANE 0 MACHINE esq1",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000
        ));
        assert!(console.execute_shell_line(
            "ROUTE SET ctrl0 192.168.77.1:9488 2 synth1 192.168.78.1:9489 102 xor:0x5a",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000
        ));
        assert!(console.execute_shell_line(
            "MKDIR /SETS",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000
        ));
        assert!(console.execute_shell_line(
            "SAVE /SETS/CLUB.CFG",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000
        ));

        // Mutate state away, then switch to Browser pane via TAB, enter `SETS`, and press Enter on `CLUB.CFG`!
        assert!(console.execute_shell_line(
            "BPM 90.0",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000
        ));
        assert!(console.execute_shell_line(
            "ROUTE CLEAR",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000
        ));
        assert_eq!(dsp.bpm_tenths(), 900);
        assert_eq!(router.route_count(), 0);

        // In `/`, sorted directory entries start with `[DIR] EFI` (0), `[DIR] SETS` (1).
        console.handle_key(
            ConsoleKey::Tab,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000,
        );
        assert_eq!(console.focus(), FocusPane::Browser);
        console.handle_key(
            ConsoleKey::Down,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000,
        );
        console.handle_key(
            ConsoleKey::Enter,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000,
        );
        assert_eq!(console.cwd_str(), "/SETS");

        // In `/SETS`, index 0 is `[DIR] ..`, index 1 is `CLUB.CFG` -> press Down + Enter to execute script!
        console.handle_key(
            ConsoleKey::Down,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000,
        );
        console.handle_key(
            ConsoleKey::Enter,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            100_000,
        );
        assert_eq!(dsp.bpm_tenths(), 1_365);
        assert_eq!(router.route_count(), 1);
        assert_eq!(dsp.lane_snapshot(0).unwrap().machine_slug, "esq1");

        // Refresh shadow grid and verify bounded 128-cell dirty flush writes GOP pixels cleanly!
        console.refresh_shadow_grid(&router, &dsp, 2, Some(0x55), timing, heap, 100_000);
        let first_flush = console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET);
        assert!((1..=32).contains(&first_flush));
        let mut guard_turns = 0usize;
        while console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET) > 0 {
            guard_turns += 1;
            assert!(guard_turns < 160);
        }
        // Once synced, unchanged grid performs 0 MMIO writes!
        assert_eq!(console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET), 0);
        assert!(vram.iter().any(|&px| px != 0));
    }

    #[test]
    fn f12_and_blank_command_wipe_gop_to_black_in_bounded_strips_and_wake_safely() {
        assert_eq!(
            decode_efi_key(EfiInputKey {
                scan_code: 0x0016,
                unicode_char: 0
            }),
            Some(ConsoleKey::F12)
        );

        let mut vram = vec![0u32; 800 * 600];
        let fb = GopFbInfo {
            fb_base_phys: vram.as_mut_ptr() as u64,
            fb_size_bytes: vram.len() * 4,
            width: 800,
            height: 600,
            stride_pixels: 800,
            format: GopPixelFormat::Bgrx8,
        };
        let mut console = WorkstationConsole::new(Some(fb));
        let mut router = make_test_router();
        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let mut vol = MemFatVolume::new_with_boot_layout(b"LEVIATHAN-LIVE-1");
        vol.write_file(
            "/KEEP.CFG",
            b"BPM 128.0
",
        )
        .unwrap();
        console.reload_browser(&mut vol);

        let timing = dsp.audio_timing(0);
        let heap = ArenaStats::default();

        // Paint active UI first so framebuffer is populated with non-black pixels.
        console.refresh_shadow_grid(&router, &dsp, 2, Some(0x55), timing, heap, 50_000);
        while console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET) > 0 {}
        assert!(vram.iter().any(|&px| px != 0));

        // Switch focus to Browser and select KEEP.CFG, then press F12 to blank screen!
        console.handle_key(
            ConsoleKey::Tab,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            60_000,
        );
        console.handle_key(
            ConsoleKey::Down,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            60_000,
        );
        console.handle_key(
            ConsoleKey::F12,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            60_000,
        );
        assert!(console.is_screen_blanked());

        // Incremental scanline wipe must black out all 800x600 pixels without unbounded single-turn bursts.
        let mut wipe_turns = 0usize;
        while console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET) > 0 {
            wipe_turns += 1;
            assert!(wipe_turns <= 160);
        }
        assert!(
            wipe_turns >= 10,
            "expected bounded multi-turn scanline wipe, got {wipe_turns}"
        );
        assert!(
            vram.iter().all(|&px| px == 0),
            "all GOP pixels must be pitch-black #000000"
        );
        assert_eq!(console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET), 0);

        // Pressing F8 (delete) while blanked must ONLY wake the display without deleting KEEP.CFG!
        console.handle_key(
            ConsoleKey::F8,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            70_000,
        );
        assert!(!console.is_screen_blanked());
        let mut tmp = [0u8; 32];
        assert!(vol.read_file("/KEEP.CFG", &mut tmp).is_ok());

        // Repaint after wake restores visible TUI pixels, and `BLANK ON` / `BLANK OFF` shell commands toggle state.
        console.refresh_shadow_grid(&router, &dsp, 2, Some(0x55), timing, heap, 75_000);
        while console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET) > 0 {}
        assert!(vram.iter().any(|&px| px != 0));

        assert!(console.execute_shell_line(
            "BLANK ON",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            80_000
        ));
        assert!(console.is_screen_blanked());
        assert!(console.execute_shell_line(
            "BLANK OFF",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            90_000
        ));
        assert!(!console.is_screen_blanked());
    }

    #[test]
    fn gop_shell_displays_scrollable_hda_dump_and_saves_to_fat32() {
        use crate::hda::{
            classify_hda_pci_role, HdaCodecEntry, HdaDacNode, HdaMuxPathKind, HdaPciCandidate,
            HdaPciScanReport, HdaPinRoute, HdaRouteNode, HdaTopologyReport,
            HDA_FMT_48K_16BIT_STEREO, HDA_PIN_CTL_OUT_HP,
        };
        use rnet_efi::acpi::PciBdf;

        let mut console = WorkstationConsole::new(None);
        let mut router = make_test_router();
        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let mut vol = MemFatVolume::new_with_boot_layout(b"LEVIATHAN-LIVE-1");
        let timing = dsp.audio_timing(0);
        let heap = ArenaStats::default();

        let mut pci = HdaPciScanReport::empty();
        let r_gpu = classify_hda_pci_role(0x1002, 0x15de, 0x04, 0x03).unwrap();
        let r_amd = classify_hda_pci_role(0x1022, 0x15e3, 0x04, 0x03).unwrap();
        pci.record_candidate(HdaPciCandidate {
            bdf: PciBdf::new(0, 0, 1, 1),
            vendor_id: 0x1002,
            device_id: 0x15de,
            base_class: 0x04,
            sub_class: 0x03,
            bar0_phys: 0xfebc_0000,
            role: r_gpu,
            priority: r_gpu.priority(),
            selected: false,
        });
        pci.record_candidate(HdaPciCandidate {
            bdf: PciBdf::new(0, 0, 9, 2),
            vendor_id: 0x1022,
            device_id: 0x15e3,
            base_class: 0x04,
            sub_class: 0x03,
            bar0_phys: 0xfebf_8000,
            role: r_amd,
            priority: r_amd.priority(),
            selected: true,
        });

        let mut topo = HdaTopologyReport::empty();
        topo.pci = pci;
        topo.statests_mask = 0x0001;
        topo.active_cad = 0;
        topo.active_afg_nid = 0x01;
        topo.active_vendor_device_id = 0x10ec_0257;
        topo.active_subsystem_id = 0x17aa_5084;
        topo.dac_total = 2;
        topo.pin_total = 2;
        topo.codecs[0] = HdaCodecEntry {
            cad: 0,
            vendor_device_id: 0x10ec_0257,
            revision_id: 0x0010_0002,
            subsystem_id: 0x17aa_5084,
            afg_nid: 0x01,
            is_hdmi: false,
            selected: true,
        };
        topo.codec_count = 1;
        topo.dacs[0] = HdaDacNode {
            nid: 0x02,
            digital: false,
            stream_tag: 1,
            format: HDA_FMT_48K_16BIT_STEREO,
            out_amp_0db_step: Some(0x57),
        };
        topo.dacs[1] = HdaDacNode {
            nid: 0x03,
            digital: false,
            stream_tag: 1,
            format: HDA_FMT_48K_16BIT_STEREO,
            out_amp_0db_step: Some(0x57),
        };
        topo.dac_len = 2;
        topo.nodes[0] = HdaRouteNode {
            nid: 0x0c,
            is_selector: false,
            dac_fed: true,
            selected_idx: None,
            selected_nid: None,
            conn_len: 2,
            conn: [0x02, 0x0b, 0, 0, 0, 0, 0, 0],
        };
        topo.node_len = 1;
        topo.pins[0] = HdaPinRoute {
            nid: 0x14,
            def_cfg: 0x9017_0110,
            pin_cap: 0x0001_0014,
            pin_ctl: HDA_PIN_CTL_OUT_HP,
            eapd_byte: crate::hda::HDA_EAPD_ENABLE,
            out_amp_muted: false,
            overridden: false,
            selected_idx: Some(0),
            selected_nid: Some(0x0c),
            path_kind: HdaMuxPathKind::DacFedNode,
            conn_len: 2,
            conn: [0x0c, 0x0d, 0, 0, 0, 0, 0, 0],
        };
        topo.pins[1] = HdaPinRoute {
            nid: 0x21,
            def_cfg: 0x0221_1020,
            pin_cap: 0x0001_001c,
            pin_ctl: HDA_PIN_CTL_OUT_HP,
            eapd_byte: crate::hda::HDA_EAPD_ENABLE,
            out_amp_muted: false,
            overridden: false,
            selected_idx: Some(1),
            selected_nid: Some(0x03),
            path_kind: HdaMuxPathKind::DirectAnalogDac,
            conn_len: 2,
            conn: [0x0c, 0x03, 0, 0, 0, 0, 0, 0],
        };
        topo.pin_len = 2;
        router.set_hda_topology(topo);

        assert!(console.execute_shell_line(
            "HDA_DUMP",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            10_000,
        ));
        assert!(console
            .recent_log_line(0)
            .unwrap()
            .starts_with("OK HDA_DUMP pci=2/2 statests=0x0001 cad=0 id=10ec:0257"));

        // PageUp in Shell pane scrolls up to reveal earlier `HDA_PCI` lines in the 32-line ring!
        console.handle_key(
            ConsoleKey::PageUp,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            11_000,
        );
        console.refresh_shadow_grid(&router, &dsp, 2, None, timing, heap, 11_000);
        let mut found_scroll_hdr = false;
        let mut row_buf = [0u8; MAX_GRID_COLS];
        for r in 0..MAX_GRID_ROWS {
            let n = console.copy_back_row_ascii(r, &mut row_buf);
            if n > 0 {
                let s = core::str::from_utf8(&row_buf[..n]).unwrap_or("");
                if s.contains("Scroll +") {
                    found_scroll_hdr = true;
                }
            }
        }
        assert!(
            found_scroll_hdr,
            "expected shell scroll indicator after PageUp"
        );
        console.handle_key(
            ConsoleKey::PageDown,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            12_000,
        );

        // Save full HDA dump directly to FAT32 USB stick for offline laptop inspection!
        assert!(console.execute_shell_line(
            "HDA_DUMP SAVE /HDA.TXT",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            15_000,
        ));
        let mut saved = [0u8; 2048];
        let saved_len = vol.read_file("/HDA.TXT", &mut saved).unwrap();
        let saved_str = core::str::from_utf8(&saved[..saved_len]).unwrap();
        assert!(saved_str.contains("HDA_PCI idx=1 bdf=0000:00:09.2 id=1022:15e3"));
        assert!(saved_str.contains("HDA_PIN nid=0x21 dev=hp_out"));

        // Override speaker pin 0x14 live from GOP shell and save `/QUIRK.CFG` via `SAVE`!
        assert!(console.execute_shell_line(
            "HDA_PIN_MUX 0x14 MUX 1 CTL 0xc0 EAPD BTL",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            16_000,
        ));
        assert!(console.recent_log_line(0).unwrap().contains(
            "OK HDA_PIN_MUX nid=0x14 ctl=0xc0 eapd=0x03 amp=unmuted mux=1->0x0d(override)"
        ));
        assert_eq!(router.pending_hda_override_count(), 1);
        assert!(console.execute_shell_line(
            "SAVE /QUIRK.CFG",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            17_000,
        ));
        let mut cfg_buf = [0u8; 2048];
        let cfg_len = vol.read_file("/QUIRK.CFG", &mut cfg_buf).unwrap();
        let cfg_str = core::str::from_utf8(&cfg_buf[..cfg_len]).unwrap();
        assert!(cfg_str.contains("HDA_PIN_MUX 0x14 MUX 1 CTL 0xc0 EAPD 0x03 AMP UNMUTE"));
    }

    #[test]
    fn blank_timeout_auto_blanks_after_idle_seconds_and_resets_on_key_input() {
        let mut vram = vec![0u32; 800 * 600];
        let fb = GopFbInfo {
            fb_base_phys: vram.as_mut_ptr() as u64,
            fb_size_bytes: vram.len() * 4,
            width: 800,
            height: 600,
            stride_pixels: 800,
            format: GopPixelFormat::Bgrx8,
        };
        let mut console = WorkstationConsole::new(Some(fb));
        let mut router = make_test_router();
        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let mut vol = MemFatVolume::new_with_boot_layout(b"LEVIATHAN-LIVE-1");
        vol.write_file(
            "/STAGE.CFG",
            b"BPM 130.0
",
        )
        .unwrap();
        console.reload_browser(&mut vol);

        let timing = dsp.audio_timing(0);
        let heap = ArenaStats::default();

        // Paint active TUI at t = 5.0s uptime (`5_000_000 us`), then arm `BLANK TIMEOUT 10`!
        console.refresh_shadow_grid(&router, &dsp, 2, Some(0x55), timing, heap, 5_000_000);
        while console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET) > 0 {}
        assert!(vram.iter().any(|&px| px != 0));

        assert!(console.execute_shell_line(
            "BLANK TIMEOUT 10",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            5_000_000,
        ));
        assert_eq!(console.blank_timeout_secs(), 10);
        assert_eq!(router.blank_timeout_secs(), 10);
        assert!(!console.is_screen_blanked());

        // At t = 12.0s (7s since arming < 10s), screen must remain awake.
        assert!(!console.poll_idle_blank(&mut router, 12_000_000));
        assert!(!console.is_screen_blanked());

        // Keystroke at t = 12.0s switches focus to Browser, selects STAGE.CFG, and resets the 10s timer!
        console.handle_key(
            ConsoleKey::Tab,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            12_000_000,
        );
        console.handle_key(
            ConsoleKey::Down,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            12_000_000,
        );

        // At t = 21.999999s (9.999999s since keystroke), still awake!
        assert!(!console.poll_idle_blank(&mut router, 21_999_999));
        assert!(!console.is_screen_blanked());

        // At t = 22.0s (exact 10.0s idle), auto-blank triggers and bounded scanline wipe clears VRAM!
        assert!(console.poll_idle_blank(&mut router, 22_000_000));
        assert!(console.is_screen_blanked());
        assert!(router.is_screen_blanked());
        while console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET) > 0 {}
        assert!(vram.iter().all(|&px| px == 0));

        // Pressing F8 at t = 30.0s wakes the screen WITHOUT deleting STAGE.CFG, and restarts the 10s countdown!
        console.handle_key(
            ConsoleKey::F8,
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            30_000_000,
        );
        assert!(!console.is_screen_blanked());
        assert!(!router.is_screen_blanked());
        let mut buf = [0u8; 32];
        assert!(vol.read_file("/STAGE.CFG", &mut buf).is_ok());

        // At t = 39.5s (9.5s since wake), still awake; at t = 40.0s, auto-blanks again!
        assert!(!console.poll_idle_blank(&mut router, 39_500_000));
        assert!(console.poll_idle_blank(&mut router, 40_000_000));
        assert!(console.is_screen_blanked());

        // Remote `TCP :9480` / router `BLANK OFF` + `BLANK TIMEOUT OFF` wakes and disables auto-blank!
        let mut out = alloc::string::String::new();
        router.exec_command_line(
            "BLANK OFF",
            &mut dsp,
            None,
            timing,
            heap,
            41_000_000,
            &mut out,
        );
        router.exec_command_line(
            "BLANK TIMEOUT OFF",
            &mut dsp,
            None,
            timing,
            heap,
            41_000_000,
            &mut out,
        );
        assert!(!console.poll_idle_blank(&mut router, 41_000_000));
        assert!(!console.is_screen_blanked());
        assert_eq!(console.blank_timeout_secs(), 0);
        assert!(!console.poll_idle_blank(&mut router, 100_000_000));
    }

    #[test]
    fn autorun_cfg_with_net_cfg_overrides_stage_ips_and_updates_gop_panel() {
        let mut console = WorkstationConsole::new(None);
        let mut router = make_test_router();
        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let mut vol = MemFatVolume::new_with_boot_layout(b"LEVIATHAN-LIVE-1");
        let timing = dsp.audio_timing(0);
        let heap = ArenaStats::default();

        let autorun = b"# Stage network + preset boot profile
NET_CFG ctrl0 IP 10.10.0.2/24 GW 10.10.0.1 PEER 10.10.0.10:9488
NET_CFG synth1 IP 10.11.0.2/24 PEER 10.11.0.20:9489
ROUTE CLEAR
ROUTE SET ctrl0 10.10.0.10:9488 2 synth1 10.11.0.20:9489 102 id
BLANK TIMEOUT 60
";
        vol.write_file("/AUTORUN.CFG", autorun).unwrap();

        assert!(console.execute_shell_line(
            "LOAD /AUTORUN.CFG",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            0,
        ));
        let (c_net, s_net) = router.take_pending_l2_reconfig().unwrap();
        assert_eq!(c_net.local_ip, core::net::Ipv4Addr::new(10, 10, 0, 2));
        assert_eq!(c_net.gateway, Some(core::net::Ipv4Addr::new(10, 10, 0, 1)));
        assert_eq!(c_net.peer, "10.10.0.10:9488".parse().unwrap());
        let s_net = s_net.unwrap();
        assert_eq!(s_net.local_ip, core::net::Ipv4Addr::new(10, 11, 0, 2));
        assert_eq!(s_net.peer, "10.11.0.20:9489".parse().unwrap());
        assert_eq!(console.blank_timeout_secs(), 60);
        assert_eq!(router.route_count(), 1);

        // Verify GOP shadow grid renders live `C0:10.10.0.2` and `SAVE /STAGE_OUT.CFG` round-trips `NET_CFG`!
        console.refresh_shadow_grid(&router, &dsp, 2, Some(0x33), timing, heap, 1_000_000);
        let mut saw_c0_ip = false;
        let mut row_buf = [0u8; MAX_GRID_COLS];
        for r in 0..MAX_GRID_ROWS {
            let n = console.copy_back_row_ascii(r, &mut row_buf);
            if n > 0 {
                let s = core::str::from_utf8(&row_buf[..n]).unwrap_or("");
                if s.contains("C0:10.10.0.2") {
                    saw_c0_ip = true;
                }
            }
        }
        assert!(
            saw_c0_ip,
            "GOP panel must display active ControlPort0 stage IP"
        );

        assert!(console.execute_shell_line(
            "SAVE /STAGE_OUT.CFG",
            &mut router,
            &mut dsp,
            &mut vol,
            None,
            timing,
            heap,
            2_000_000,
        ));
        let mut saved = [0u8; 4096];
        let len = vol.read_file("/STAGE_OUT.CFG", &mut saved).unwrap();
        let saved_s = core::str::from_utf8(&saved[..len]).unwrap();
        assert!(saved_s.contains("NET_CFG ctrl0 IP 10.10.0.2/24 GW 10.10.0.1 PEER 10.10.0.10:9488"));
        assert!(saved_s.contains("NET_CFG synth1 IP 10.11.0.2/24 GW NONE PEER 10.11.0.20:9489"));
    }
}
