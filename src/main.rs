// SPDX-License-Identifier: BSD-3-Clause
#![cfg_attr(target_os = "uefi", no_std)]
#![cfg_attr(target_os = "uefi", no_main)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Bootable `/EFI/BOOT/BOOTX64.EFI` dual-NIC bare-metal DSP + ByteBus LAN
//! media-router v0.2.
//!
//! Profiles:
//! 1. Default (`--features snp-qemu`): rootless QEMU `6.2+` OVMF harness using
//!    [`ReclaimingArenaAllocator`], 1 or 2 UEFI `SimpleNetworkProtocol` NICs
//!    (`Port 0` Control Plane `192.168.77.2/24` + optional `Port 1` Synth Fabric
//!    `192.168.78.2/24`), cross-fabric Studio relay, `TCP :9480` heap/audio
//!    telemetry, and PCIe MMIO Intel HDA 48 kHz WAV output.
//! 2. Bare metal (`--no-default-features --features hardware`): post-`ExitBootServices`
//!    appliance using [`ReclaimingArenaAllocator`], Ring-0 `SSE2` + `MXCSR`
//!    `FTZ|DAZ`, per-BDF disjoint [`MultiPortVtDTableStorage`] /
//!    [`MultiPortAmdViTableStorage`] across 1–2 physical `I225/I226` or
//!    `RTL8125/8126` NICs (`0x1000_0000`, `0x1040_0000`) + Read-Only Intel HDA
//!    `BDL`/PCM (`0x1100_0000`), per-port `0xDEAD_0000` negative controls, and
//!    live UEFI GOP HUD telemetry.

extern crate alloc;

#[cfg(all(
    feature = "workstation-release",
    any(feature = "hardware", feature = "snp-qemu")
))]
compile_error!("workstation-release requires --no-default-features without router features");

#[cfg(all(target_os = "uefi", feature = "workstation-release"))]
mod workstation_inventory {
    #[used]
    #[no_mangle]
    #[link_section = ".sbom"]
    static WORKSTATION_SBOM: [u8; include_bytes!(env!("WS_SBOM")).len()] =
        *include_bytes!(env!("WS_SBOM"));
    #[used]
    #[no_mangle]
    #[link_section = ".sbomsig"]
    static WORKSTATION_SIGNATURE: [u8; include_bytes!(env!("WS_SIGNATURE")).len()] =
        *include_bytes!(env!("WS_SIGNATURE"));
}

#[cfg(all(target_os = "uefi", not(target_arch = "x86_64")))]
compile_error!("leviathan-efi targets x86_64 UEFI.");

#[cfg(all(
    any(target_os = "uefi", feature = "host-check"),
    any(feature = "snp-qemu", feature = "l14"),
    not(feature = "hardware")
))]
pub mod snp_qemu_boot {
    #[cfg(feature = "l14")]
    mod laptop;
    #[cfg(feature = "workstation-release")]
    mod memory;
    mod pointer;
    mod usb_mouse;
    const LAPTOP: bool = cfg!(feature = "l14");
    use core::ffi::c_void;
    use core::fmt::{self, Write};
    use core::net::{Ipv4Addr as CoreIpv4, SocketAddrV4};
    #[cfg(target_os = "uefi")]
    use core::panic::PanicInfo;
    use core::ptr::{self, null, null_mut};
    use core::slice;

    use leviathan_efi::console::{poll_con_in_key, WorkstationConsole, DEFAULT_DIRTY_CELL_BUDGET};
    use leviathan_efi::dsp_engine::BareMetalDspEngine;
    use leviathan_efi::fat_fs::{
        EfiFileProtocol, EfiSimpleFileSystemProtocol, FatDirEntry, FatVolume, MemFatVolume,
        UefiFatVolume, MAX_DIR_ENTRIES,
    };
    use leviathan_efi::hda::{
        classify_hda_pci_role, FmtPciBdf, HdaController, HdaDmaLayout, HdaPciCandidate,
        HdaPciScanReport, HDA_DMA_PAGES,
    };
    use leviathan_efi::router::{
        DualFabricRouter, FabricId, FabricNetConfig, RouteOp, RouterConfig, StudioRoute,
        SynthFabricConfig, DEFAULT_BYTEBUS_PORT, DEFAULT_RELAY_PORT,
    };
    use rnet_efi::acpi::PciBdf;
    use rnet_efi::alloc_arena::ReclaimingArenaAllocator;
    use rnet_efi::dma::PAGE_SIZE;
    use rnet_efi::serial::Com1Serial;
    use rnet_efi::uefi_ffi::{
        discover_gop_framebuffer, EfiGuid, EfiHandle, EfiStatus, EfiSystemTable,
        EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_DATA, EFI_SUCCESS,
    };
    use rnet_eth::{
        EthInterface, InterfaceConfig, Ipv4Addr as EthIpv4, MacAddr, RxOutcome, TxOutcome,
    };

    #[cfg_attr(target_os = "uefi", global_allocator)]
    static QEMU_HEAP: ReclaimingArenaAllocator = ReclaimingArenaAllocator::uninitialized();

    const HEAP_PAGES: usize = 8192; // 32 MiB reclaiming slab + coalescing arena
    const CTRL_VM_IP: [u8; 4] = [192, 168, 77, 2];
    const CTRL_PEER_IP: [u8; 4] = [192, 168, 77, 1];
    const SYNTH_VM_IP: [u8; 4] = [192, 168, 78, 2];
    const SYNTH_PEER_IP: [u8; 4] = [192, 168, 78, 1];
    const EFI_ERROR: usize = 1usize << 63;

    const GUID_LOADED_IMAGE: EfiGuid = EfiGuid {
        data1: 0x5b1b_31a1,
        data2: 0x9562,
        data3: 0x11d2,
        data4: [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    };
    const GUID_SIMPLE_FS: EfiGuid = EfiGuid {
        data1: 0x964e_5b22,
        data2: 0x6459,
        data3: 0x11d2,
        data4: [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    };
    const GUID_PCI_IO: EfiGuid = EfiGuid {
        data1: 0x4cf5_b200,
        data2: 0x68b8,
        data3: 0x4ca5,
        data4: [0x9e, 0xec, 0xb2, 0x3e, 0x3f, 0x50, 0x02, 0x9a],
    };
    const GUID_SNP: EfiGuid = EfiGuid {
        data1: 0xa198_32b9,
        data2: 0xac25,
        data3: 0x11d3,
        data4: [0x9a, 0x2d, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d],
    };

    #[repr(C)]
    struct EfiRuntimeServices {
        prefix: [usize; 13],
        reset_system: unsafe extern "win64" fn(u32, EfiStatus, usize, *const c_void),
    }

    #[repr(C)]
    struct EfiLoadedImage {
        prefix: [usize; 3],
        device_handle: EfiHandle,
    }

    const PCI_CLASS_NETWORK: u8 = 0x02;

    #[repr(C)]
    struct EfiPciIo {
        pre: [usize; 6],
        pci_read: unsafe extern "win64" fn(*mut Self, u32, u32, usize, *mut u32) -> EfiStatus,
        pci_write: unsafe extern "win64" fn(*mut Self, u32, u32, usize, *const u32) -> EfiStatus,
        copy_mem: usize,
        map: unsafe extern "win64" fn(
            *mut Self,
            u32,
            *mut c_void,
            *mut usize,
            *mut u64,
            *mut *mut c_void,
        ) -> EfiStatus,
        unmap: unsafe extern "win64" fn(*mut Self, *mut c_void) -> EfiStatus,
        allocate_buffer: unsafe extern "win64" fn(
            *mut Self,
            u32,
            u32,
            usize,
            *mut *mut c_void,
            u64,
        ) -> EfiStatus,
        free_buffer: unsafe extern "win64" fn(*mut Self, usize, *mut c_void) -> EfiStatus,
        flush: unsafe extern "win64" fn(*mut Self) -> EfiStatus,
        get_location: unsafe extern "win64" fn(
            *mut Self,
            *mut usize,
            *mut usize,
            *mut usize,
            *mut usize,
        ) -> EfiStatus,
        attributes: unsafe extern "win64" fn(*mut Self, u32, u64, *mut u64) -> EfiStatus,
        get_bar_attributes:
            unsafe extern "win64" fn(*mut Self, u8, *mut u64, *mut *mut c_void) -> EfiStatus,
    }

    #[repr(C)]
    struct SnpMode {
        state: u32,
        hw_addr_size: u32,
        media_header_size: u32,
        other: [u32; 7],
        multicast: [[u8; 32]; 16],
        current_addr: [u8; 32],
    }

    #[repr(C)]
    struct SnpProtocol {
        revision: u64,
        start: unsafe extern "win64" fn(*mut Self) -> EfiStatus,
        stop: unsafe extern "win64" fn(*mut Self) -> EfiStatus,
        initialize: unsafe extern "win64" fn(*mut Self, usize, usize) -> EfiStatus,
        reset: usize,
        shutdown: unsafe extern "win64" fn(*mut Self) -> EfiStatus,
        receive_filters:
            unsafe extern "win64" fn(*mut Self, u32, u32, u8, usize, *mut c_void) -> EfiStatus,
        misc: [usize; 4],
        get_status: unsafe extern "win64" fn(*mut Self, *mut u32, *mut *mut c_void) -> EfiStatus,
        transmit: unsafe extern "win64" fn(
            *mut Self,
            usize,
            usize,
            *mut u8,
            *mut c_void,
            *mut c_void,
            *mut u16,
        ) -> EfiStatus,
        receive: unsafe extern "win64" fn(
            *mut Self,
            *mut usize,
            *mut usize,
            *mut u8,
            *mut c_void,
            *mut c_void,
            *mut u16,
        ) -> EfiStatus,
        wait_for_packet: usize,
        mode: *mut SnpMode,
    }

    #[derive(Clone, Copy)]
    struct OpenSnpPort {
        handle: EfiHandle,
        proto: *mut SnpProtocol,
        mac: [u8; 6],
        tx_page_phys: u64,
    }

    struct Sink {
        usb_file: *mut EfiFileProtocol,
    }

    impl Sink {
        fn log(&mut self, args: fmt::Arguments<'_>) {
            let mut line = LineBuf {
                buf: [0u8; 512],
                len: 0,
            };
            let _ = write!(line, "{}\r\n", args);
            if !LAPTOP {
                let mut com1 = Com1Serial;
                let _ = com1.write_str(core::str::from_utf8(&line.buf[..line.len]).unwrap_or(""));
            }
            if !self.usb_file.is_null() {
                let mut n = line.len;
                // SAFETY: `usb_file` is an open EFI_FILE_PROTOCOL handle while BootServices is active.
                unsafe {
                    let _ = ((*self.usb_file).write)(self.usb_file, &mut n, line.buf.as_ptr());
                    let _ = ((*self.usb_file).flush)(self.usb_file);
                }
            }
        }
    }

    struct LineBuf {
        buf: [u8; 512],
        len: usize,
    }

    impl Write for LineBuf {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let avail = self.buf.len().saturating_sub(self.len);
            let take = s.len().min(avail);
            self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
            self.len += take;
            Ok(())
        }
    }

    #[cfg(target_os = "uefi")]
    #[panic_handler]
    fn panic(info: &PanicInfo<'_>) -> ! {
        #[cfg(feature = "l14")]
        laptop::panic_stop();
        let mut com1 = Com1Serial;
        let _ = writeln!(com1, "\n[LEV-EFI] PANIC: {}", info);
        loop {
            core::hint::spin_loop();
        }
    }

    #[cfg_attr(target_os = "uefi", no_mangle)]
    pub unsafe extern "win64" fn efi_main(
        image_handle: EfiHandle,
        system_table: *mut EfiSystemTable,
    ) -> EfiStatus {
        if !LAPTOP {
            Com1Serial::init();
        }
        #[cfg(all(target_arch = "x86_64", target_os = "uefi"))]
        unsafe {
            leviathan_efi::fpu::init_bare_metal_fpu_ring0();
        }

        let bs_ptr = unsafe { (*system_table).boot_services };
        let bs = unsafe { &*bs_ptr };
        let con_in = unsafe { (*system_table).con_in };
        let rt = unsafe { (*system_table).runtime_services as *mut EfiRuntimeServices };
        let _ = unsafe { (bs.set_watchdog_timer)(0, 0, 0, null()) };

        let (usb_file, continuous_soak, mut uefi_vol_opt) =
            unsafe { try_open_usb_log(bs, image_handle) };
        let mut sink = Sink { usb_file };
        if LAPTOP {
            sink.log(format_args!(
                "[LEV-EFI] BEGIN Leviathan offline USB tracker v0.2 (Intel HDA incl. 0f04)"
            ));
        } else {
            sink.log(format_args!(
            "[LEV-EFI] BEGIN Leviathan UEFI Media Router v0.2 (ReclaimingHeap + Dual-SNP + Intel HDA 48kHz + GOP Console)"
        ));
        }

        if LAPTOP && (usb_file.is_null() || !continuous_soak || uefi_vol_opt.is_none()) {
            unsafe {
                let out = (*system_table).con_out;
                if !out.is_null() {
                    let mut msg = [0u16; 100];
                    for (v, b) in msg
                        .iter_mut()
                        .zip(b"Leviathan needs writable FAT32 with RNET.TAG beside EFI.\r\n")
                    {
                        *v = *b as u16;
                    }
                    ((*out).output_string)(out, msg.as_ptr());
                    (bs.stall)(5_000_000);
                }
            }
            return EFI_ERROR | 7;
        }
        let mut heap_phys = 0u64;
        let mut hda_dma_phys = 0u64;
        let mut snp_tx_pages = 0u64;
        unsafe {
            if (bs.allocate_pages)(
                EFI_ALLOCATE_ANY_PAGES,
                EFI_LOADER_DATA,
                HEAP_PAGES,
                &mut heap_phys,
            ) != EFI_SUCCESS
                || !LAPTOP
                    && (bs.allocate_pages)(
                        EFI_ALLOCATE_ANY_PAGES,
                        EFI_LOADER_DATA,
                        HDA_DMA_PAGES,
                        &mut hda_dma_phys,
                    ) != EFI_SUCCESS
                || !LAPTOP
                    && (bs.allocate_pages)(
                        EFI_ALLOCATE_ANY_PAGES,
                        EFI_LOADER_DATA,
                        2,
                        &mut snp_tx_pages,
                    ) != EFI_SUCCESS
            {
                sink.log(format_args!("[LEV-EFI] FAIL AllocatePages"));
                return 2;
            }
            QEMU_HEAP.init(heap_phys as usize, HEAP_PAGES * PAGE_SIZE);
            #[cfg(feature = "workstation-release")]
            memory::report(bs, heap_phys, &mut sink);
        }

        #[cfg(feature = "l14")]
        let gop_fb = unsafe {
            laptop::boot_display(system_table).or_else(|| discover_gop_framebuffer(bs_ptr))
        };
        #[cfg(not(feature = "l14"))]
        let gop_fb = unsafe { discover_gop_framebuffer(bs_ptr) };
        if let Some(fb) = gop_fb {
            sink.log(format_args!(
                "[LEV-EFI] GOP READY {}x{} stride={} fmt={:?}",
                fb.width, fb.height, fb.stride_pixels, fb.format
            ));
        }

        #[cfg(feature = "l14")]
        if LAPTOP {
            if let (Some(fb), Some(vol)) = (gop_fb, uefi_vol_opt.as_mut()) {
                unsafe { laptop::run(image_handle, system_table, &mut sink, fb, vol) }
            } else {
                sink.log(format_args!("USB missing linear GOP or boot filesystem"));
                return EFI_ERROR | 3;
            }
        }
        let require_nic = !continuous_soak;
        let (hda_bar0, hda_pci_scan, virtio_handles, virtio_count, _) =
            match unsafe { discover_qemu_pci_devices(bs, &mut sink, require_nic) } {
                Some(t) => t,
                None => {
                    sink.log(format_args!(
                        "[LEV-EFI] FAIL missing required PCI network or intel-hda 0403"
                    ));
                    return 3;
                }
            };

        let hda_dma = match HdaDmaLayout::new_identity(hda_dma_phys) {
            Some(d) => d,
            None => return 4,
        };
        let mut hda = match unsafe {
            HdaController::init(hda_bar0 as usize, hda_dma, |us| {
                let _ = (bs.stall)(us as usize);
            })
        } {
            Ok(c) => c,
            Err(e) => {
                sink.log(format_args!("[LEV-EFI] FAIL HDA init {:?}", e));
                return 5;
            }
        };
        hda.set_pci_scan_report(hda_pci_scan);
        sink.log(format_args!(
            "[LEV-EFI] HDA READY bar0={:#x} cad={} id={:#010x} dacs={} pins={} rate=48000 quantum=64",
            hda_bar0,
            hda.codec_cad(),
            hda.topology().active_vendor_device_id,
            hda.dac_count(),
            hda.pin_count()
        ));

        let mut snp_ports: [Option<OpenSnpPort>; 2] = [None, None];
        let opened_count = unsafe {
            acquire_exclusive_snp_ports(
                bs,
                image_handle,
                &virtio_handles[..virtio_count],
                snp_tx_pages,
                &mut snp_ports,
            )
        };
        let ctrl_port_opt = snp_ports[0];
        if ctrl_port_opt.is_none() && !continuous_soak {
            sink.log(format_args!("[LEV-EFI] FAIL SNP Port 0 open"));
            return 6;
        }
        let synth_port_opt = if opened_count >= 2 {
            snp_ports[1]
        } else {
            None
        };

        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let ctrl_peer = SocketAddrV4::new(
            CoreIpv4::new(
                CTRL_PEER_IP[0],
                CTRL_PEER_IP[1],
                CTRL_PEER_IP[2],
                CTRL_PEER_IP[3],
            ),
            DEFAULT_RELAY_PORT,
        );
        let synth_peer = SocketAddrV4::new(
            CoreIpv4::new(
                SYNTH_PEER_IP[0],
                SYNTH_PEER_IP[1],
                SYNTH_PEER_IP[2],
                SYNTH_PEER_IP[3],
            ),
            DEFAULT_BYTEBUS_PORT,
        );

        let synth_fabric_cfg = synth_port_opt.map(|_| SynthFabricConfig {
            local_ip: CoreIpv4::new(
                SYNTH_VM_IP[0],
                SYNTH_VM_IP[1],
                SYNTH_VM_IP[2],
                SYNTH_VM_IP[3],
            ),
            synth_peer,
            prf_secret: [0x78; 16],
        });

        let mut router = match DualFabricRouter::new(RouterConfig {
            control_ip: CoreIpv4::new(CTRL_VM_IP[0], CTRL_VM_IP[1], CTRL_VM_IP[2], CTRL_VM_IP[3]),
            bytebus_port: DEFAULT_BYTEBUS_PORT,
            control_peer: ctrl_peer,
            synth_fabric: synth_fabric_cfg,
            tx_stream: 1,
            rx_stream: 3,
            receive_selected: true,
            session_entropy: 0x51e7_1a74_a402,
            control_prf_secret: [0x42; 16],
        }) {
            Some(r) => r,
            None => return 7,
        };
        router.set_offline(opened_count == 0);
        router.set_hda_topology(*hda.topology());

        // When Port 1 is present, install a cross-fabric Studio route:
        // Port 0 (`192.168.77.1:9488`, stream 2) --Invert--> Port 1 (`192.168.78.1:9489`, stream 102)!
        if synth_port_opt.is_some() {
            if let Some(xfab_route) = StudioRoute::new(
                FabricId::ControlPort0,
                ctrl_peer,
                2,
                FabricId::SynthPort1,
                synth_peer,
                102,
                RouteOp::Invert,
                0xc0de_cafe_0102,
            ) {
                let _ = router.upsert_route(xfab_route);
            }
        }

        let mut ctrl_eth_opt = match ctrl_port_opt {
            Some(cp) => match EthInterface::<8>::new(InterfaceConfig {
                local_mac: MacAddr(cp.mac),
                local_ip: EthIpv4(CTRL_VM_IP),
                netmask: EthIpv4([255, 255, 255, 0]),
                gateway: None,
                rx_policy: Default::default(),
                arp: Default::default(),
            }) {
                Ok(e) => Some(e),
                Err(_) => return 8,
            },
            None => None,
        };

        let mut synth_eth_opt = match synth_port_opt {
            Some(sp) => EthInterface::<8>::new(InterfaceConfig {
                local_mac: MacAddr(sp.mac),
                local_ip: EthIpv4(SYNTH_VM_IP),
                netmask: EthIpv4([255, 255, 255, 0]),
                gateway: None,
                rx_policy: Default::default(),
                arp: Default::default(),
            })
            .ok(),
            None => None,
        };

        let mut fallback_mem_vol = MemFatVolume::new_with_boot_layout(if continuous_soak {
            b"LEVIATHAN-LIVE-1"
        } else {
            b"ARRNET-DIAG-1"
        });
        let fat_vol: &mut dyn FatVolume = match uefi_vol_opt.as_mut() {
            Some(v) => v,
            None => &mut fallback_mem_vol,
        };

        let mut console = WorkstationConsole::new(gop_fb);
        let mut tracker = leviathan_efi::console::tracker::Editor::default();
        console.reload_browser(fat_vol);

        if continuous_soak {
            let mut root_entries = [FatDirEntry::empty(); MAX_DIR_ENTRIES];
            if let Ok(n) = fat_vol.list_dir("/", &mut root_entries) {
                if root_entries[..n]
                    .iter()
                    .any(|e| !e.is_dir && e.name().eq_ignore_ascii_case("AUTORUN.CFG"))
                {
                    let init_word = dsp.local_word();
                    let init_timing = dsp.audio_timing(hda.xruns());
                    let ok = console.execute_shell_line(
                        "LOAD /AUTORUN.CFG",
                        &mut router,
                        &mut dsp,
                        fat_vol,
                        init_word,
                        init_timing,
                        QEMU_HEAP.stats(),
                        0,
                    );
                    sink.log(format_args!("[LEV-EFI] AUTORUN /AUTORUN.CFG ok={}", ok));
                }
            }
        }

        let mut garp_buf = [0u8; 1514];
        if let Some((c_net, s_net)) = router.take_pending_l2_reconfig() {
            unsafe {
                apply_snp_l2_reconfig(
                    bs,
                    ctrl_port_opt,
                    &mut ctrl_eth_opt,
                    c_net,
                    synth_port_opt,
                    &mut synth_eth_opt,
                    s_net,
                    &mut garp_buf,
                );
            }
            sink.log(format_args!(
                "[LEV-EFI] NET_CFG L2 APPLIED ctrl0={}/{} peer={} synth1={:?}",
                c_net.local_ip,
                c_net.prefix_len(),
                c_net.peer,
                s_net.map(|s| s.local_ip),
            ));
        }

        sink.log(format_args!(
            "[LEV-EFI] NET READY ports={} ctrl={}:{} synth_port1={} session={}",
            opened_count,
            router.control_net().local_ip,
            DEFAULT_BYTEBUS_PORT,
            synth_port_opt.is_some(),
            router.endpoint().session()
        ));

        let mut rx_frame = [0u8; 2048];
        let mut tx_frame = [0u8; 1514];
        let mut logged_rx_word = false;
        let mut last_ui_refresh_us = 0u64;
        let mut mouse = if continuous_soak && gop_fb.is_some() {
            Some(unsafe { pointer::Mouse::new(bs, image_handle, &mut sink) })
        } else {
            None
        };

        loop {
            let now_us = hda.poll_clock_us();
            let now_ms = now_us / 1_000;
            let remote_word = router.synthesis_remote_word(now_us);

            let mut dur_ring = [0u64; 16];
            let mut dur_n = 0usize;
            let _ = hda.poll_and_fill(
                8,
                |pcm_block| {
                    dsp.render_quantum(remote_word, pcm_block, None);
                    tracker.capture(pcm_block, dsp.playing());
                },
                |dur_us| {
                    if dur_n < dur_ring.len() {
                        dur_ring[dur_n] = dur_us;
                        dur_n += 1;
                    }
                },
            );
            for &d in &dur_ring[..dur_n] {
                dsp.record_quantum_duration_us(d);
            }

            tracker.finish_take(fat_vol);
            // Poll Control Port 0 RX (if present)
            if let (Some(cp), Some(c_eth)) = (ctrl_port_opt, ctrl_eth_opt.as_mut()) {
                unsafe {
                    poll_snp_port(
                        cp,
                        bs,
                        c_eth,
                        &mut router,
                        FabricId::ControlPort0,
                        now_us,
                        now_ms,
                        &mut rx_frame,
                        &mut tx_frame,
                    );
                }
            }

            // Poll Synth Port 1 RX (if present)
            if let (Some(sp), Some(s_eth)) = (synth_port_opt, synth_eth_opt.as_mut()) {
                unsafe {
                    poll_snp_port(
                        sp,
                        bs,
                        s_eth,
                        &mut router,
                        FabricId::SynthPort1,
                        now_us,
                        now_ms,
                        &mut rx_frame,
                        &mut tx_frame,
                    );
                }
            }

            let timing = dsp.audio_timing(hda.xruns());
            let local_word = dsp.local_word();
            let publications = dsp.bus_publications();
            let heap_stats = QEMU_HEAP.stats();
            let mut tx_ctrl = [0u8; 1514];
            let mut tx_synth = [0u8; 1514];
            router.step(
                &mut dsp,
                local_word,
                publications,
                timing,
                heap_stats,
                now_us,
                |ipv4_pkt| {
                    if let (Some(cp), Some(c_eth)) = (ctrl_port_opt, ctrl_eth_opt.as_mut()) {
                        if let Ok(TxOutcome::FrameReady(len) | TxOutcome::ArpRequestSent(len)) =
                            c_eth.tx_ipv4(ipv4_pkt, now_ms, &mut tx_ctrl)
                        {
                            let _ = unsafe {
                                snp_transmit(cp.proto, bs, cp.tx_page_phys, &tx_ctrl[..len])
                            };
                        }
                    }
                },
                |ipv4_pkt| {
                    if let (Some(sp), Some(s_eth)) = (synth_port_opt, synth_eth_opt.as_mut()) {
                        if let Ok(TxOutcome::FrameReady(len) | TxOutcome::ArpRequestSent(len)) =
                            s_eth.tx_ipv4(ipv4_pkt, now_ms, &mut tx_synth)
                        {
                            let _ = unsafe {
                                snp_transmit(sp.proto, bs, sp.tx_page_phys, &tx_synth[..len])
                            };
                        }
                    }
                },
            );

            if let Some((dx, dy, left, right)) =
                mouse.as_mut().and_then(|m| m.poll(now_us, &mut tracker))
            {
                if console.key_activity(&mut router, now_us) {
                    tracker.suppress_pointer(left, right);
                } else {
                    tracker.pointer(&mut console, &mut dsp, dx, dy, left, right);
                }
            }
            // Non-blocking SimpleTextInput keyboard poll + bounded 128-cell GOP flush
            for _ in 0..4 {
                match tracker
                    .take_file_key()
                    .or_else(|| unsafe { poll_con_in_key(con_in) })
                {
                    Some(_) if console.key_activity(&mut router, now_us) => {
                        tracker.cancel_confirmation()
                    }
                    Some(key) if tracker.input(key, &mut dsp, fat_vol, &mut console) => {}
                    Some(key) => console.handle_key(
                        key,
                        &mut router,
                        &mut dsp,
                        fat_vol,
                        local_word,
                        timing,
                        heap_stats,
                        now_us,
                    ),
                    None => break,
                }
            }
            if let Some((c_net, s_net)) = router.take_pending_l2_reconfig() {
                unsafe {
                    apply_snp_l2_reconfig(
                        bs,
                        ctrl_port_opt,
                        &mut ctrl_eth_opt,
                        c_net,
                        synth_port_opt,
                        &mut synth_eth_opt,
                        s_net,
                        &mut tx_frame,
                    );
                }
            }
            if let Some(ov) = router.pop_pending_hda_override() {
                let _ = unsafe {
                    hda.apply_pin_override(ov, |us| {
                        let _ = (bs.stall)(us as usize);
                    })
                };
                if !router.has_pending_hda_overrides() {
                    router.set_hda_topology(*hda.topology());
                }
            }
            let _ = console.poll_idle_blank(&mut router, now_us);
            if gop_fb.is_some() {
                if !console.is_screen_blanked()
                    && (console.is_ui_dirty()
                        || now_us.saturating_sub(last_ui_refresh_us) >= 100_000)
                {
                    if tracker.visible() {
                        tracker.draw(&mut console, &dsp, timing);
                    } else {
                        console.hide_pointer();
                        console.refresh_shadow_grid(
                            &router,
                            &dsp,
                            opened_count,
                            local_word,
                            timing,
                            heap_stats,
                            now_us,
                        );
                    }
                    last_ui_refresh_us = now_us;
                }
                let _ = console.flush_dirty_to_gop(DEFAULT_DIRTY_CELL_BUDGET);
            }

            if !logged_rx_word {
                if let Some(w) = router.synthesis_remote_word(now_us) {
                    sink.log(format_args!("[LEV-EFI] BBL1 RX word={:#04x}", w));
                    logged_rx_word = true;
                }
            }

            let m = router.metrics();
            let need_xfab = if synth_port_opt.is_some() { 1 } else { 0 };
            // The bounded soak keeps the same DMA periods and final USB report.
            const SOAK: bool = cfg!(feature = "soak-qemu");
            const TARGET_FRAMES: u64 = if SOAK { 1_440_000 } else { 12_000 };
            const TIMEOUT_US: u64 = if SOAK { 45_000_000 } else { 15_000_000 };
            let finished_lab = !continuous_soak
                && !router.has_active_tcp()
                && m.bbl1_tx >= 2
                && m.bbl1_rx_accepted >= 1
                && m.bbc1_tx >= 1
                && m.cross_fabric_relayed >= need_xfab
                && m.tcp_inspections >= 1
                && dsp.rendered_frames() >= TARGET_FRAMES
                && dsp.non_silent_frames() > 0;

            if finished_lab || (!continuous_soak && now_us >= TIMEOUT_US) {
                let hs = QEMU_HEAP.stats();
                sink.log(format_args!(
                    "[LEV-EFI] SUMMARY ports={} frames={} non_silent={} peak={} xruns={} misses={} bbl1_tx={} bbl1_rx={} bbc1_tx={} xfab={} tcp={} tcp_cmds={} bpm={}.{} pat={} lanes_mask={:#04x} routes={} heap_live={} heap_oom={} status={}",
                    router.active_port_count(),
                    dsp.rendered_frames(),
                    dsp.non_silent_frames(),
                    dsp.peak_abs_pcm(),
                    hda.xruns(),
                    timing.deadline_misses.unwrap_or_default(),
                    m.bbl1_tx,
                    m.bbl1_rx_accepted,
                    m.bbc1_tx,
                    m.cross_fabric_relayed,
                    m.tcp_inspections,
                    m.tcp_commands,
                    dsp.bpm_tenths() / 10,
                    dsp.bpm_tenths() % 10,
                    dsp.active_pattern(),
                    dsp.audible_mask(),
                    router.route_count(),
                    hs.live_bytes,
                    hs.oom_failures,
                    if finished_lab { "IO_OK" } else { "TIMEOUT" }
                ));
                break;
            }
            unsafe {
                let _ = (bs.stall)(250);
            }
        }

        let mouse_released = mouse.is_none_or(|m| m.stop(&mut sink));
        unsafe {
            let close_fn: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                EfiHandle,
                EfiHandle,
            ) -> EfiStatus = core::mem::transmute(bs.close_protocol);
            for p in snp_ports.into_iter().flatten() {
                let _ = ((*p.proto).shutdown)(p.proto);
                let _ = ((*p.proto).stop)(p.proto);
                let _ = close_fn(p.handle, &GUID_SNP, image_handle, null_mut());
            }
            if !sink.usb_file.is_null() {
                let _ = ((*sink.usb_file).flush)(sink.usb_file);
                let _ = ((*sink.usb_file).close)(sink.usb_file);
            }
            if !rt.is_null() {
                ((*rt).reset_system)(2, EFI_SUCCESS, 0, null());
            }
        }
        // Do not unload the image with a live callback if ResetSystem returned.
        while !mouse_released {
            core::hint::spin_loop();
        }
        EFI_SUCCESS
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn poll_snp_port(
        port: OpenSnpPort,
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        eth: &mut EthInterface<8>,
        router: &mut DualFabricRouter,
        fabric: FabricId,
        now_us: u64,
        now_ms: u64,
        rx_frame: &mut [u8; 2048],
        tx_frame: &mut [u8; 1514],
    ) {
        for _ in 0..16 {
            let mut sz = rx_frame.len();
            let st = unsafe {
                ((*port.proto).receive)(
                    port.proto,
                    null_mut(),
                    &mut sz,
                    rx_frame.as_mut_ptr(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            if st == 0 {
                if let Some(raw) = rx_frame.get(..sz) {
                    match eth.rx_frame(raw, now_ms, tx_frame) {
                        Ok(RxOutcome::ArpHandled {
                            tx_reply_len,
                            flushed_ipv4_ready,
                        }) => {
                            if tx_reply_len > 0 {
                                let _ = unsafe {
                                    snp_transmit(
                                        port.proto,
                                        bs,
                                        port.tx_page_phys,
                                        &tx_frame[..tx_reply_len],
                                    )
                                };
                            }
                            if flushed_ipv4_ready {
                                if let Ok(Some(flen)) = eth.poll_tx(now_ms, tx_frame) {
                                    let _ = unsafe {
                                        snp_transmit(
                                            port.proto,
                                            bs,
                                            port.tx_page_phys,
                                            &tx_frame[..flen],
                                        )
                                    };
                                }
                            }
                        }
                        Ok(RxOutcome::Ipv4Packet { payload, .. }) => {
                            router.receive_ipv4(fabric, now_us, payload);
                        }
                        _ => {}
                    }
                }
            } else {
                break;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn apply_snp_l2_reconfig(
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        ctrl_port_opt: Option<OpenSnpPort>,
        ctrl_eth_opt: &mut Option<EthInterface<8>>,
        ctrl_net: FabricNetConfig,
        synth_port_opt: Option<OpenSnpPort>,
        synth_eth_opt: &mut Option<EthInterface<8>>,
        synth_net_opt: Option<FabricNetConfig>,
        garp_frame: &mut [u8; 1514],
    ) {
        if let Some(cp) = ctrl_port_opt {
            if let Ok(mut new_eth) = EthInterface::<8>::new(InterfaceConfig {
                local_mac: MacAddr(cp.mac),
                local_ip: EthIpv4(ctrl_net.local_ip.octets()),
                netmask: EthIpv4(ctrl_net.netmask.octets()),
                gateway: ctrl_net.gateway.map(|g| EthIpv4(g.octets())),
                rx_policy: Default::default(),
                arp: Default::default(),
            }) {
                if let Ok(len) = new_eth.encode_gratuitous_arp(garp_frame) {
                    let _ =
                        unsafe { snp_transmit(cp.proto, bs, cp.tx_page_phys, &garp_frame[..len]) };
                }
                *ctrl_eth_opt = Some(new_eth);
            }
        }
        if let (Some(sp), Some(sn)) = (synth_port_opt, synth_net_opt) {
            if let Ok(mut new_s_eth) = EthInterface::<8>::new(InterfaceConfig {
                local_mac: MacAddr(sp.mac),
                local_ip: EthIpv4(sn.local_ip.octets()),
                netmask: EthIpv4(sn.netmask.octets()),
                gateway: sn.gateway.map(|g| EthIpv4(g.octets())),
                rx_policy: Default::default(),
                arp: Default::default(),
            }) {
                if let Ok(len) = new_s_eth.encode_gratuitous_arp(garp_frame) {
                    let _ =
                        unsafe { snp_transmit(sp.proto, bs, sp.tx_page_phys, &garp_frame[..len]) };
                }
                *synth_eth_opt = Some(new_s_eth);
            }
        }
    }

    unsafe fn snp_transmit(
        snp: *mut SnpProtocol,
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        tx_page_phys: u64,
        bytes: &[u8],
    ) -> Result<(), EfiStatus> {
        if bytes.len() > 1514 {
            return Err(EFI_ERROR | 2);
        }
        let dst = tx_page_phys as *mut u8;
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            let s = ((*snp).transmit)(snp, 0, bytes.len(), dst, null_mut(), null_mut(), null_mut());
            if s != EFI_SUCCESS {
                return Err(s);
            }
            for _ in 0..2_000 {
                let mut recycled = null_mut();
                let st = ((*snp).get_status)(snp, null_mut(), &mut recycled);
                if st != EFI_SUCCESS {
                    return Err(st);
                }
                if recycled == dst.cast() {
                    return Ok(());
                }
                let _ = (bs.stall)(50);
            }
        }
        Err(EFI_ERROR | 18)
    }

    unsafe fn discover_qemu_pci_devices(
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        sink: &mut Sink,
        require_nic: bool,
    ) -> Option<(u64, HdaPciScanReport, [EfiHandle; 2], usize, EfiHandle)> {
        let locate_buf_fn: unsafe extern "win64" fn(
            u32,
            *const EfiGuid,
            *mut c_void,
            *mut usize,
            *mut *mut EfiHandle,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.locate_handle_buffer) };
        let handle_proto_fn: unsafe extern "win64" fn(
            EfiHandle,
            *const EfiGuid,
            *mut *mut c_void,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.handle_protocol) };
        let connect_fn: unsafe extern "win64" fn(
            EfiHandle,
            EfiHandle,
            *mut c_void,
            u8,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.connect_controller) };
        let free_pool_fn: unsafe extern "win64" fn(*mut c_void) -> EfiStatus =
            unsafe { core::mem::transmute(bs.free_pool) };

        let mut count = 0usize;
        let mut list: *mut EfiHandle = null_mut();
        if unsafe { locate_buf_fn(2, &GUID_PCI_IO, null_mut(), &mut count, &mut list) }
            != EFI_SUCCESS
            || list.is_null()
        {
            return None;
        }
        let handles = unsafe { slice::from_raw_parts(list, count.min(4096)) };
        let mut hda_scan = HdaPciScanReport::empty();
        // `(prio, pci_io_ptr, bdf, id_dw, sub_cls, bar0_phys, handle)` — picks analog Intel PCH / AMD FCH
        // `0403` controllers ahead of GPU HDMI/DP `0403` functions (`1002`/`10de`) and `0401` SST.
        let mut best_hda: Option<(u8, *mut EfiPciIo, PciBdf, u32, u8, u64, EfiHandle)> = None;
        let mut preferred_nics = [null_mut(); 2];
        let mut nic_n = 0usize;
        let mut fallback_pci_nics = [null_mut(); 4];
        let mut fallback_n = 0usize;

        for &h in handles {
            let mut proto = null_mut();
            if unsafe { handle_proto_fn(h, &GUID_PCI_IO, &mut proto) } != EFI_SUCCESS
                || proto.is_null()
            {
                continue;
            }
            let pci = proto.cast::<EfiPciIo>();
            let mut id_dw = 0u32;
            let mut class_dw = 0u32;
            if unsafe { ((*pci).pci_read)(pci, 2, 0x00, 1, &mut id_dw) } != EFI_SUCCESS
                || unsafe { ((*pci).pci_read)(pci, 2, 0x08, 1, &mut class_dw) } != EFI_SUCCESS
            {
                continue;
            }
            let vendor_id = (id_dw & 0xffff) as u16;
            let device_id = (id_dw >> 16) as u16;
            let base_cls = (class_dw >> 24) as u8;
            let sub_cls = ((class_dw >> 16) & 0xff) as u8;
            if !LAPTOP && matches!(id_dw, 0x1000_1af4 | 0x1041_1af4) && nic_n < preferred_nics.len()
            {
                let _ = unsafe { connect_fn(h, null_mut(), null_mut(), 0) };
                preferred_nics[nic_n] = h;
                nic_n += 1;
            } else if !LAPTOP
                && base_cls == PCI_CLASS_NETWORK
                && fallback_n < fallback_pci_nics.len()
            {
                fallback_pci_nics[fallback_n] = h;
                fallback_n += 1;
            }
            if LAPTOP && base_cls == 4 {
                sink.log(format_args!(
                    "Multimedia {vendor_id:04x}:{device_id:04x} class={:06x}",
                    class_dw >> 8
                ));
                if !leviathan_efi::hda::laptop_audio_supported(
                    vendor_id, device_id, base_cls, sub_cls,
                ) {
                    continue;
                }
            }
            if let Some(role) = classify_hda_pci_role(vendor_id, device_id, base_cls, sub_cls) {
                let prio = role.priority();
                let (mut seg, mut bus, mut dev, mut func) = (0usize, 0usize, 0usize, 0usize);
                let bdf = if unsafe {
                    ((*pci).get_location)(pci, &mut seg, &mut bus, &mut dev, &mut func)
                } == EFI_SUCCESS
                {
                    PciBdf::new(seg as u16, bus as u8, dev as u8, func as u8)
                } else {
                    PciBdf::new(0, 0, 0, 0)
                };
                let mut bar0_lo = 0u32;
                let mut bar0_hi = 0u32;
                if unsafe { ((*pci).pci_read)(pci, 2, 0x10, 1, &mut bar0_lo) } != EFI_SUCCESS
                    || bar0_lo & 3 != 0
                {
                    continue;
                }
                if bar0_lo & 4 != 0
                    && unsafe { ((*pci).pci_read)(pci, 2, 0x14, 1, &mut bar0_hi) } != EFI_SUCCESS
                {
                    continue;
                }
                let bar = ((bar0_hi as u64) << 32) | ((bar0_lo & 0xffff_fff0) as u64);
                hda_scan.record_candidate(HdaPciCandidate {
                    bdf,
                    vendor_id,
                    device_id,
                    base_class: base_cls,
                    sub_class: sub_cls,
                    bar0_phys: bar,
                    role,
                    priority: prio,
                    selected: false,
                });
                let beats_current = match best_hda {
                    Some((cur_p, ..)) => prio > cur_p,
                    None => true,
                };
                if beats_current && bar != 0 {
                    best_hda = Some((prio, pci, bdf, id_dw, sub_cls, bar, h));
                }
            }
        }
        let hda_bar0 = match best_hda {
            Some((prio, pci, bdf, id_dw, sub_cls, bar, handle)) => {
                hda_scan.mark_selected(bdf, bar);
                if !LAPTOP {
                    let mut cmd_sts = 0u32;
                    let _ = unsafe { ((*pci).pci_read)(pci, 2, 0x04, 1, &mut cmd_sts) };
                    cmd_sts |= (1 << 1) | (1 << 2) | (1 << 10);
                    let _ = unsafe { ((*pci).pci_write)(pci, 2, 0x04, 1, &cmd_sts) };
                }
                sink.log(format_args!(
                    "[LEV-EFI] PCI 04{:02x} HDA bdf={} id={:#010x} bar0={:#x} prio={}",
                    sub_cls,
                    FmtPciBdf(bdf),
                    id_dw,
                    bar,
                    prio
                ));
                Some((bar, handle))
            }
            None => None,
        };
        // Connect onboard laptop PCIe Ethernet UNDI/SNP controllers when virtio-net is absent.
        for &fh in &fallback_pci_nics[..fallback_n] {
            if nic_n >= preferred_nics.len() {
                break;
            }
            let _ = unsafe { connect_fn(fh, null_mut(), null_mut(), 0) };
            preferred_nics[nic_n] = fh;
            nic_n += 1;
        }
        unsafe {
            let _ = free_pool_fn(list.cast());
        }
        match hda_bar0 {
            Some((b, handle)) if nic_n >= 1 || !require_nic => {
                Some((b, hda_scan, preferred_nics, nic_n, handle))
            }
            _ => None,
        }
    }

    unsafe fn acquire_exclusive_snp_ports(
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        image: EfiHandle,
        preferred_pci: &[EfiHandle],
        tx_pages_base: u64,
        out_ports: &mut [Option<OpenSnpPort>; 2],
    ) -> usize {
        let locate_buf_fn: unsafe extern "win64" fn(
            u32,
            *const EfiGuid,
            *mut c_void,
            *mut usize,
            *mut *mut EfiHandle,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.locate_handle_buffer) };
        let open_fn: unsafe extern "win64" fn(
            EfiHandle,
            *const EfiGuid,
            *mut *mut c_void,
            EfiHandle,
            EfiHandle,
            u32,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.open_protocol) };
        let free_pool_fn: unsafe extern "win64" fn(*mut c_void) -> EfiStatus =
            unsafe { core::mem::transmute(bs.free_pool) };

        let mut count = 0usize;
        let mut list: *mut EfiHandle = null_mut();
        if unsafe { locate_buf_fn(2, &GUID_SNP, null_mut(), &mut count, &mut list) } != EFI_SUCCESS
            || list.is_null()
            || count == 0
        {
            return 0;
        }
        let handles = unsafe { slice::from_raw_parts(list, count.min(64)) };
        let mut candidates = [null_mut(); 2];
        let mut cand_n = 0usize;

        for &pref in preferred_pci {
            if cand_n < 2 && handles.contains(&pref) {
                candidates[cand_n] = pref;
                cand_n += 1;
            }
        }
        for &h in handles {
            if cand_n < 2 && !candidates[..cand_n].contains(&h) {
                candidates[cand_n] = h;
                cand_n += 1;
            }
        }
        unsafe {
            let _ = free_pool_fn(list.cast());
        }

        let mut opened = 0usize;
        for &h in &candidates[..cand_n] {
            let mut iface = null_mut();
            if unsafe { open_fn(h, &GUID_SNP, &mut iface, image, null_mut(), 0x20) } != EFI_SUCCESS
                || iface.is_null()
            {
                continue;
            }
            let snp = iface.cast::<SnpProtocol>();
            let mac_opt = unsafe {
                let mode = (*snp).mode;
                if mode.is_null() {
                    None
                } else {
                    if (*mode).state == 0 && ((*snp).start)(snp) != EFI_SUCCESS {
                        None
                    } else if (*mode).state == 1 && ((*snp).initialize)(snp, 0, 0) != EFI_SUCCESS {
                        None
                    } else {
                        let _ = ((*snp).receive_filters)(snp, 5, 0, 0, 0, null_mut());
                        let mut m = [0u8; 6];
                        let mac = (*mode).current_addr;
                        m.copy_from_slice(&mac[..6]);
                        Some(m)
                    }
                }
            };
            if let Some(mac) = mac_opt {
                out_ports[opened] = Some(OpenSnpPort {
                    handle: h,
                    proto: snp,
                    mac,
                    tx_page_phys: tx_pages_base + (opened as u64) * (PAGE_SIZE as u64),
                });
                opened += 1;
            }
        }
        // Deterministic MAC ordering: ensure lowest MAC (`..:56`) is Port 0 and `..:57` is Port 1!
        if opened == 2 {
            if let (Some(p0), Some(p1)) = (out_ports[0], out_ports[1]) {
                if p1.mac < p0.mac {
                    out_ports.swap(0, 1);
                }
            }
        }
        opened
    }

    unsafe fn try_open_usb_log(
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        image_handle: EfiHandle,
    ) -> (*mut EfiFileProtocol, bool, Option<UefiFatVolume>) {
        let handle_proto_fn: unsafe extern "win64" fn(
            EfiHandle,
            *const EfiGuid,
            *mut *mut c_void,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.handle_protocol) };

        let mut img_ptr = null_mut();
        if unsafe { handle_proto_fn(image_handle, &GUID_LOADED_IMAGE, &mut img_ptr) } != EFI_SUCCESS
            || img_ptr.is_null()
        {
            return (null_mut(), false, None);
        }
        let dev = unsafe { (*img_ptr.cast::<EfiLoadedImage>()).device_handle };
        let mut fs_ptr = null_mut();
        if unsafe { handle_proto_fn(dev, &GUID_SIMPLE_FS, &mut fs_ptr) } != EFI_SUCCESS
            || fs_ptr.is_null()
        {
            return (null_mut(), false, None);
        }
        let fs = fs_ptr.cast::<EfiSimpleFileSystemProtocol>();
        let uefi_vol = unsafe { UefiFatVolume::from_raw(fs) };
        let mut root: *mut EfiFileProtocol = null_mut();
        if unsafe { ((*fs).open_volume)(fs, &mut root) } != EFI_SUCCESS || root.is_null() {
            return (null_mut(), false, None);
        }

        let tag_name = [
            b'R' as u16,
            b'N' as u16,
            b'E' as u16,
            b'T' as u16,
            b'.' as u16,
            b'T' as u16,
            b'A' as u16,
            b'G' as u16,
            0,
        ];
        let mut tag_file: *mut EfiFileProtocol = null_mut();
        if unsafe { ((*root).open)(root, &mut tag_file, tag_name.as_ptr(), 1, 0) } != EFI_SUCCESS
            || tag_file.is_null()
        {
            // A hand-copied `/EFI/BOOT/BOOTX64.EFI` on a physical laptop ESP without `RNET.TAG`
            // defaults to interactive workstation mode (`continuous_soak = true`) with full FAT32 access.
            unsafe {
                let _ = ((*root).close)(root);
            }
            return (null_mut(), true, uefi_vol);
        }
        let mut tag_buf = [0u8; 32];
        let mut tag_len = tag_buf.len();
        let ok_read = unsafe { ((*tag_file).read)(tag_file, &mut tag_len, tag_buf.as_mut_ptr()) }
            == EFI_SUCCESS;
        unsafe {
            let _ = ((*tag_file).close)(tag_file);
        }
        let mut tag_slice: &[u8] = if ok_read { &tag_buf[..tag_len] } else { &[] };
        while let Some((&b, rest)) = tag_slice.split_first() {
            if b.is_ascii_whitespace() {
                tag_slice = rest;
            } else {
                break;
            }
        }
        while let Some((&b, rest)) = tag_slice.split_last() {
            if b.is_ascii_whitespace() {
                tag_slice = rest;
            } else {
                break;
            }
        }
        let is_diag = tag_slice == b"ARRNET-DIAG-1";
        let is_live = tag_slice == b"LEVIATHAN-LIVE-1";
        if !is_live && (!is_diag || LAPTOP) {
            unsafe {
                let _ = ((*root).close)(root);
            }
            return (null_mut(), true, uefi_vol);
        }

        let mut log_name = [
            b'L' as u16,
            b'E' as u16,
            b'V' as u16,
            b'0' as u16,
            b'0' as u16,
            b'0' as u16,
            b'1' as u16,
            b'.' as u16,
            b'T' as u16,
            b'X' as u16,
            b'T' as u16,
            0,
        ];
        let mut out_file: *mut EfiFileProtocol = null_mut();
        // Keep each attempt distinct, including a retry with SILENT.TXT.
        if LAPTOP {
            for index in 1..=9999 {
                let mut v = index;
                for digit in log_name[3..7].iter_mut().rev() {
                    *digit = u16::from(b'0') + v % 10;
                    v /= 10;
                }
                let status =
                    unsafe { ((*root).open)(root, &mut out_file, log_name.as_ptr(), 1, 0) };
                if status == EFI_ERROR | 14 {
                    break;
                }
                if status != EFI_SUCCESS || out_file.is_null() || index == 9999 {
                    unsafe {
                        ((*root).close)(root);
                    }
                    return (null_mut(), false, None);
                }
                unsafe {
                    ((*out_file).close)(out_file);
                }
                out_file = null_mut();
            }
        }
        let create_rw = 0x8000_0000_0000_0003u64;
        if unsafe { ((*root).open)(root, &mut out_file, log_name.as_ptr(), create_rw, 0) }
            != EFI_SUCCESS
        {
            out_file = null_mut();
        }
        unsafe {
            let _ = ((*root).close)(root);
        }
        (out_file, is_live, uefi_vol)
    }
}

#[cfg(all(any(target_os = "uefi", feature = "host-check"), feature = "hardware"))]
pub mod hardware_boot {
    use core::fmt::Write;
    use core::net::{Ipv4Addr as CoreIpv4, SocketAddrV4};
    #[cfg(target_os = "uefi")]
    use core::panic::PanicInfo;
    use core::ptr::{null, read_volatile, write_volatile};
    use core::slice;

    use leviathan_efi::dsp_engine::BareMetalDspEngine;
    use leviathan_efi::hda::{
        scan_ecam_for_hda_with_report, HdaController, HdaDmaLayout, HdaPciScanReport, HDA_DMA_PAGES,
    };
    use leviathan_efi::router::{
        DualFabricRouter, FabricId, RouteOp, RouterConfig, StudioRoute, SynthFabricConfig,
        DEFAULT_BYTEBUS_PORT, DEFAULT_RELAY_PORT,
    };
    use rnet_efi::acpi::{
        parse_dmar_for_bdf, parse_ivrs_for_bdf, parse_mcfg_for_segment, parse_rsdp_xsdt_addr,
        parse_xsdt_entries, McfgRegion, PciBdf,
    };
    use rnet_efi::alloc_arena::ReclaimingArenaAllocator;
    use rnet_efi::clock::{sample_hw_entropy_u64, TscClock};
    use rnet_efi::core_bridge::BareMetalRng;
    use rnet_efi::dma::{BounceArenaLayout, ARENA_ALLOC_PAGES, MAX_ISOLATED_NICS, PAGE_SIZE};
    use rnet_efi::gop_hud::{
        pack_rgb, DualConsole, GopStatusHud, HudHardwareIdentity, HudLiveTelemetry, NegCtrlState,
    };
    use rnet_efi::iommu::{
        ActiveIommu, AmdViController, AuxIommuDevice, MultiPortAmdViTableStorage,
        MultiPortVtDTableStorage, NicIommuPort, VtDController,
    };
    use rnet_efi::nic::ActiveNicPmd;
    use rnet_efi::pci::{scan_ecam_for_nics, DiscoveredNic, NicKind};
    use rnet_efi::pmd::NicDriver;
    use rnet_efi::serial::Com1Serial;
    use rnet_efi::uefi_ffi::{
        discover_gop_framebuffer, find_acpi2_rsdp_phys, EfiHandle, EfiStatus, EfiSystemTable,
        EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_DATA, EFI_SUCCESS,
    };
    use rnet_eth::{EthInterface, InterfaceConfig, Ipv4Addr as EthIpv4, RxOutcome, TxOutcome};

    #[cfg_attr(target_os = "uefi", global_allocator)]
    static HW_HEAP: ReclaimingArenaAllocator = ReclaimingArenaAllocator::uninitialized();

    const HEAP_PAGES: usize = 8192; // 32 MiB reclaiming slab + coalescing arena
    const AMDVI_DEV_PAGES: usize = 512;
    const CTRL_LOCAL_IP: [u8; 4] = [192, 168, 77, 2];
    const CTRL_PEER_IP: [u8; 4] = [192, 168, 77, 1];
    const SYNTH_LOCAL_IP: [u8; 4] = [192, 168, 78, 2];
    const SYNTH_PEER_IP: [u8; 4] = [192, 168, 78, 1];

    #[cfg(target_os = "uefi")]
    #[panic_handler]
    fn panic(info: &PanicInfo<'_>) -> ! {
        let mut com1 = Com1Serial;
        let _ = writeln!(com1, "\n[leviathan-efi:hw] PANIC: {}", info);
        loop {
            core::hint::spin_loop();
        }
    }

    #[cfg_attr(target_os = "uefi", no_mangle)]
    pub unsafe extern "win64" fn efi_main(
        image_handle: EfiHandle,
        system_table: *mut EfiSystemTable,
    ) -> EfiStatus {
        Com1Serial::init();
        let rsdp_phys = match unsafe { find_acpi2_rsdp_phys(system_table) } {
            Some(p) => p,
            None => return 1,
        };
        let bs_ptr = unsafe { (*system_table).boot_services };
        let bs = unsafe { &*bs_ptr };
        let _ = unsafe { (bs.set_watchdog_timer)(0, 0, 0, null()) };
        let gop_fb = unsafe { discover_gop_framebuffer(bs_ptr) };

        let mut heap_phys = 0u64;
        let mut nic0_arena_phys = 0u64;
        let mut nic1_arena_phys = 0u64;
        let mut hda_dma_phys = 0u64;
        let mut iommu_tbl_phys = 0u64;
        let iommu_bytes =
            core::mem::size_of::<MultiPortAmdViTableStorage<MAX_ISOLATED_NICS, AMDVI_DEV_PAGES>>()
                .max(core::mem::size_of::<
                    MultiPortVtDTableStorage<MAX_ISOLATED_NICS>,
                >());
        let iommu_pages = (iommu_bytes + PAGE_SIZE - 1) / PAGE_SIZE;

        unsafe {
            if (bs.allocate_pages)(
                EFI_ALLOCATE_ANY_PAGES,
                EFI_LOADER_DATA,
                HEAP_PAGES,
                &mut heap_phys,
            ) != EFI_SUCCESS
                || (bs.allocate_pages)(
                    EFI_ALLOCATE_ANY_PAGES,
                    EFI_LOADER_DATA,
                    ARENA_ALLOC_PAGES,
                    &mut nic0_arena_phys,
                ) != EFI_SUCCESS
                || (bs.allocate_pages)(
                    EFI_ALLOCATE_ANY_PAGES,
                    EFI_LOADER_DATA,
                    ARENA_ALLOC_PAGES,
                    &mut nic1_arena_phys,
                ) != EFI_SUCCESS
                || (bs.allocate_pages)(
                    EFI_ALLOCATE_ANY_PAGES,
                    EFI_LOADER_DATA,
                    HDA_DMA_PAGES,
                    &mut hda_dma_phys,
                ) != EFI_SUCCESS
                || (bs.allocate_pages)(
                    EFI_ALLOCATE_ANY_PAGES,
                    EFI_LOADER_DATA,
                    iommu_pages,
                    &mut iommu_tbl_phys,
                ) != EFI_SUCCESS
            {
                return 2;
            }
            // Initialize page contents before borrowing the typed translation tables.
            core::ptr::write_bytes(iommu_tbl_phys as *mut u8, 0, iommu_pages * PAGE_SIZE);
            HW_HEAP.init(heap_phys as usize, HEAP_PAGES * PAGE_SIZE);
        }

        let t0 = TscClock::read_tsc();
        let _ = unsafe { (bs.stall)(10_000) };
        let t1 = TscClock::read_tsc();
        let clock = TscClock::from_calibration(t1, t1.saturating_sub(t0) / 10);

        let mut mmap_buf = [0u8; 16384];
        let mut exited = false;
        for _ in 0..4 {
            let mut mmap_size = mmap_buf.len();
            let mut map_key = 0usize;
            let mut desc_size = 0usize;
            let mut desc_ver = 0u32;
            unsafe {
                if (bs.get_memory_map)(
                    &mut mmap_size,
                    mmap_buf.as_mut_ptr(),
                    &mut map_key,
                    &mut desc_size,
                    &mut desc_ver,
                ) == EFI_SUCCESS
                    && (bs.exit_boot_services)(image_handle, map_key) == EFI_SUCCESS
                {
                    exited = true;
                    break;
                }
            }
        }
        if !exited {
            return 3;
        }

        #[cfg(all(target_arch = "x86_64", target_os = "uefi"))]
        unsafe {
            leviathan_efi::fpu::init_bare_metal_fpu_ring0();
        }

        let mut hud_opt = match gop_fb {
            Some(fb) => Some(unsafe { GopStatusHud::init(fb) }),
            None => None,
        };

        let rsdp_slice = unsafe { slice::from_raw_parts(rsdp_phys as *const u8, 36) };
        let xsdt_phys = match parse_rsdp_xsdt_addr(rsdp_slice) {
            Ok(p) => p,
            Err(_) => halt_forever(&mut hud_opt, "invalid ACPI RSDP"),
        };
        let xsdt_len = unsafe { read_volatile((xsdt_phys + 4) as *const u32) as usize };
        let xsdt_slice = unsafe { slice::from_raw_parts(xsdt_phys as *const u8, xsdt_len) };
        let mut sdt_ptrs = [0u64; 64];
        let n_sdts = match parse_xsdt_entries(xsdt_slice, &mut sdt_ptrs) {
            Ok(n) => n,
            Err(_) => halt_forever(&mut hud_opt, "invalid ACPI XSDT"),
        };

        let mut mcfg_opt: Option<McfgRegion> = None;
        let mut dmar_opt: Option<&[u8]> = None;
        let mut ivrs_opt: Option<&[u8]> = None;
        for &ptr in &sdt_ptrs[..n_sdts] {
            if ptr == 0 {
                continue;
            }
            let len = unsafe { read_volatile((ptr + 4) as *const u32) as usize };
            let tbl = unsafe { slice::from_raw_parts(ptr as *const u8, len) };
            if tbl.get(..4) == Some(b"MCFG") {
                if let Ok(m) = parse_mcfg_for_segment(tbl, 0) {
                    mcfg_opt = Some(m);
                }
            } else if tbl.get(..4) == Some(b"DMAR") {
                dmar_opt = Some(tbl);
            } else if tbl.get(..4) == Some(b"IVRS") {
                ivrs_opt = Some(tbl);
            }
        }
        let mcfg = match mcfg_opt {
            Some(m) => m,
            None => halt_forever(&mut hud_opt, "ACPI MCFG missing"),
        };

        // Enumerate 1..=2 supported PCIe NICs + 1 PCIe Intel HDA controller (`0403`)
        // and clear Bus Master on EVERY device before activating IOMMU domains!
        let mut nics_pci = [DiscoveredNic {
            kind: NicKind::IntelI225,
            bdf: PciBdf::new(0, 0, 0, 0),
            vendor_id: 0,
            device_id: 0,
            bar0_phys: 0,
            mmio_bar_slot: 0,
            ecam_fn_phys: 0,
        }; 2];
        let nic_count = unsafe { scan_ecam_for_nics(mcfg, &mut nics_pci) };
        if nic_count == 0 {
            halt_forever(
                &mut hud_opt,
                "no Intel I225/I226 or Realtek RTL8125/8126 NICs found",
            );
        }
        let mut hda_pci_scan = HdaPciScanReport::empty();
        let hda_pci = match unsafe { scan_ecam_for_hda_with_report(mcfg, &mut hda_pci_scan) } {
            Some(h) => h,
            None => halt_forever(&mut hud_opt, "no PCIe 0403 Intel HDA controller found"),
        };
        unsafe {
            for nic in &nics_pci[..nic_count] {
                nic.disable_bus_master_enable_mmio();
            }
            hda_pci.disable_bus_master_enable_mmio();
        }

        let arena0 = BounceArenaLayout::for_port(nic0_arena_phys, 0).unwrap();
        let arena1 = BounceArenaLayout::for_port(nic1_arena_phys, 1).unwrap();
        let hda_dma = HdaDmaLayout::new_iommu(hda_dma_phys).unwrap();
        let aux_iommu = AuxIommuDevice {
            bdf: hda_pci.bdf,
            region: hda_dma.as_aux_dma_region().unwrap(),
        };

        let iommu_ports = [
            NicIommuPort {
                bdf: nics_pci[0].bdf,
                arena: arena0,
            },
            NicIommuPort {
                bdf: nics_pci[1].bdf,
                arena: arena1,
            },
        ];
        let active_ports = &iommu_ports[..nic_count];

        let active_iommu: ActiveIommu = if let Some(dmar_bytes) = dmar_opt {
            let drhd = match parse_dmar_for_bdf(dmar_bytes, nics_pci[0].bdf) {
                Ok(d) => d,
                Err(_) => halt_forever(&mut hud_opt, "no VT-d DRHD covers NIC 0 BDF"),
            };
            for port in active_ports.iter().skip(1) {
                match parse_dmar_for_bdf(dmar_bytes, port.bdf) {
                    Ok(d) if d.register_base_phys == drhd.register_base_phys => {}
                    _ => halt_forever(&mut hud_opt, "NIC ports span distinct VT-d DRHD units"),
                }
            }
            match parse_dmar_for_bdf(dmar_bytes, hda_pci.bdf) {
                Ok(d) if d.register_base_phys == drhd.register_base_phys => {}
                _ => halt_forever(&mut hud_opt, "HDA BDF spans distinct VT-d DRHD unit"),
            }
            let vtd = unsafe { VtDController::new(drhd.register_base_phys as usize) };
            let vtd_storage = unsafe {
                &mut *(iommu_tbl_phys as *mut MultiPortVtDTableStorage<MAX_ISOLATED_NICS>)
            };
            if !vtd_storage.populate(
                iommu_tbl_phys,
                active_ports,
                Some(aux_iommu),
                vtd.prefers_3_level_agaw(),
            ) {
                halt_forever(&mut hud_opt, "VT-d per-BDF domain populate failed");
            }
            let raw_bytes = unsafe {
                slice::from_raw_parts(
                    iommu_tbl_phys as *const u8,
                    core::mem::size_of::<MultiPortVtDTableStorage<MAX_ISOLATED_NICS>>(),
                )
            };
            if !vtd.enable_translation(iommu_tbl_phys, raw_bytes, 1_000_000) {
                halt_forever(&mut hud_opt, "VT-d enable_translation timed out");
            }
            ActiveIommu::VtD(vtd)
        } else if let Some(ivrs_bytes) = ivrs_opt {
            let ivhd = match parse_ivrs_for_bdf(ivrs_bytes, nics_pci[0].bdf) {
                Ok(d) => d,
                Err(_) => halt_forever(&mut hud_opt, "no AMD-Vi IVHD covers NIC 0 segment"),
            };
            for port in active_ports.iter().skip(1) {
                match parse_ivrs_for_bdf(ivrs_bytes, port.bdf) {
                    Ok(d) if d.register_base_phys == ivhd.register_base_phys => {}
                    _ => halt_forever(&mut hud_opt, "NIC ports span distinct AMD-Vi IVHD units"),
                }
            }
            match parse_ivrs_for_bdf(ivrs_bytes, hda_pci.bdf) {
                Ok(d) if d.register_base_phys == ivhd.register_base_phys => {}
                _ => halt_forever(&mut hud_opt, "HDA BDF spans distinct AMD-Vi IVHD unit"),
            }
            let amd_storage = unsafe {
                &mut *(iommu_tbl_phys
                    as *mut MultiPortAmdViTableStorage<MAX_ISOLATED_NICS, AMDVI_DEV_PAGES>)
            };
            let mut active_domains = [(PciBdf::new(0, 0, 0, 0), 0u16); 5];
            let dom_n = amd_storage.populate(
                iommu_tbl_phys,
                active_ports,
                Some(aux_iommu),
                &mut active_domains,
            );
            if dom_n == 0 {
                halt_forever(&mut hud_opt, "AMD-Vi per-BDF domain populate failed");
            }
            let cmd_phys =
                MultiPortAmdViTableStorage::<MAX_ISOLATED_NICS, AMDVI_DEV_PAGES>::cmd_buf_phys(
                    iommu_tbl_phys,
                );
            let evt_phys =
                MultiPortAmdViTableStorage::<MAX_ISOLATED_NICS, AMDVI_DEV_PAGES>::evt_buf_phys(
                    iommu_tbl_phys,
                );
            let amdvi = unsafe {
                AmdViController::new(
                    ivhd.register_base_phys as usize,
                    iommu_tbl_phys,
                    AMDVI_DEV_PAGES,
                    cmd_phys,
                    evt_phys,
                )
            };
            let raw_bytes = unsafe {
                slice::from_raw_parts(
                    iommu_tbl_phys as *const u8,
                    core::mem::size_of::<
                        MultiPortAmdViTableStorage<MAX_ISOLATED_NICS, AMDVI_DEV_PAGES>,
                    >(),
                )
            };
            if !amdvi.enable_translation_multi(
                &active_domains[..dom_n],
                raw_bytes,
                1_000_000,
                || clock.delay_us(10),
            ) {
                halt_forever(
                    &mut hud_opt,
                    "AMD-Vi multi-domain COMPLETION_WAIT timed out",
                );
            }
            ActiveIommu::AmdVi(amdvi)
        } else {
            halt_forever(&mut hud_opt, "neither DMAR nor IVRS present in ACPI");
        };

        unsafe {
            for nic in &nics_pci[..nic_count] {
                nic.enable_bus_master();
            }
            hda_pci.enable_bus_master();
        }

        // Bring up Port 0 (Control Plane) and execute mandatory 0xDEAD_0000 negative control!
        let mut nic0 =
            match unsafe { ActiveNicPmd::init_discovered(nics_pci[0], arena0, 1_000_000) } {
                Ok(n) => n,
                Err(_) => halt_forever(&mut hud_opt, "NIC Port 0 PMD init failed"),
            };
        if nic0
            .verify_iommu_negative_control(
                &active_iommu,
                nics_pci[0].bdf.source_id(),
                200_000,
                || clock.delay_us(2),
            )
            .is_err()
        {
            halt_forever(
                &mut hud_opt,
                "Port 0 0xDEAD_0000 IOMMU negative control failed",
            );
        }

        // Optionally bring up Port 1 (Dedicated Synth Fabric) and execute its own 0xDEAD_0000 negative control!
        let mut nic1_opt = if nic_count >= 2 {
            let mut n1 =
                match unsafe { ActiveNicPmd::init_discovered(nics_pci[1], arena1, 1_000_000) } {
                    Ok(n) => n,
                    Err(_) => halt_forever(&mut hud_opt, "NIC Port 1 PMD init failed"),
                };
            if n1
                .verify_iommu_negative_control(
                    &active_iommu,
                    nics_pci[1].bdf.source_id(),
                    200_000,
                    || clock.delay_us(2),
                )
                .is_err()
            {
                halt_forever(
                    &mut hud_opt,
                    "Port 1 0xDEAD_0000 IOMMU negative control failed",
                );
            }
            Some(n1)
        } else {
            None
        };

        let mut hda = match unsafe {
            HdaController::init(hda_pci.bar0_phys as usize, hda_dma, |us| clock.delay_us(us))
        } {
            Ok(c) => c,
            Err(_) => halt_forever(&mut hud_opt, "PCIe Intel HDA init failed"),
        };
        hda.set_pci_scan_report(hda_pci_scan);

        let mut rng = BareMetalRng::from_boot_entropy(
            [
                sample_hw_entropy_u64().0,
                sample_hw_entropy_u64().0,
                sample_hw_entropy_u64().0,
                sample_hw_entropy_u64().0,
            ],
            nic0.mac_addr(),
            clock.cycles_per_ms(),
        );
        let mut ctrl_prf = [0u8; 16];
        let mut synth_prf = [0u8; 16];
        rng.fill_bytes(&mut ctrl_prf);
        rng.fill_bytes(&mut synth_prf);

        let ctrl_peer = SocketAddrV4::new(
            CoreIpv4::new(
                CTRL_PEER_IP[0],
                CTRL_PEER_IP[1],
                CTRL_PEER_IP[2],
                CTRL_PEER_IP[3],
            ),
            DEFAULT_RELAY_PORT,
        );
        let synth_peer = SocketAddrV4::new(
            CoreIpv4::new(
                SYNTH_PEER_IP[0],
                SYNTH_PEER_IP[1],
                SYNTH_PEER_IP[2],
                SYNTH_PEER_IP[3],
            ),
            DEFAULT_BYTEBUS_PORT,
        );

        let synth_fabric = nic1_opt.as_ref().map(|_| SynthFabricConfig {
            local_ip: CoreIpv4::new(
                SYNTH_LOCAL_IP[0],
                SYNTH_LOCAL_IP[1],
                SYNTH_LOCAL_IP[2],
                SYNTH_LOCAL_IP[3],
            ),
            synth_peer,
            prf_secret: synth_prf,
        });

        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let mut router = match DualFabricRouter::new(RouterConfig {
            control_ip: CoreIpv4::new(
                CTRL_LOCAL_IP[0],
                CTRL_LOCAL_IP[1],
                CTRL_LOCAL_IP[2],
                CTRL_LOCAL_IP[3],
            ),
            bytebus_port: DEFAULT_BYTEBUS_PORT,
            control_peer: ctrl_peer,
            synth_fabric,
            tx_stream: 1,
            rx_stream: 3,
            receive_selected: true,
            session_entropy: rng.next_u64(),
            control_prf_secret: ctrl_prf,
        }) {
            Some(r) => r,
            None => halt_forever(&mut hud_opt, "DualFabricRouter config invalid"),
        };
        router.set_boot_gateways(
            Some(CoreIpv4::new(
                CTRL_PEER_IP[0],
                CTRL_PEER_IP[1],
                CTRL_PEER_IP[2],
                CTRL_PEER_IP[3],
            )),
            nic1_opt.as_ref().map(|_| {
                CoreIpv4::new(
                    SYNTH_PEER_IP[0],
                    SYNTH_PEER_IP[1],
                    SYNTH_PEER_IP[2],
                    SYNTH_PEER_IP[3],
                )
            }),
        );
        router.set_hda_topology(*hda.topology());

        if nic1_opt.is_some() {
            if let Some(route) = StudioRoute::new(
                FabricId::ControlPort0,
                ctrl_peer,
                2,
                FabricId::SynthPort1,
                synth_peer,
                102,
                RouteOp::Identity,
                rng.next_u64(),
            ) {
                let _ = router.upsert_route(route);
            }
        }

        let mut eth0 = match EthInterface::<16>::new(InterfaceConfig {
            local_mac: nic0.mac_addr(),
            local_ip: EthIpv4(CTRL_LOCAL_IP),
            netmask: EthIpv4([255, 255, 255, 0]),
            gateway: Some(EthIpv4(CTRL_PEER_IP)),
            rx_policy: Default::default(),
            arp: Default::default(),
        }) {
            Ok(e) => e,
            Err(_) => halt_forever(&mut hud_opt, "Port 0 EthInterface init failed"),
        };

        let mut eth1_opt = match nic1_opt.as_ref() {
            Some(n1) => EthInterface::<16>::new(InterfaceConfig {
                local_mac: n1.mac_addr(),
                local_ip: EthIpv4(SYNTH_LOCAL_IP),
                netmask: EthIpv4([255, 255, 255, 0]),
                gateway: Some(EthIpv4(SYNTH_PEER_IP)),
                rx_policy: Default::default(),
                arp: Default::default(),
            })
            .ok(),
            None => None,
        };

        let mut hw_identity = HudHardwareIdentity {
            iommu_name: active_iommu.backend_name(),
            iommu_mmio_phys: active_iommu.mmio_base_phys(),
            neg_ctrl: NegCtrlState::Passed,
            nic_vendor: nics_pci[0].vendor_id,
            nic_device: nics_pci[0].device_id,
            nic_bdf: nics_pci[0].bdf,
            mac: nic0.mac_addr(),
            local_ip: EthIpv4(CTRL_LOCAL_IP),
            gateway_ip: EthIpv4(CTRL_PEER_IP),
        };
        if let Some(hud) = hud_opt.as_mut() {
            hud.render_identity(&hw_identity);
        }

        let _ = writeln!(
            DualConsole {
                hud: hud_opt.as_mut()
            },
            "[leviathan-efi v0.2] LIVE ports={} port0={} HDA cad={} session={}",
            router.active_port_count(),
            nic0.driver_name(),
            hda.codec_cad(),
            router.endpoint().session()
        );

        let mut rx_buf = [0u8; 2048];
        let mut tx_frame = [0u8; 1514];
        let mut last_hud_sec = u64::MAX;
        let mut runtime_faults = 0u64;
        let mut hw_was_blanked = false;
        let mut hw_blank_y = 0u32;

        loop {
            let now_us = hda.poll_clock_us();
            let now_ms = now_us / 1_000;
            let remote_word = router.synthesis_remote_word(now_us);

            let mut dur_ring = [0u64; 8];
            let mut dur_n = 0usize;
            let _ = hda.poll_and_fill(
                4,
                |pcm_block| {
                    dsp.render_quantum(remote_word, pcm_block, None);
                },
                |dur_us| {
                    if dur_n < dur_ring.len() {
                        dur_ring[dur_n] = dur_us;
                        dur_n += 1;
                    }
                },
            );
            for &d in &dur_ring[..dur_n] {
                dsp.record_quantum_duration_us(d);
            }

            // Poll Port 0 (Control Plane) RX
            for _ in 0..16 {
                let n = match nic0.poll_rx(&mut rx_buf) {
                    Some(len) => len,
                    None => break,
                };
                if let Some(raw) = rx_buf.get(..n) {
                    match eth0.rx_frame(raw, now_ms, &mut tx_frame) {
                        Ok(RxOutcome::ArpHandled {
                            tx_reply_len,
                            flushed_ipv4_ready,
                        }) => {
                            if tx_reply_len > 0 {
                                let _ = nic0.submit_tx(&tx_frame[..tx_reply_len]);
                            }
                            if flushed_ipv4_ready {
                                if let Ok(Some(flen)) = eth0.poll_tx(now_ms, &mut tx_frame) {
                                    let _ = nic0.submit_tx(&tx_frame[..flen]);
                                }
                            }
                        }
                        Ok(RxOutcome::Ipv4Packet { payload, .. }) => {
                            router.receive_ipv4(FabricId::ControlPort0, now_us, payload);
                        }
                        _ => {}
                    }
                }
            }

            // Poll Port 1 (Dedicated Synth Fabric) RX
            if let (Some(n1), Some(e1)) = (nic1_opt.as_mut(), eth1_opt.as_mut()) {
                for _ in 0..16 {
                    let n = match n1.poll_rx(&mut rx_buf) {
                        Some(len) => len,
                        None => break,
                    };
                    if let Some(raw) = rx_buf.get(..n) {
                        match e1.rx_frame(raw, now_ms, &mut tx_frame) {
                            Ok(RxOutcome::ArpHandled {
                                tx_reply_len,
                                flushed_ipv4_ready,
                            }) => {
                                if tx_reply_len > 0 {
                                    let _ = n1.submit_tx(&tx_frame[..tx_reply_len]);
                                }
                                if flushed_ipv4_ready {
                                    if let Ok(Some(flen)) = e1.poll_tx(now_ms, &mut tx_frame) {
                                        let _ = n1.submit_tx(&tx_frame[..flen]);
                                    }
                                }
                            }
                            Ok(RxOutcome::Ipv4Packet { payload, .. }) => {
                                router.receive_ipv4(FabricId::SynthPort1, now_us, payload);
                            }
                            _ => {}
                        }
                    }
                }
            }

            let timing = dsp.audio_timing(hda.xruns());
            let local_word = dsp.local_word();
            let publications = dsp.bus_publications();
            let heap_stats = HW_HEAP.stats();
            let mut tx_ctrl = [0u8; 1514];
            let mut tx_synth = [0u8; 1514];
            router.step(
                &mut dsp,
                local_word,
                publications,
                timing,
                heap_stats,
                now_us,
                |ipv4_pkt| {
                    if let Ok(TxOutcome::FrameReady(len) | TxOutcome::ArpRequestSent(len)) =
                        eth0.tx_ipv4(ipv4_pkt, now_ms, &mut tx_ctrl)
                    {
                        let _ = nic0.submit_tx(&tx_ctrl[..len]);
                    }
                },
                |ipv4_pkt| {
                    if let (Some(n1), Some(e1)) = (nic1_opt.as_mut(), eth1_opt.as_mut()) {
                        if let Ok(TxOutcome::FrameReady(len) | TxOutcome::ArpRequestSent(len)) =
                            e1.tx_ipv4(ipv4_pkt, now_ms, &mut tx_synth)
                        {
                            let _ = n1.submit_tx(&tx_synth[..len]);
                        }
                    }
                },
            );
            if let Some((c_net, s_net)) = router.take_pending_l2_reconfig() {
                if let Ok(mut new_e0) = EthInterface::<16>::new(InterfaceConfig {
                    local_mac: nic0.mac_addr(),
                    local_ip: EthIpv4(c_net.local_ip.octets()),
                    netmask: EthIpv4(c_net.netmask.octets()),
                    gateway: c_net.gateway.map(|g| EthIpv4(g.octets())),
                    rx_policy: Default::default(),
                    arp: Default::default(),
                }) {
                    if let Ok(len) = new_e0.encode_gratuitous_arp(&mut tx_frame) {
                        let _ = nic0.submit_tx(&tx_frame[..len]);
                    }
                    eth0 = new_e0;
                    hw_identity.local_ip = EthIpv4(c_net.local_ip.octets());
                    hw_identity.gateway_ip =
                        EthIpv4(c_net.gateway.unwrap_or(CoreIpv4::new(0, 0, 0, 0)).octets());
                    if !router.is_screen_blanked() {
                        if let Some(hud) = hud_opt.as_mut() {
                            hud.render_identity(&hw_identity);
                        }
                    }
                }
                if let (Some(n1), Some(sn)) = (nic1_opt.as_mut(), s_net) {
                    if let Ok(mut new_e1) = EthInterface::<16>::new(InterfaceConfig {
                        local_mac: n1.mac_addr(),
                        local_ip: EthIpv4(sn.local_ip.octets()),
                        netmask: EthIpv4(sn.netmask.octets()),
                        gateway: sn.gateway.map(|g| EthIpv4(g.octets())),
                        rx_policy: Default::default(),
                        arp: Default::default(),
                    }) {
                        if let Ok(len) = new_e1.encode_gratuitous_arp(&mut tx_frame) {
                            let _ = n1.submit_tx(&tx_frame[..len]);
                        }
                        eth1_opt = Some(new_e1);
                    }
                }
            }
            if let Some(ov) = router.pop_pending_hda_override() {
                let _ = unsafe { hda.apply_pin_override(ov, |us| clock.delay_us(us)) };
                if !router.has_pending_hda_overrides() {
                    router.set_hda_topology(*hda.topology());
                }
            }

            let _ = router.poll_headless_blank_timeout(now_us);
            let now_blanked = router.is_screen_blanked();
            if now_blanked && !hw_was_blanked {
                hw_blank_y = 0;
            } else if !now_blanked && hw_was_blanked {
                if let Some(hud) = hud_opt.as_mut() {
                    hud.render_identity(&hw_identity);
                }
                last_hud_sec = u64::MAX;
            }
            hw_was_blanked = now_blanked;

            if now_blanked {
                if let Some(fb) = gop_fb {
                    if hw_blank_y < fb.height {
                        let y_end = hw_blank_y.saturating_add(16).min(fb.height);
                        let black = pack_rgb(fb.format, 0, 0, 0);
                        let base = fb.fb_base_phys as *mut u32;
                        for y in hw_blank_y..y_end {
                            let row_off = (y as usize).saturating_mul(fb.stride_pixels as usize);
                            for x in 0..(fb.width as usize) {
                                if (row_off + x) * 4 < fb.fb_size_bytes {
                                    unsafe { write_volatile(base.add(row_off + x), black) };
                                }
                            }
                        }
                        hw_blank_y = y_end;
                    }
                }
            }

            // 1 Hz GOP HUD telemetry refresh + runtime IOMMU fault monitor
            let up_sec = now_ms / 1_000;
            if up_sec != last_hud_sec {
                last_hud_sec = up_sec;
                if active_iommu.poll_and_clear_fault().is_some() {
                    runtime_faults = runtime_faults.saturating_add(1);
                }
                if !now_blanked {
                    if let Some(hud) = hud_opt.as_mut() {
                        let m = router.metrics();
                        hud.render_telemetry(&HudLiveTelemetry {
                            uptime_secs: up_sec,
                            link_up: nic0.is_link_up(),
                            eth: *eth0.stats(),
                            icmp_echo_replies: m.bbl1_tx,
                            udp_replies: m.bbl1_rx_accepted + m.relayed_frames,
                            runtime_iommu_faults: runtime_faults,
                        });
                    }
                }
            }
        }
    }

    fn halt_forever(hud: &mut Option<GopStatusHud>, msg: &str) -> ! {
        let _ = writeln!(
            DualConsole { hud: hud.as_mut() },
            "[leviathan-efi] FATAL: {}",
            msg
        );
        loop {
            core::hint::spin_loop();
        }
    }
}

#[cfg(not(target_os = "uefi"))]
fn main() {
    leviathan_efi::fpu::init_host_or_noop_mxcsr();
    println!(
        "Build for UEFI with: ./scripts/build_uefi.sh [snp-qemu|soak-qemu|live-qemu|hardware]"
    );
}
