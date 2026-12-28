// SPDX-License-Identifier: BSD-3-Clause
#![cfg_attr(not(test), no_std)]
#![deny(unsafe_op_in_unsafe_fn, missing_debug_implementations)]

//! Freestanding `x86_64-unknown-uefi` dual-NIC bare-metal DSP + ByteBus LAN
//! media-router v0.2 uniting `JosiahAlanLee/arr_net` (`ReclaimingArenaAllocator`,
//! `MultiPortVtDTableStorage`, `MultiPortAmdViTableStorage`, `rnet-eth`,
//! `rnet-core`) and `JosiahAlanLee/Leviathan` (`leviathan-core::bytebus_lan`,
//! `leviathan-dsp::SynthRack`) with a polled PCIe Intel High Definition Audio
//! (`0403`) 48 kHz 16-bit stereo `BDL` driver.

extern crate alloc;

pub mod console;
pub mod dsp_engine;
pub mod fat_fs;
pub mod fpu;
pub mod hda;
pub mod router;

mod recorder;
