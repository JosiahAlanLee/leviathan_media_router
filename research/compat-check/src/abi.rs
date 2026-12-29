use core::ffi::c_void;
pub type EfiHandle = *mut c_void;
pub type EfiStatus = usize;
pub const EFI_SUCCESS: EfiStatus = 0;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EfiGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl EfiGuid {
    pub const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self {
            data1,
            data2,
            data3,
            data4,
        }
    }
}

pub const EFI_ACPI_20_TABLE_GUID: EfiGuid = EfiGuid::new(
    0x8868_e871,
    0xe4f1,
    0x11d3,
    [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81],
);
pub const EFI_GLOBAL_VARIABLE_GUID: EfiGuid = EfiGuid::new(
    0x8be4_df61,
    0x93ca,
    0x11d2,
    [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c],
);
pub const EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID: EfiGuid = EfiGuid::new(
    0x9042_a9de,
    0x23dc,
    0x4a38,
    [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a],
);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EfiTableHeader {
    pub signature: u64,
    pub revision: u32,
    pub header_size: u32,
    pub crc32: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EfiInputKey {
    pub scan_code: u16,
    pub unicode_char: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EfiTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub pad1: u8,
    pub nanosecond: u32,
    pub time_zone: i16,
    pub daylight: u8,
    pub pad2: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EfiConfigurationTable {
    pub vendor_guid: EfiGuid,
    pub vendor_table: *const c_void,
}

#[cfg(target_os = "uefi")]
type ReadKeyFn =
    unsafe extern "efiapi" fn(*mut EfiSimpleTextInputProtocol, *mut EfiInputKey) -> EfiStatus;
#[cfg(not(target_os = "uefi"))]
type ReadKeyFn =
    unsafe extern "win64" fn(*mut EfiSimpleTextInputProtocol, *mut EfiInputKey) -> EfiStatus;

#[cfg(target_os = "uefi")]
type OutputStringFn =
    unsafe extern "efiapi" fn(*mut EfiSimpleTextOutputProtocol, *const u16) -> EfiStatus;
#[cfg(not(target_os = "uefi"))]
type OutputStringFn =
    unsafe extern "win64" fn(*mut EfiSimpleTextOutputProtocol, *const u16) -> EfiStatus;

#[cfg(target_os = "uefi")]
type GetTimeFn = unsafe extern "efiapi" fn(*mut EfiTime, *mut c_void) -> EfiStatus;
#[cfg(not(target_os = "uefi"))]
type GetTimeFn = unsafe extern "win64" fn(*mut EfiTime, *mut c_void) -> EfiStatus;

#[cfg(target_os = "uefi")]
type GetVariableFn = unsafe extern "efiapi" fn(
    *const u16,
    *const EfiGuid,
    *mut u32,
    *mut usize,
    *mut u8,
) -> EfiStatus;
#[cfg(not(target_os = "uefi"))]
type GetVariableFn = unsafe extern "win64" fn(
    *const u16,
    *const EfiGuid,
    *mut u32,
    *mut usize,
    *mut u8,
) -> EfiStatus;

#[cfg(target_os = "uefi")]
type StallFn = unsafe extern "efiapi" fn(usize) -> EfiStatus;
#[cfg(not(target_os = "uefi"))]
type StallFn = unsafe extern "win64" fn(usize) -> EfiStatus;

#[cfg(target_os = "uefi")]
type LocateProtocolFn =
    unsafe extern "efiapi" fn(*const EfiGuid, *const c_void, *mut *mut c_void) -> EfiStatus;
#[cfg(not(target_os = "uefi"))]
type LocateProtocolFn =
    unsafe extern "win64" fn(*const EfiGuid, *const c_void, *mut *mut c_void) -> EfiStatus;

#[repr(C)]
pub struct EfiSimpleTextInputProtocol {
    pub reset: usize,
    pub read_key_stroke: ReadKeyFn,
    pub wait_for_key: *mut c_void,
}

#[repr(C)]
pub struct EfiSimpleTextOutputProtocol {
    pub reset: usize,
    pub output_string: OutputStringFn,
    pub test_string: usize,
    pub query_mode: usize,
    pub set_mode: usize,
    pub set_attribute: usize,
    pub clear_screen: usize,
}

#[repr(C)]
pub struct EfiRuntimeServices {
    pub hdr: EfiTableHeader,
    pub get_time: GetTimeFn,
    pub set_time: usize,
    pub get_wakeup_time: usize,
    pub set_wakeup_time: usize,
    pub set_virtual_address_map: usize,
    pub convert_pointer: usize,
    pub get_variable: GetVariableFn,
}

#[repr(C)]
pub struct EfiBootServices {
    pub hdr: EfiTableHeader,
    pub _slots_0_to_27: [usize; 28], // RaiseTPL (0) .. GetNextMonotonicCount (27)
    pub stall: StallFn,              // Slot 28 (offset 0xF8)
    pub _slots_29_to_36: [usize; 8], // SetWatchdogTimer (29) .. LocateHandleBuffer (36)
    pub locate_protocol: LocateProtocolFn, // Slot 37 (offset 0x140)
}

#[repr(C)]
pub struct EfiGraphicsOutputModeInformation {
    pub version: u32,
    pub horizontal_resolution: u32,
    pub vertical_resolution: u32,
    pub pixel_format: u32,
    pub pixel_information: [u32; 4],
    pub pixels_per_scan_line: u32,
}

#[repr(C)]
pub struct EfiGraphicsOutputProtocolMode {
    pub max_mode: u32,
    pub mode: u32,
    pub info: *const EfiGraphicsOutputModeInformation,
    pub size_of_info: usize,
    pub frame_buffer_base: u64,
    pub frame_buffer_size: usize,
}

#[repr(C)]
pub struct EfiGraphicsOutputProtocol {
    pub query_mode: usize,
    pub set_mode: usize,
    pub blt: usize,
    pub mode: *const EfiGraphicsOutputProtocolMode,
}

#[repr(C)]
pub struct EfiSystemTable {
    pub hdr: EfiTableHeader,
    pub firmware_vendor: *const u16,
    pub firmware_revision: u32,
    pub console_in_handle: EfiHandle,
    pub con_in: *mut EfiSimpleTextInputProtocol,
    pub console_out_handle: EfiHandle,
    pub con_out: *mut EfiSimpleTextOutputProtocol,
    pub standard_error_handle: EfiHandle,
    pub std_err: *mut EfiSimpleTextOutputProtocol,
    pub runtime_services: *const EfiRuntimeServices,
    pub boot_services: *const EfiBootServices,
    pub number_of_table_entries: usize,
    pub configuration_table: *const EfiConfigurationTable,
}

// ============================================================================
// Read-Only Hardware Discovery Helpers
// ============================================================================

pub const UTF16_SECURE_BOOT: [u16; 11] = [
    b'S' as u16,
    b'e' as u16,
    b'c' as u16,
    b'u' as u16,
    b'r' as u16,
    b'e' as u16,
    b'B' as u16,
    b'o' as u16,
    b'o' as u16,
    b't' as u16,
    0,
];
pub const UTF16_SETUP_MODE: [u16; 10] = [
    b'S' as u16,
    b'e' as u16,
    b't' as u16,
    b'u' as u16,
    b'p' as u16,
    b'M' as u16,
    b'o' as u16,
    b'd' as u16,
    b'e' as u16,
    0,
];

pub unsafe fn query_u8_global_var(
    rs: *const EfiRuntimeServices,
    name_utf16: *const u16,
) -> Result<u8, EfiStatus> {
    if rs.is_null() {
        return Err(usize::MAX);
    }
    let mut attr: u32 = 0;
    let mut size: usize = 1;
    let mut val: u8 = 0;
    let status = ((*rs).get_variable)(
        name_utf16,
        &EFI_GLOBAL_VARIABLE_GUID,
        &mut attr,
        &mut size,
        &mut val,
    );
    if status == EFI_SUCCESS && size == 1 {
        Ok(val)
    } else {
        Err(status)
    }
}
