// SPDX-License-Identifier: BSD-3-Clause
//! `x86_64` SSE2 floating-point control and hardware `FTZ | DAZ` (`MXCSR`)
//! denormal guard for deterministic bare-metal `leviathan-dsp` audio rendering.

/// `MXCSR` bitmask enabling:
/// - Bit 15 (`FTZ` = `0x8000`): Flush subnormal results to zero.
/// - Bits 12:7 (`0x1F80`): Mask all six SIMD floating-point exception traps.
/// - Bit 6 (`DAZ` = `0x0040`): Treat subnormal SIMD operands as zero.
///
/// Prevents ~150-cycle microcode assists in recursive IIR filters, SVFs, and
/// feedback delay lines on bare-metal x86_64 hardware.
pub const DSP_MXCSR_FTZ_DAZ: u32 = 0x9FC0;

/// Enables `SSE`/`SSE2` in `CR0` and `CR4` (when executing in Ring 0 UEFI /
/// post-`ExitBootServices`) and loads [`DSP_MXCSR_FTZ_DAZ`] into `MXCSR`.
///
/// # Safety
/// Must execute at CPL 0 (`CR0`/`CR4` access) on an `x86_64` processor with
/// `FXSR` + `SSE2` architectural baseline support.
#[cfg(all(target_arch = "x86_64", target_os = "uefi"))]
pub unsafe fn init_bare_metal_fpu_ring0() {
    let mxcsr: u32 = DSP_MXCSR_FTZ_DAZ;
    // SAFETY: Caller guarantees CPL 0 execution on x86_64 UEFI hardware.
    // Clears CR0.EM (bit 2) and CR0.TS (bit 3), sets CR0.MP (bit 1) and CR0.NE (bit 5),
    // sets CR4.OSFXSR (bit 9) and CR4.OSXMMEXCPT (bit 10), and loads MXCSR.
    unsafe {
        core::arch::asm!(
            "mov {tmp}, cr0",
            "and {tmp}, {cr0_mask}",
            "or  {tmp}, {cr0_set}",
            "mov cr0, {tmp}",
            "mov {tmp}, cr4",
            "or  {tmp}, {cr4_set}",
            "mov cr4, {tmp}",
            "ldmxcsr [{mxcsr_ptr}]",
            tmp = out(reg) _,
            cr0_mask = const !( (1u64 << 2) | (1u64 << 3) ),
            cr0_set = const ( (1u64 << 1) | (1u64 << 5) ),
            cr4_set = const ( (1u64 << 9) | (1u64 << 10) ),
            mxcsr_ptr = in(reg) &mxcsr,
            options(nostack),
        );
    }
}

/// Applies `FTZ | DAZ` in `MXCSR` on unprivileged host `x86_64` builds or falls
/// back to a no-op on non-`x86_64` targets.
#[cfg(not(all(target_arch = "x86_64", target_os = "uefi")))]
pub fn init_host_or_noop_mxcsr() {
    #[cfg(target_arch = "x86_64")]
    {
        let mxcsr: u32 = DSP_MXCSR_FTZ_DAZ;
        // SAFETY: `ldmxcsr` is an unprivileged user-space SSE instruction on x86_64.
        unsafe {
            core::arch::asm!(
                "ldmxcsr [{mxcsr_ptr}]",
                mxcsr_ptr = in(reg) &mxcsr,
                options(nostack),
            );
        }
    }
}
