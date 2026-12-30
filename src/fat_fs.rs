// SPDX-License-Identifier: BSD-3-Clause
//! Clean-room UEFI `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL` + `EFI_FILE_PROTOCOL`
//! FAT32 volume wrapper and `no_std` in-memory fallback volume for interactive
//! directory browsing, `.CFG` live patch/route snapshots, and boot-time
//! `/AUTORUN.CFG` script execution.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::ptr::null_mut;

use rnet_efi::uefi_ffi::{EfiGuid, EfiStatus, EFI_SUCCESS};

/// Maximum canonical UTF-8/ASCII path length (`/SETS/TECHNO_01.CFG`).
pub const MAX_PATH_BYTES: usize = 128;
/// Maximum single directory entry filename length in bytes.
pub const MAX_ENTRY_NAME_BYTES: usize = 48;
/// Maximum entries returned in a single directory listing snapshot.
pub const MAX_DIR_ENTRIES: usize = 64;
/// Space for all 1,024 automation curves plus the base score and FX.
pub(crate) const MAX_SCORE_BYTES: usize = 48 * 1024;
/// Maximum script or text file payload read into memory (`32 KiB`).
pub const MAX_FILE_READ_BYTES: usize = 32 * 1024;

/// `EFI_FILE_INFO_ID` (`09576e92-6d3f-11d2-8e39-00a0c969723b`, `UefiSpec.h` §13.5).
pub const EFI_FILE_INFO_GUID: EfiGuid = EfiGuid {
    data1: 0x0957_6e92,
    data2: 0x6d3f,
    data3: 0x11d2,
    data4: [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
};

pub const EFI_FILE_MODE_READ: u64 = 0x0000_0000_0000_0001;
pub const EFI_FILE_MODE_WRITE: u64 = 0x0000_0000_0000_0002;
pub const EFI_FILE_MODE_CREATE: u64 = 0x8000_0000_0000_0000;
pub const EFI_FILE_READ_ONLY: u64 = 0x0000_0000_0000_0001;
pub const EFI_FILE_DIRECTORY: u64 = 0x0000_0000_0000_0010;

/// Filesystem error returned by [`FatVolume`] operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatFsError {
    InvalidPath,
    NotFound,
    IsDirectory,
    NotDirectory,
    ProtectedFile,
    DirectoryNotEmpty,
    ReadOnlyOrDenied,
    TooLarge,
    IoFailure,
}

impl FatFsError {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidPath => "invalid_path",
            Self::NotFound => "not_found",
            Self::IsDirectory => "is_directory",
            Self::NotDirectory => "not_directory",
            Self::ProtectedFile => "protected_boot_file",
            Self::DirectoryNotEmpty => "directory_not_empty",
            Self::ReadOnlyOrDenied => "access_denied",
            Self::TooLarge => "file_too_large",
            Self::IoFailure => "io_failure",
        }
    }
}

impl fmt::Display for FatFsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fixed-capacity directory entry metadata suitable for zero-heap TUI rendering.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FatDirEntry {
    name: [u8; MAX_ENTRY_NAME_BYTES],
    name_len: usize,
    pub is_dir: bool,
    pub size_bytes: u64,
}

impl fmt::Debug for FatDirEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FatDirEntry")
            .field("name", &self.name())
            .field("is_dir", &self.is_dir)
            .field("size_bytes", &self.size_bytes)
            .finish()
    }
}

impl FatDirEntry {
    pub const fn empty() -> Self {
        Self {
            name: [0u8; MAX_ENTRY_NAME_BYTES],
            name_len: 0,
            is_dir: false,
            size_bytes: 0,
        }
    }

    pub fn new(name_str: &str, is_dir: bool, size_bytes: u64) -> Option<Self> {
        let bytes = name_str.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_ENTRY_NAME_BYTES {
            return None;
        }
        let mut entry = Self::empty();
        entry.name[..bytes.len()].copy_from_slice(bytes);
        entry.name_len = bytes.len();
        entry.is_dir = is_dir;
        entry.size_bytes = size_bytes;
        Some(entry)
    }

    #[inline]
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("")
    }
}

pub fn tracker_file(name: &str) -> bool {
    matches!(name, "SCOREA.LVT" | "SCOREB.LVT")
        || matches!(
            name.as_bytes(),
            [
                b'S',
                b'O',
                b'N',
                b'G',
                b'0'..=b'9',
                b'0'..=b'9',
                b'.',
                b'L',
                b'V',
                b'T'
            ] | [
                b'T',
                b'A',
                b'K',
                b'E',
                b'0'..=b'9',
                b'0'..=b'9',
                b'.',
                b'W',
                b'A',
                b'V'
            ]
        )
}

/// Abstract FAT32 / boot-partition filesystem interface shared by UEFI firmware
/// (`UefiFatVolume`) and deterministic host / RAM fallback tests (`MemFatVolume`).
pub trait FatVolume {
    /// A real-time session can temporarily prohibit synchronous firmware calls.
    fn available(&self) -> bool {
        true
    }
    fn volatile(&self) -> bool {
        false
    }
    fn list_dir(
        &mut self,
        canonical_dir: &str,
        out: &mut [FatDirEntry; MAX_DIR_ENTRIES],
    ) -> Result<usize, FatFsError>;

    /// Only expose recognized root entries, including on restricted workstations.
    /// The flag indicates the root listing reached its limit and may be incomplete.
    fn tracker_files(&mut self) -> Result<(Vec<FatDirEntry>, bool), FatFsError> {
        let mut entries = [FatDirEntry::empty(); MAX_DIR_ENTRIES];
        let n = self.list_dir("/", &mut entries)?;
        let mut files = Vec::new();
        for entry in &entries[..n] {
            let name = entry.name().to_ascii_uppercase();
            if !entry.is_dir && tracker_file(&name) {
                files.push(FatDirEntry::new(&name, false, entry.size_bytes).unwrap());
            }
        }
        files.sort_unstable_by(|a, b| a.name().cmp(b.name()));
        Ok((files, n >= MAX_DIR_ENTRIES))
    }

    fn read_file(&mut self, canonical_path: &str, buf: &mut [u8]) -> Result<usize, FatFsError>;

    fn write_file(&mut self, canonical_path: &str, data: &[u8]) -> Result<(), FatFsError>;

    fn mkdir(&mut self, canonical_path: &str) -> Result<(), FatFsError>;

    fn delete_path(&mut self, canonical_path: &str) -> Result<(), FatFsError>;
}

/// Resolves `input` (absolute `/...` or relative to `cwd`) into a normalized,
/// slash-prefixed canonical ASCII path (`"/"` or `"/FOO/BAR.CFG"`) inside `out`.
pub fn resolve_fat_path(
    cwd: &str,
    input: &str,
    out: &mut [u8; MAX_PATH_BYTES],
) -> Result<usize, FatFsError> {
    let trimmed = input.trim();
    let mut depth = 0usize;
    let mut seg_starts = [0usize; 32];
    let mut seg_lens = [0usize; 32];
    let mut scratch = [0u8; MAX_PATH_BYTES];
    let mut scratch_used = 0usize;

    let mut push_segments = |raw: &str| -> Result<(), FatFsError> {
        for part in raw.split(|c| c == '/' || c == '\\') {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." {
                if depth > 0 {
                    depth -= 1;
                    scratch_used = seg_starts[depth];
                }
                continue;
            }
            let pb = part.as_bytes();
            if pb.len() > MAX_ENTRY_NAME_BYTES || depth >= seg_starts.len() {
                return Err(FatFsError::InvalidPath);
            }
            for &b in pb {
                if !(0x20..=0x7e).contains(&b)
                    || matches!(b, b'*' | b'?' | b'"' | b'<' | b'>' | b'|' | b':')
                {
                    return Err(FatFsError::InvalidPath);
                }
            }
            if scratch_used + pb.len() > scratch.len() {
                return Err(FatFsError::InvalidPath);
            }
            seg_starts[depth] = scratch_used;
            seg_lens[depth] = pb.len();
            scratch[scratch_used..scratch_used + pb.len()].copy_from_slice(pb);
            scratch_used += pb.len();
            depth += 1;
        }
        Ok(())
    };

    let is_abs = trimmed.starts_with('/') || trimmed.starts_with('\\');
    if !is_abs {
        push_segments(cwd)?;
    }
    if !trimmed.is_empty() {
        push_segments(trimmed)?;
    }

    if depth == 0 {
        out[0] = b'/';
        return Ok(1);
    }

    let mut pos = 0usize;
    for idx in 0..depth {
        let len = seg_lens[idx];
        if pos + 1 + len > out.len() {
            return Err(FatFsError::InvalidPath);
        }
        out[pos] = b'/';
        pos += 1;
        let start = seg_starts[idx];
        out[pos..pos + len].copy_from_slice(&scratch[start..start + len]);
        pos += len;
    }
    Ok(pos)
}

/// Returns `true` if `canonical_path` names a protected UEFI boot artifact or
/// active telemetry log that interactive `SAVE`/`RM` commands must never overwrite
/// or unlink.
pub fn is_protected_boot_path(canonical_path: &str) -> bool {
    let p = canonical_path.trim();
    p == "/"
        || p.eq_ignore_ascii_case("/EFI")
        || p.eq_ignore_ascii_case("/EFI/BOOT")
        || p.eq_ignore_ascii_case("/EFI/BOOT/BOOTX64.EFI")
        || p.eq_ignore_ascii_case("/RNET.TAG")
        || (p.len() == 12
            && p.as_bytes()[..4].eq_ignore_ascii_case(b"/LEV")
            && p.as_bytes()[4..8].iter().all(u8::is_ascii_digit)
            && p.as_bytes()[8..].eq_ignore_ascii_case(b".TXT"))
}

/// Returns `true` if `name` has a replayable workstation script extension
/// (`.CFG`, `.CMD`, or `.SCR`).
pub fn is_script_filename(name: &str) -> bool {
    let trimmed = name.trim();
    match trimmed.rsplit_once('.') {
        Some((_, ext)) => {
            ext.eq_ignore_ascii_case("cfg")
                || ext.eq_ignore_ascii_case("cmd")
                || ext.eq_ignore_ascii_case("scr")
        }
        None => false,
    }
}

fn sort_dir_entries(entries: &mut [FatDirEntry]) {
    // Insertion sort: directories first, then case-insensitive ASCII name order.
    let len = entries.len();
    for i in 1..len {
        let key = entries[i];
        let mut j = i;
        while j > 0 && dir_entry_lt(&key, &entries[j - 1]) {
            entries[j] = entries[j - 1];
            j -= 1;
        }
        entries[j] = key;
    }
}

fn dir_entry_lt(a: &FatDirEntry, b: &FatDirEntry) -> bool {
    if a.is_dir != b.is_dir {
        return a.is_dir;
    }
    let ab = a.name().as_bytes();
    let bb = b.name().as_bytes();
    let common = ab.len().min(bb.len());
    for idx in 0..common {
        let ca = ab[idx].to_ascii_uppercase();
        let cb = bb[idx].to_ascii_uppercase();
        if ca != cb {
            return ca < cb;
        }
    }
    ab.len() < bb.len()
}

/// UEFI 2.10 `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL` (`UefiSpec.h` §13.4).
#[repr(C)]
pub struct EfiSimpleFileSystemProtocol {
    pub revision: u64,
    pub open_volume:
        unsafe extern "win64" fn(this: *mut Self, root: *mut *mut EfiFileProtocol) -> EfiStatus,
}

impl fmt::Debug for EfiSimpleFileSystemProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EfiSimpleFileSystemProtocol")
            .field("revision", &self.revision)
            .finish()
    }
}

/// Complete UEFI 2.10 `EFI_FILE_PROTOCOL` (`UefiSpec.h` §13.5).
#[repr(C)]
pub struct EfiFileProtocol {
    pub revision: u64,
    pub open: unsafe extern "win64" fn(
        this: *mut Self,
        new_handle: *mut *mut Self,
        file_name: *const u16,
        open_mode: u64,
        attributes: u64,
    ) -> EfiStatus,
    pub close: unsafe extern "win64" fn(this: *mut Self) -> EfiStatus,
    /// Closes and deletes the file (`EFI_SUCCESS = 0`; `EFI_WARN_DELETE_FAILURE` is non-zero).
    pub delete: unsafe extern "win64" fn(this: *mut Self) -> EfiStatus,
    pub read: unsafe extern "win64" fn(
        this: *mut Self,
        buffer_size: *mut usize,
        buffer: *mut u8,
    ) -> EfiStatus,
    pub write: unsafe extern "win64" fn(
        this: *mut Self,
        buffer_size: *mut usize,
        buffer: *const u8,
    ) -> EfiStatus,
    pub get_position: unsafe extern "win64" fn(this: *mut Self, position: *mut u64) -> EfiStatus,
    pub set_position: unsafe extern "win64" fn(this: *mut Self, position: u64) -> EfiStatus,
    pub get_info: unsafe extern "win64" fn(
        this: *mut Self,
        information_type: *const EfiGuid,
        buffer_size: *mut usize,
        buffer: *mut u8,
    ) -> EfiStatus,
    pub set_info: unsafe extern "win64" fn(
        this: *mut Self,
        information_type: *const EfiGuid,
        buffer_size: usize,
        buffer: *const u8,
    ) -> EfiStatus,
    pub flush: unsafe extern "win64" fn(this: *mut Self) -> EfiStatus,
}

impl fmt::Debug for EfiFileProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EfiFileProtocol")
            .field("revision", &self.revision)
            .finish()
    }
}

/// Live UEFI Boot-Services FAT32 volume backed by `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL`.
pub struct UefiFatVolume {
    fs: *mut EfiSimpleFileSystemProtocol,
}

impl fmt::Debug for UefiFatVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UefiFatVolume")
            .field("fs", &(self.fs as usize))
            .finish()
    }
}

impl UefiFatVolume {
    /// Wraps a non-null `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL` pointer while UEFI
    /// `BootServices` remain active.
    ///
    /// # Safety
    /// `fs` must point to a valid `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL` instance and
    /// must not be used after `ExitBootServices`.
    pub unsafe fn from_raw(fs: *mut EfiSimpleFileSystemProtocol) -> Option<Self> {
        if fs.is_null() {
            None
        } else {
            Some(Self { fs })
        }
    }

    fn open_root(&self) -> Result<*mut EfiFileProtocol, FatFsError> {
        let mut root: *mut EfiFileProtocol = null_mut();
        // SAFETY: `self.fs` was validated non-null in `from_raw` while BootServices is active.
        let st = unsafe { ((*self.fs).open_volume)(self.fs, &mut root) };
        if st != EFI_SUCCESS || root.is_null() {
            Err(FatFsError::IoFailure)
        } else {
            Ok(root)
        }
    }
}

fn encode_ucs2_uefi_path(
    canonical_path: &str,
    out: &mut [u16; MAX_PATH_BYTES + 2],
) -> Result<usize, FatFsError> {
    let mut norm = [0u8; MAX_PATH_BYTES];
    let n = resolve_fat_path("/", canonical_path, &mut norm)?;
    let slice = &norm[..n];
    if slice == b"/" {
        out[0] = b'\\' as u16;
        out[1] = 0;
        return Ok(1);
    }
    if slice.len() >= out.len() {
        return Err(FatFsError::InvalidPath);
    }
    for (idx, &b) in slice.iter().enumerate() {
        out[idx] = if b == b'/' {
            b'\\' as u16
        } else {
            u16::from(b)
        };
    }
    out[slice.len()] = 0;
    Ok(slice.len())
}

unsafe fn query_handle_file_info(
    handle: *mut EfiFileProtocol,
    aligned_words: &mut [u64; 48],
) -> Result<(u64, u64), FatFsError> {
    let mut sz = core::mem::size_of_val(aligned_words);
    let buf_ptr = aligned_words.as_mut_ptr().cast::<u8>();
    // SAFETY: Caller supplies an open `EFI_FILE_PROTOCOL` handle and aligned 384-byte buffer.
    let st = unsafe { ((*handle).get_info)(handle, &EFI_FILE_INFO_GUID, &mut sz, buf_ptr) };
    if st != EFI_SUCCESS || sz < 80 || sz > core::mem::size_of_val(aligned_words) {
        return Err(FatFsError::IoFailure);
    }
    // SAFETY: `sz >= 80` bytes were populated in `aligned_words`.
    let bytes = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, sz) };
    let file_size = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    let attr = u64::from_le_bytes([
        bytes[72], bytes[73], bytes[74], bytes[75], bytes[76], bytes[77], bytes[78], bytes[79],
    ]);
    Ok((file_size, attr))
}

impl FatVolume for UefiFatVolume {
    fn list_dir(
        &mut self,
        canonical_dir: &str,
        out: &mut [FatDirEntry; MAX_DIR_ENTRIES],
    ) -> Result<usize, FatFsError> {
        let mut ucs2 = [0u16; MAX_PATH_BYTES + 2];
        let _ = encode_ucs2_uefi_path(canonical_dir, &mut ucs2)?;
        let root = self.open_root()?;

        let mut dir_handle: *mut EfiFileProtocol = null_mut();
        let open_dir = if ucs2[0] == (b'\\' as u16) && ucs2[1] == 0 {
            dir_handle = root;
            true
        } else {
            // SAFETY: `root` is live; `ucs2` is NUL-terminated.
            let st = unsafe {
                ((*root).open)(root, &mut dir_handle, ucs2.as_ptr(), EFI_FILE_MODE_READ, 0)
            };
            st == EFI_SUCCESS && !dir_handle.is_null()
        };

        if !open_dir {
            // SAFETY: `root` was opened above.
            unsafe {
                let _ = ((*root).close)(root);
            }
            return Err(FatFsError::NotFound);
        }

        let mut info_words = [0u64; 48];
        // SAFETY: `dir_handle` is open.
        if let Ok((_, attr)) = unsafe { query_handle_file_info(dir_handle, &mut info_words) } {
            if (attr & EFI_FILE_DIRECTORY) == 0 {
                unsafe {
                    let _ = ((*dir_handle).close)(dir_handle);
                    if dir_handle != root {
                        let _ = ((*root).close)(root);
                    }
                }
                return Err(FatFsError::NotDirectory);
            }
        }

        // Rewind directory stream to entry 0 per UEFI Spec §13.5 `SetPosition(0)`.
        // SAFETY: `dir_handle` is a live directory handle.
        let _ = unsafe { ((*dir_handle).set_position)(dir_handle, 0) };

        let mut count = 0usize;
        loop {
            let mut read_len = core::mem::size_of_val(&info_words);
            let buf_ptr = info_words.as_mut_ptr().cast::<u8>();
            // SAFETY: `dir_handle` is open and `info_words` is 384 bytes aligned to 8 bytes.
            let st = unsafe { ((*dir_handle).read)(dir_handle, &mut read_len, buf_ptr) };
            if st != EFI_SUCCESS {
                break;
            }
            if read_len == 0 {
                break;
            }
            if read_len <= 80 {
                continue;
            }
            // SAFETY: `read_len <= 384` bytes are valid in `info_words`.
            let raw = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, read_len) };
            let file_size = u64::from_le_bytes([
                raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
            ]);
            let attr = u64::from_le_bytes([
                raw[72], raw[73], raw[74], raw[75], raw[76], raw[77], raw[78], raw[79],
            ]);
            let is_dir = (attr & EFI_FILE_DIRECTORY) != 0;

            let mut ascii_name = [0u8; MAX_ENTRY_NAME_BYTES];
            let mut name_len = 0usize;
            let mut off = 80usize;
            while off + 1 < read_len && name_len < MAX_ENTRY_NAME_BYTES {
                let ch = u16::from_le_bytes([raw[off], raw[off + 1]]);
                if ch == 0 {
                    break;
                }
                ascii_name[name_len] = if (0x20..=0x7e).contains(&ch) {
                    ch as u8
                } else {
                    b'?'
                };
                name_len += 1;
                off += 2;
            }
            let name_str = core::str::from_utf8(&ascii_name[..name_len]).unwrap_or("");
            if name_str.is_empty() || name_str == "." || name_str == ".." {
                continue;
            }
            if count < MAX_DIR_ENTRIES {
                if let Some(entry) = FatDirEntry::new(name_str, is_dir, file_size) {
                    out[count] = entry;
                    count += 1;
                }
            }
        }

        // SAFETY: Closing open UEFI file handles.
        unsafe {
            let _ = ((*dir_handle).close)(dir_handle);
            if dir_handle != root {
                let _ = ((*root).close)(root);
            }
        }
        sort_dir_entries(&mut out[..count]);
        Ok(count)
    }

    fn read_file(&mut self, canonical_path: &str, buf: &mut [u8]) -> Result<usize, FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");
        if clean == "/" {
            return Err(FatFsError::IsDirectory);
        }
        let mut ucs2 = [0u16; MAX_PATH_BYTES + 2];
        let _ = encode_ucs2_uefi_path(clean, &mut ucs2)?;

        let root = self.open_root()?;
        let mut fh: *mut EfiFileProtocol = null_mut();
        // SAFETY: `root` is live; `ucs2` is NUL-terminated.
        let st = unsafe { ((*root).open)(root, &mut fh, ucs2.as_ptr(), EFI_FILE_MODE_READ, 0) };
        if st != EFI_SUCCESS || fh.is_null() {
            unsafe {
                let _ = ((*root).close)(root);
            }
            return Err(if st == ((1usize << 63) | 14) {
                FatFsError::NotFound
            } else {
                FatFsError::IoFailure
            });
        }

        let mut info_words = [0u64; 48];
        // SAFETY: `fh` is open.
        if let Ok((fsize, attr)) = unsafe { query_handle_file_info(fh, &mut info_words) } {
            if (attr & EFI_FILE_DIRECTORY) != 0 {
                unsafe {
                    let _ = ((*fh).close)(fh);
                    let _ = ((*root).close)(root);
                }
                return Err(FatFsError::IsDirectory);
            }
            if fsize > (buf.len() as u64) {
                unsafe {
                    let _ = ((*fh).close)(fh);
                    let _ = ((*root).close)(root);
                }
                return Err(FatFsError::TooLarge);
            }
        }

        let mut read_len = buf.len();
        // SAFETY: `fh` is open and `buf` has capacity `read_len`.
        let rd_st = unsafe { ((*fh).read)(fh, &mut read_len, buf.as_mut_ptr()) };
        unsafe {
            let _ = ((*fh).close)(fh);
            let _ = ((*root).close)(root);
        }
        if rd_st != EFI_SUCCESS {
            return Err(FatFsError::IoFailure);
        }
        Ok(read_len.min(buf.len()))
    }

    fn write_file(&mut self, canonical_path: &str, data: &[u8]) -> Result<(), FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");
        if is_protected_boot_path(clean) {
            return Err(FatFsError::ProtectedFile);
        }
        if data.len() > MAX_FILE_READ_BYTES
            && !(clean.ends_with(".LVT")
                && tracker_file(&clean[1..])
                && data.len() <= MAX_SCORE_BYTES)
            && !(clean.starts_with("/TAKE")
                && clean.ends_with(".WAV")
                && data.len() <= crate::recorder::LIMIT)
        {
            return Err(FatFsError::TooLarge);
        }
        let mut ucs2 = [0u16; MAX_PATH_BYTES + 2];
        let _ = encode_ucs2_uefi_path(clean, &mut ucs2)?;

        let root = self.open_root()?;

        // Delete existing file before recreating so shorter overwrites never leave stale tail bytes.
        let mut existing: *mut EfiFileProtocol = null_mut();
        // SAFETY: `root` is open; `ucs2` is NUL-terminated.
        let ex_st = unsafe {
            ((*root).open)(
                root,
                &mut existing,
                ucs2.as_ptr(),
                EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE,
                0,
            )
        };
        if ex_st == EFI_SUCCESS && !existing.is_null() {
            let mut info_words = [0u64; 48];
            // SAFETY: `existing` is open.
            if let Ok((_, attr)) = unsafe { query_handle_file_info(existing, &mut info_words) } {
                if (attr & EFI_FILE_DIRECTORY) != 0 {
                    unsafe {
                        let _ = ((*existing).close)(existing);
                        let _ = ((*root).close)(root);
                    }
                    return Err(FatFsError::IsDirectory);
                }
            }
            // Note: `EFI_FILE_PROTOCOL.Delete()` both deletes and closes the handle!
            // SAFETY: `existing` is an open read/write non-directory handle.
            let del_st = unsafe { ((*existing).delete)(existing) };
            if del_st != EFI_SUCCESS {
                unsafe {
                    let _ = ((*root).close)(root);
                }
                return Err(FatFsError::ReadOnlyOrDenied);
            }
        }

        let mut fh: *mut EfiFileProtocol = null_mut();
        // SAFETY: `root` is open; creating fresh file for write.
        let cr_st = unsafe {
            ((*root).open)(
                root,
                &mut fh,
                ucs2.as_ptr(),
                EFI_FILE_MODE_CREATE | EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE,
                0,
            )
        };
        if cr_st != EFI_SUCCESS || fh.is_null() {
            unsafe {
                let _ = ((*root).close)(root);
            }
            return Err(FatFsError::ReadOnlyOrDenied);
        }

        let mut to_write = data.len();
        // SAFETY: `fh` is open for write; `data` is valid for `to_write` bytes.
        let wr_st = unsafe { ((*fh).write)(fh, &mut to_write, data.as_ptr()) };
        let fl_st = unsafe { ((*fh).flush)(fh) };
        unsafe {
            let _ = ((*fh).close)(fh);
            let _ = ((*root).close)(root);
        }
        if wr_st != EFI_SUCCESS || fl_st != EFI_SUCCESS || to_write != data.len() {
            return Err(FatFsError::IoFailure);
        }
        Ok(())
    }

    fn mkdir(&mut self, canonical_path: &str) -> Result<(), FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");
        if is_protected_boot_path(clean) {
            return Err(FatFsError::ProtectedFile);
        }
        let mut ucs2 = [0u16; MAX_PATH_BYTES + 2];
        let _ = encode_ucs2_uefi_path(clean, &mut ucs2)?;

        let root = self.open_root()?;
        let mut dh: *mut EfiFileProtocol = null_mut();
        // SAFETY: `root` is open; `EFI_FILE_DIRECTORY` creates or opens directory.
        let st = unsafe {
            ((*root).open)(
                root,
                &mut dh,
                ucs2.as_ptr(),
                EFI_FILE_MODE_CREATE | EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE,
                EFI_FILE_DIRECTORY,
            )
        };
        if st != EFI_SUCCESS || dh.is_null() {
            unsafe {
                let _ = ((*root).close)(root);
            }
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        unsafe {
            let _ = ((*dh).close)(dh);
            let _ = ((*root).close)(root);
        }
        Ok(())
    }

    fn delete_path(&mut self, canonical_path: &str) -> Result<(), FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");
        if is_protected_boot_path(clean) {
            return Err(FatFsError::ProtectedFile);
        }
        let mut ucs2 = [0u16; MAX_PATH_BYTES + 2];
        let _ = encode_ucs2_uefi_path(clean, &mut ucs2)?;

        let root = self.open_root()?;
        let mut fh: *mut EfiFileProtocol = null_mut();
        // SAFETY: `root` is open.
        let st = unsafe {
            ((*root).open)(
                root,
                &mut fh,
                ucs2.as_ptr(),
                EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE,
                0,
            )
        };
        if st != EFI_SUCCESS || fh.is_null() {
            unsafe {
                let _ = ((*root).close)(root);
            }
            return Err(FatFsError::NotFound);
        }

        // SAFETY: `fh` is open; `Delete` closes `fh` regardless of status.
        let del_st = unsafe { ((*fh).delete)(fh) };
        unsafe {
            let _ = ((*root).close)(root);
        }
        if del_st != EFI_SUCCESS {
            return Err(FatFsError::ReadOnlyOrDenied);
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct MemNode {
    path: String,
    is_dir: bool,
    data: Vec<u8>,
}

/// Deterministic `no_std` in-memory FAT32 volume model for diskless RAM-boot
/// fallback and host unit tests.
#[derive(Clone, Debug, Default)]
pub struct MemFatVolume {
    nodes: Vec<MemNode>,
}

impl MemFatVolume {
    pub fn new() -> Self {
        let mut v = Self { nodes: Vec::new() };
        v.nodes.push(MemNode {
            path: String::from("/"),
            is_dir: true,
            data: Vec::new(),
        });
        v
    }

    /// Seeds standard UEFI boot files (`/EFI`, `/EFI/BOOT`, `/EFI/BOOT/BOOTX64.EFI`,
    /// `/RNET.TAG`) so tests and diskless live sessions mirror a physical USB ESP.
    pub fn new_with_boot_layout(tag_bytes: &[u8]) -> Self {
        let mut v = Self::new();
        v.nodes.push(MemNode {
            path: String::from("/EFI"),
            is_dir: true,
            data: Vec::new(),
        });
        v.nodes.push(MemNode {
            path: String::from("/EFI/BOOT"),
            is_dir: true,
            data: Vec::new(),
        });
        v.nodes.push(MemNode {
            path: String::from("/EFI/BOOT/BOOTX64.EFI"),
            is_dir: false,
            data: Vec::from(&b"MZ-LEVIATHAN-EFI"[..]),
        });
        v.nodes.push(MemNode {
            path: String::from("/RNET.TAG"),
            is_dir: false,
            data: Vec::from(tag_bytes),
        });
        v
    }

    fn find_idx(&self, canonical_path: &str) -> Option<usize> {
        self.nodes
            .iter()
            .position(|n| n.path.eq_ignore_ascii_case(canonical_path))
    }

    fn parent_and_leaf(canonical_path: &str) -> Option<(&str, &str)> {
        if canonical_path == "/" {
            return None;
        }
        match canonical_path.rsplit_once('/') {
            Some(("", leaf)) if !leaf.is_empty() => Some(("/", leaf)),
            Some((parent, leaf)) if !parent.is_empty() && !leaf.is_empty() => Some((parent, leaf)),
            _ => None,
        }
    }
}

impl FatVolume for MemFatVolume {
    fn volatile(&self) -> bool {
        true
    }
    fn list_dir(
        &mut self,
        canonical_dir: &str,
        out: &mut [FatDirEntry; MAX_DIR_ENTRIES],
    ) -> Result<usize, FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_dir, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");

        let idx = match self.find_idx(clean) {
            Some(i) => i,
            None => return Err(FatFsError::NotFound),
        };
        if !self.nodes[idx].is_dir {
            return Err(FatFsError::NotDirectory);
        }

        let mut count = 0usize;
        for node in &self.nodes {
            if node.path == "/" {
                continue;
            }
            if let Some((parent, leaf)) = Self::parent_and_leaf(&node.path) {
                if parent.eq_ignore_ascii_case(clean) && count < MAX_DIR_ENTRIES {
                    if let Some(entry) = FatDirEntry::new(leaf, node.is_dir, node.data.len() as u64)
                    {
                        out[count] = entry;
                        count += 1;
                    }
                }
            }
        }
        sort_dir_entries(&mut out[..count]);
        Ok(count)
    }

    fn read_file(&mut self, canonical_path: &str, buf: &mut [u8]) -> Result<usize, FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");

        let idx = match self.find_idx(clean) {
            Some(i) => i,
            None => return Err(FatFsError::NotFound),
        };
        let node = &self.nodes[idx];
        if node.is_dir {
            return Err(FatFsError::IsDirectory);
        }
        if node.data.len() > buf.len() {
            return Err(FatFsError::TooLarge);
        }
        let len = node.data.len();
        buf[..len].copy_from_slice(&node.data);
        Ok(len)
    }

    fn write_file(&mut self, canonical_path: &str, data: &[u8]) -> Result<(), FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");
        if is_protected_boot_path(clean) {
            return Err(FatFsError::ProtectedFile);
        }
        if data.len() > MAX_FILE_READ_BYTES
            && !(clean.ends_with(".LVT")
                && tracker_file(&clean[1..])
                && data.len() <= MAX_SCORE_BYTES)
            && !(clean.starts_with("/TAKE")
                && clean.ends_with(".WAV")
                && data.len() <= crate::recorder::LIMIT)
        {
            return Err(FatFsError::TooLarge);
        }
        let (parent, _) = match Self::parent_and_leaf(clean) {
            Some(pair) => pair,
            None => return Err(FatFsError::InvalidPath),
        };
        let p_idx = match self.find_idx(parent) {
            Some(i) => i,
            None => return Err(FatFsError::NotFound),
        };
        if !self.nodes[p_idx].is_dir {
            return Err(FatFsError::NotDirectory);
        }

        if let Some(existing) = self.find_idx(clean) {
            if self.nodes[existing].is_dir {
                return Err(FatFsError::IsDirectory);
            }
            self.nodes[existing].data.clear();
            self.nodes[existing].data.extend_from_slice(data);
        } else {
            self.nodes.push(MemNode {
                path: String::from(clean),
                is_dir: false,
                data: Vec::from(data),
            });
        }
        Ok(())
    }

    fn mkdir(&mut self, canonical_path: &str) -> Result<(), FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");
        if is_protected_boot_path(clean) {
            return Err(FatFsError::ProtectedFile);
        }
        let (parent, _) = match Self::parent_and_leaf(clean) {
            Some(pair) => pair,
            None => return Err(FatFsError::InvalidPath),
        };
        let p_idx = match self.find_idx(parent) {
            Some(i) => i,
            None => return Err(FatFsError::NotFound),
        };
        if !self.nodes[p_idx].is_dir {
            return Err(FatFsError::NotDirectory);
        }
        if let Some(existing) = self.find_idx(clean) {
            return if self.nodes[existing].is_dir {
                Ok(())
            } else {
                Err(FatFsError::NotDirectory)
            };
        }
        self.nodes.push(MemNode {
            path: String::from(clean),
            is_dir: true,
            data: Vec::new(),
        });
        Ok(())
    }

    fn delete_path(&mut self, canonical_path: &str) -> Result<(), FatFsError> {
        let mut norm = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", canonical_path, &mut norm)?;
        let clean = core::str::from_utf8(&norm[..n]).unwrap_or("/");
        if is_protected_boot_path(clean) {
            return Err(FatFsError::ProtectedFile);
        }
        let idx = match self.find_idx(clean) {
            Some(i) => i,
            None => return Err(FatFsError::NotFound),
        };
        if self.nodes[idx].is_dir {
            let has_child = self.nodes.iter().any(|n| {
                Self::parent_and_leaf(&n.path)
                    .map(|(p, _)| p.eq_ignore_ascii_case(clean))
                    .unwrap_or(false)
            });
            if has_child {
                return Err(FatFsError::DirectoryNotEmpty);
            }
        }
        self.nodes.remove(idx);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_fat_path_normalizes_slashes_dotdot_and_rejects_bad_chars() {
        let mut out = [0u8; MAX_PATH_BYTES];
        let n = resolve_fat_path("/", "SETS\\..\\PATCHES/./LIVE.CFG", &mut out).unwrap();
        assert_eq!(&out[..n], b"/PATCHES/LIVE.CFG");

        let n2 = resolve_fat_path("/PATCHES", "../../..", &mut out).unwrap();
        assert_eq!(&out[..n2], b"/");

        assert_eq!(
            resolve_fat_path("/", "BAD*NAME.CFG", &mut out),
            Err(FatFsError::InvalidPath)
        );
        assert!(is_protected_boot_path("/efi/boot/bootx64.efi"));
        assert!(is_protected_boot_path("/RNET.TAG"));
        assert!(!is_protected_boot_path("/AUTORUN.CFG"));
        assert!(is_script_filename("AUTORUN.CFG"));
        assert!(is_script_filename("set01.scr"));
        assert!(!is_script_filename("LEV0001.TXT"));
    }

    #[test]
    fn mem_fat_volume_sorts_dirs_truncates_overwrites_and_protects_boot_files() {
        let mut vol = MemFatVolume::new_with_boot_layout(b"LEVIATHAN-LIVE-1");
        assert_eq!(
            vol.delete_path("/EFI/BOOT/BOOTX64.EFI"),
            Err(FatFsError::ProtectedFile)
        );
        assert_eq!(
            vol.write_file("/RNET.TAG", b"TAMPER"),
            Err(FatFsError::ProtectedFile)
        );

        vol.write_file("/Z_PATCH.CFG", b"BPM 140.0\nPLAY\n")
            .unwrap();
        vol.mkdir("/SETS").unwrap();
        vol.write_file("/A_NOTE.TXT", b"hello").unwrap();

        let mut entries = [FatDirEntry::empty(); MAX_DIR_ENTRIES];
        let count = vol.list_dir("/", &mut entries).unwrap();
        assert_eq!(count, 5);
        // Directories sorted first (`EFI`, `SETS`), followed by files (`A_NOTE.TXT`, `RNET.TAG`, `Z_PATCH.CFG`).
        assert!(entries[0].is_dir && entries[0].name() == "EFI");
        assert!(entries[1].is_dir && entries[1].name() == "SETS");
        assert!(!entries[2].is_dir && entries[2].name() == "A_NOTE.TXT");
        assert!(!entries[3].is_dir && entries[3].name() == "RNET.TAG");
        assert!(!entries[4].is_dir && entries[4].name() == "Z_PATCH.CFG");

        // Overwrite with shorter content must truncate cleanly without leaving trailing bytes.
        vol.write_file("/Z_PATCH.CFG", b"STOP\n").unwrap();
        let mut buf = [0u8; 64];
        let rd = vol.read_file("/Z_PATCH.CFG", &mut buf).unwrap();
        assert_eq!(&buf[..rd], b"STOP\n");

        // Non-empty directory deletion is rejected until child is deleted.
        vol.write_file("/SETS/CLUB.CFG", b"BPM 128\n").unwrap();
        assert_eq!(vol.delete_path("/SETS"), Err(FatFsError::DirectoryNotEmpty));
        vol.delete_path("/SETS/CLUB.CFG").unwrap();
        vol.delete_path("/SETS").unwrap();
    }
}
