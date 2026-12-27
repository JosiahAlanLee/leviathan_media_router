// SPDX-License-Identifier: BSD-3-Clause
#![cfg_attr(target_os = "uefi", no_std)]
#![cfg_attr(target_os = "uefi", no_main)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Bootable `/EFI/BOOT/BOOTX64.EFI` bare-metal DSP + ByteBus LAN media-router.
//!
//! Two compile-time profiles:
//! 1. Default (`--features snp-qemu`): rootless QEMU `6.2+` OVMF lab harness
//!    pairing UEFI `SimpleNetworkProtocol` (`virtio-net-pci` over a private
//!    `socketpair`) with direct PCIe MMIO Intel HDA (`-device intel-hda
//!    -device hda-output` -> 48 kHz WAV capture) and `RNET.TAG` USB log output.
//! 2. Bare metal (`--no-default-features --features hardware`): post-`ExitBootServices`
//!    appliance enabling Ring-0 `SSE2` + `MXCSR` `FTZ|DAZ`, dual-BDF Intel VT-d /
//!    256-bus AMD-Vi IOMMU isolation (`NIC @ 0x1000_0000`, `HDA @ 0x1020_0000`
//!    with Read-Only `BDL`/PCM pages), `0xDEAD_0000` DMA fault negative control,
//!    Intel `I225/I226` or Realtek `RTL8125/8126` Queue-0 PMD, PCIe Intel HDA
//!    `0403`, and UEFI GOP HUD.

#[cfg(all(target_os = "uefi", not(target_arch = "x86_64")))]
compile_error!("leviathan-efi targets x86_64 UEFI.");

#[cfg(all(
    any(target_os = "uefi", feature = "host-check"),
    feature = "snp-qemu",
    not(feature = "hardware")
))]
pub mod snp_qemu_boot {
    use core::ffi::c_void;
    use core::fmt::{self, Write};
    #[cfg(target_os = "uefi")]
    use core::panic::PanicInfo;
    use core::ptr::{self, null, null_mut};
    use core::slice;

    use core::net::{Ipv4Addr as CoreIpv4, SocketAddrV4};

    use leviathan_efi::dsp_engine::BareMetalDspEngine;
    use leviathan_efi::hda::{
        HdaController, HdaDmaLayout, HDA_DMA_PAGES, PCI_CLASS_MULTIMEDIA, PCI_SUBCLASS_HDA,
    };
    use leviathan_efi::router::{
        MediaRouter, RouterConfig, DEFAULT_BYTEBUS_PORT, DEFAULT_RELAY_PORT,
    };
    use rnet_efi::alloc_arena::StaticArenaAllocator;
    use rnet_efi::dma::PAGE_SIZE;
    use rnet_efi::serial::Com1Serial;
    use rnet_efi::uefi_ffi::{
        EfiGuid, EfiHandle, EfiStatus, EfiSystemTable, EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_DATA,
        EFI_SUCCESS,
    };
    use rnet_eth::{
        EthInterface, InterfaceConfig, Ipv4Addr as EthIpv4, MacAddr, RxOutcome, TxOutcome,
    };

    #[cfg_attr(target_os = "uefi", global_allocator)]
    static QEMU_HEAP: StaticArenaAllocator = StaticArenaAllocator::uninitialized();

    const HEAP_PAGES: usize = 8192; // 32 MiB for rnet-core + in-place SynthRack + Pattern
    const VM_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const VM_IP: [u8; 4] = [192, 168, 77, 2];
    const PEER_IP: [u8; 4] = [192, 168, 77, 1];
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

    #[repr(C)]
    struct EfiSimpleFs {
        revision: u64,
        open_volume: unsafe extern "win64" fn(*mut Self, *mut *mut EfiFile) -> EfiStatus,
    }

    #[repr(C)]
    struct EfiFile {
        revision: u64,
        open:
            unsafe extern "win64" fn(*mut Self, *mut *mut Self, *const u16, u64, u64) -> EfiStatus,
        close: unsafe extern "win64" fn(*mut Self) -> EfiStatus,
        delete: usize,
        read: unsafe extern "win64" fn(*mut Self, *mut usize, *mut u8) -> EfiStatus,
        write: unsafe extern "win64" fn(*mut Self, *mut usize, *const u8) -> EfiStatus,
        info: [usize; 4],
        flush: unsafe extern "win64" fn(*mut Self) -> EfiStatus,
    }

    #[repr(C)]
    struct EfiPciIo {
        pre: [usize; 6],
        pci_read: unsafe extern "win64" fn(*mut Self, u32, u32, usize, *mut u32) -> EfiStatus,
        pci_write: unsafe extern "win64" fn(*mut Self, u32, u32, usize, *const u32) -> EfiStatus,
        rest: [usize; 6],
        get_location: unsafe extern "win64" fn(
            *mut Self,
            *mut usize,
            *mut usize,
            *mut usize,
            *mut usize,
        ) -> EfiStatus,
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

    struct Sink {
        usb_file: *mut EfiFile,
    }

    impl Sink {
        fn log(&mut self, args: fmt::Arguments<'_>) {
            let mut line = LineBuf {
                buf: [0u8; 512],
                len: 0,
            };
            let _ = write!(line, "{}\r\n", args);
            let mut com1 = Com1Serial;
            let _ = com1.write_str(core::str::from_utf8(&line.buf[..line.len]).unwrap_or(""));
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
        Com1Serial::init();
        #[cfg(all(target_arch = "x86_64", target_os = "uefi"))]
        // SAFETY: Ring-0 x86_64 UEFI execution.
        unsafe {
            leviathan_efi::fpu::init_bare_metal_fpu_ring0();
        }

        // SAFETY: Valid UEFI SystemTable & BootServices pointers on entry.
        let bs = unsafe { &*(*system_table).boot_services };
        let rt = unsafe { (*system_table).runtime_services as *mut EfiRuntimeServices };
        let _ = unsafe { (bs.set_watchdog_timer)(0, 0, 0, null()) };

        // Optional RNET.TAG-gated persistent log (`LEV0001.TXT`) on boot FAT32 volume.
        // SAFETY: Valid BootServices + image_handle.
        let (usb_file, continuous_soak) = unsafe { try_open_usb_log(bs, image_handle) };
        let mut sink = Sink { usb_file };
        sink.log(format_args!(
            "[LEV-EFI] BEGIN Leviathan UEFI Media Router (QEMU SNP + Intel HDA 48kHz)"
        ));

        let mut heap_phys = 0u64;
        let mut hda_dma_phys = 0u64;
        let mut snp_tx_phys = 0u64;
        // SAFETY: Allocating dedicated physical pages via UEFI BootServices.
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
                    HDA_DMA_PAGES,
                    &mut hda_dma_phys,
                ) != EFI_SUCCESS
                || (bs.allocate_pages)(EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_DATA, 1, &mut snp_tx_phys)
                    != EFI_SUCCESS
            {
                sink.log(format_args!("[LEV-EFI] FAIL AllocatePages"));
                return 2;
            }
            QEMU_HEAP.init(heap_phys as usize, HEAP_PAGES * PAGE_SIZE);
        }

        // Discover PCI Intel HDA (`0403`) + virtio-net (`1af4:1000|1041`) via UEFI PCI I/O.
        // SAFETY: BootServices active.
        let (hda_bar0, virtio_handle) = match unsafe { discover_qemu_pci_devices(bs, &mut sink) } {
            Some(pair) => pair,
            None => {
                sink.log(format_args!(
                    "[LEV-EFI] FAIL missing virtio-net-pci or intel-hda 0403"
                ));
                return 3;
            }
        };

        let hda_dma = match HdaDmaLayout::new_identity(hda_dma_phys) {
            Some(d) => d,
            None => return 4,
        };
        // SAFETY: `hda_bar0` enabled with Memory + BusMaster; `hda_dma` owns 3 pages.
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
        sink.log(format_args!(
            "[LEV-EFI] HDA READY bar0={:#x} cad={} dacs={} pins={} rate=48000 quantum=64",
            hda_bar0,
            hda.codec_cad(),
            hda.dac_count(),
            hda.pin_count()
        ));

        // Open UEFI SimpleNetworkProtocol exclusively on virtio-net-pci.
        // SAFETY: Valid BootServices + virtio_handle.
        let (snp_handle, snp_ptr) =
            match unsafe { acquire_exclusive_snp(bs, image_handle, virtio_handle) } {
                Some(p) => p,
                None => {
                    sink.log(format_args!("[LEV-EFI] FAIL SNP exclusive open"));
                    return 6;
                }
            };

        // Initialize in-place `BareMetalDspEngine` (`SongPlayer` + `SynthRack`) and `MediaRouter`.
        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let peer_sock = SocketAddrV4::new(
            CoreIpv4::new(PEER_IP[0], PEER_IP[1], PEER_IP[2], PEER_IP[3]),
            DEFAULT_RELAY_PORT,
        );
        let mut router = match MediaRouter::new(RouterConfig {
            local_ip: CoreIpv4::new(VM_IP[0], VM_IP[1], VM_IP[2], VM_IP[3]),
            bytebus_port: DEFAULT_BYTEBUS_PORT,
            primary_peer: peer_sock,
            tx_stream: 1,
            rx_stream: 3,
            receive_selected: true,
            session_entropy: 0x51e7_1a74_a401,
            prf_secret: [0x42; 16],
        }) {
            Some(r) => r,
            None => return 7,
        };
        let mut eth = match EthInterface::<8>::new(InterfaceConfig {
            local_mac: MacAddr(VM_MAC),
            local_ip: EthIpv4(VM_IP),
            netmask: EthIpv4([255, 255, 255, 0]),
            gateway: None,
            rx_policy: Default::default(),
            arp: Default::default(),
        }) {
            Ok(e) => e,
            Err(_) => return 8,
        };

        sink.log(format_args!(
            "[LEV-EFI] NET READY 192.168.77.2:{} -> peer 192.168.77.1:{} session={}",
            DEFAULT_BYTEBUS_PORT,
            DEFAULT_RELAY_PORT,
            router.endpoint().session()
        ));

        let mut rx_frame = [0u8; 2048];
        let mut tx_frame = [0u8; 1514];
        let mut logged_rx_word = false;

        loop {
            let now_us = hda.poll_clock_us();
            let now_ms = now_us / 1_000;

            // 1. Poll HDA LPIB and synthesize 64-frame blocks into cyclic BDL ring.
            let remote_word = router.synthesis_remote_word(now_us);
            let mut dur_ring = [0u64; 16];
            let mut dur_n = 0usize;
            let _ = hda.poll_and_fill(
                8,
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

            // 2. Drain inbound Ethernet frames from UEFI SNP.
            for _ in 0..16 {
                let mut sz = rx_frame.len();
                // SAFETY: Valid SNP protocol and stack buffer.
                let st = unsafe {
                    ((*snp_ptr).receive)(
                        snp_ptr,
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
                        match eth.rx_frame(raw, now_ms, &mut tx_frame) {
                            Ok(RxOutcome::ArpHandled { tx_reply_len, .. }) if tx_reply_len > 0 => {
                                // SAFETY: Valid SNP + dedicated TX page.
                                let _ = unsafe {
                                    snp_transmit(
                                        snp_ptr,
                                        bs,
                                        snp_tx_phys,
                                        &tx_frame[..tx_reply_len],
                                    )
                                };
                            }
                            Ok(RxOutcome::Ipv4Packet { payload, .. }) => {
                                router.receive_ipv4(now_us, payload);
                            }
                            _ => {}
                        }
                    }
                } else {
                    break;
                }
            }

            // 3. Step ByteBus LAN + Studio relay + BBC1 health and transmit outbound Ethernet frames.
            let timing = dsp.audio_timing(hda.xruns());
            router.step(
                dsp.local_word(),
                dsp.bus_publications(),
                timing,
                now_us,
                |ipv4_pkt| {
                    if let Ok(TxOutcome::FrameReady(len)) =
                        eth.tx_ipv4(ipv4_pkt, now_ms, &mut tx_frame)
                    {
                        // SAFETY: Valid SNP + dedicated TX page.
                        let _ = unsafe { snp_transmit(snp_ptr, bs, snp_tx_phys, &tx_frame[..len]) };
                    }
                },
            );

            if !logged_rx_word {
                if let Some(w) = router.synthesis_remote_word(now_us) {
                    sink.log(format_args!("[LEV-EFI] BBL1 RX word={:#04x}", w));
                    logged_rx_word = true;
                }
            }

            let m = router.metrics();
            let finished_lab = !continuous_soak
                && m.bbl1_tx >= 2
                && m.bbl1_rx_accepted >= 1
                && m.bbc1_tx >= 1
                && dsp.rendered_frames() >= 12_000
                && dsp.non_silent_frames() > 0;

            if finished_lab || (!continuous_soak && now_us >= 12_000_000) {
                sink.log(format_args!(
                    "[LEV-EFI] SUMMARY frames={} non_silent={} peak={} xruns={} misses={} bbl1_tx={} bbl1_rx={} bbc1_tx={} status={}",
                    dsp.rendered_frames(),
                    dsp.non_silent_frames(),
                    dsp.peak_abs_pcm(),
                    hda.xruns(),
                    timing.deadline_misses.unwrap_or_default(),
                    m.bbl1_tx,
                    m.bbl1_rx_accepted,
                    m.bbc1_tx,
                    if finished_lab { "IO_OK" } else { "TIMEOUT" }
                ));
                break;
            }
            // SAFETY: Short 250 us UEFI yield (~5x faster than 1.333 ms 64-sample quantum).
            unsafe {
                let _ = (bs.stall)(250);
            }
        }

        // Cleanly release SNP, close USB file, and power off QEMU VM so host WAV sink flushes header!
        // SAFETY: Valid SNP, file, and RuntimeServices pointers.
        unsafe {
            let _ = ((*snp_ptr).shutdown)(snp_ptr);
            let _ = ((*snp_ptr).stop)(snp_ptr);
            let close_fn: unsafe extern "win64" fn(
                EfiHandle,
                *const EfiGuid,
                EfiHandle,
                EfiHandle,
            ) -> EfiStatus = core::mem::transmute(bs.close_protocol);
            let _ = close_fn(snp_handle, &GUID_SNP, image_handle, null_mut());
            if !sink.usb_file.is_null() {
                let _ = ((*sink.usb_file).flush)(sink.usb_file);
                let _ = ((*sink.usb_file).close)(sink.usb_file);
            }
            if !rt.is_null() {
                ((*rt).reset_system)(2, EFI_SUCCESS, 0, null()); // 2 = EfiResetShutdown
            }
        }
        EFI_SUCCESS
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
        // SAFETY: `tx_page_phys` is a dedicated 4 KiB page allocated for SNP TX.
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
    ) -> Option<(u64, EfiHandle)> {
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
        // SAFETY: LocateHandleBuffer ByProtocol(2) for EFI_PCI_IO_PROTOCOL.
        if unsafe { locate_buf_fn(2, &GUID_PCI_IO, null_mut(), &mut count, &mut list) }
            != EFI_SUCCESS
            || list.is_null()
        {
            return None;
        }
        let handles = unsafe { slice::from_raw_parts(list, count.min(4096)) };
        let mut hda_bar0 = None;
        let mut virtio_nic = None;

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
            // Width 2 = EfiPciIoWidthUint32
            if unsafe { ((*pci).pci_read)(pci, 2, 0x00, 1, &mut id_dw) } != EFI_SUCCESS
                || unsafe { ((*pci).pci_read)(pci, 2, 0x08, 1, &mut class_dw) } != EFI_SUCCESS
            {
                continue;
            }
            if matches!(id_dw, 0x1000_1af4 | 0x1041_1af4) && virtio_nic.is_none() {
                let _ = unsafe { connect_fn(h, null_mut(), null_mut(), 0) };
                virtio_nic = Some(h);
            }
            let base_cls = (class_dw >> 24) as u8;
            let sub_cls = ((class_dw >> 16) & 0xff) as u8;
            if base_cls == PCI_CLASS_MULTIMEDIA && sub_cls == PCI_SUBCLASS_HDA && hda_bar0.is_none()
            {
                let mut bar0_lo = 0u32;
                let mut bar0_hi = 0u32;
                let _ = unsafe { ((*pci).pci_read)(pci, 2, 0x10, 1, &mut bar0_lo) };
                if ((bar0_lo >> 1) & 0x3) == 0x2 {
                    let _ = unsafe { ((*pci).pci_read)(pci, 2, 0x14, 1, &mut bar0_hi) };
                }
                let bar = ((bar0_hi as u64) << 32) | ((bar0_lo & 0xffff_fff0) as u64);
                if bar != 0 {
                    // Enable PCI Command Memory Space (bit 1), Bus Master (bit 2), Int Disable (bit 10).
                    let mut cmd_sts = 0u32;
                    let _ = unsafe { ((*pci).pci_read)(pci, 2, 0x04, 1, &mut cmd_sts) };
                    cmd_sts |= (1 << 1) | (1 << 2) | (1 << 10);
                    let _ = unsafe { ((*pci).pci_write)(pci, 2, 0x04, 1, &cmd_sts) };
                    sink.log(format_args!(
                        "[LEV-EFI] PCI 0403 HDA id={:#010x} bar0={:#x}",
                        id_dw, bar
                    ));
                    hda_bar0 = Some(bar);
                }
            }
        }
        unsafe {
            let _ = free_pool_fn(list.cast());
        }
        match (hda_bar0, virtio_nic) {
            (Some(b), Some(n)) => Some((b, n)),
            _ => None,
        }
    }

    unsafe fn acquire_exclusive_snp(
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        image: EfiHandle,
        preferred_pci: EfiHandle,
    ) -> Option<(EfiHandle, *mut SnpProtocol)> {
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
            return None;
        }
        let handles = unsafe { slice::from_raw_parts(list, count.min(256)) };
        let chosen = handles
            .iter()
            .copied()
            .find(|&h| h == preferred_pci)
            .unwrap_or(handles[0]);
        unsafe {
            let _ = free_pool_fn(list.cast());
        }

        let mut iface = null_mut();
        // 0x20 = EFI_OPEN_PROTOCOL_EXCLUSIVE
        if unsafe { open_fn(chosen, &GUID_SNP, &mut iface, image, null_mut(), 0x20) } != EFI_SUCCESS
            || iface.is_null()
        {
            return None;
        }
        let snp = iface.cast::<SnpProtocol>();
        unsafe {
            let mode = (*snp).mode;
            if mode.is_null() {
                return None;
            }
            if (*mode).state == 0 && ((*snp).start)(snp) != EFI_SUCCESS {
                return None;
            }
            if (*mode).state == 1 && ((*snp).initialize)(snp, 0, 0) != EFI_SUCCESS {
                return None;
            }
            let _ = ((*snp).receive_filters)(snp, 5, 0, 0, 0, null_mut());
        }
        Some((chosen, snp))
    }

    unsafe fn try_open_usb_log(
        bs: &rnet_efi::uefi_ffi::EfiBootServices,
        image_handle: EfiHandle,
    ) -> (*mut EfiFile, bool) {
        let handle_proto_fn: unsafe extern "win64" fn(
            EfiHandle,
            *const EfiGuid,
            *mut *mut c_void,
        ) -> EfiStatus = unsafe { core::mem::transmute(bs.handle_protocol) };

        let mut img_ptr = null_mut();
        if unsafe { handle_proto_fn(image_handle, &GUID_LOADED_IMAGE, &mut img_ptr) } != EFI_SUCCESS
            || img_ptr.is_null()
        {
            return (null_mut(), false);
        }
        let dev = unsafe { (*img_ptr.cast::<EfiLoadedImage>()).device_handle };
        let mut fs_ptr = null_mut();
        if unsafe { handle_proto_fn(dev, &GUID_SIMPLE_FS, &mut fs_ptr) } != EFI_SUCCESS
            || fs_ptr.is_null()
        {
            return (null_mut(), false);
        }
        let fs = fs_ptr.cast::<EfiSimpleFs>();
        let mut root: *mut EfiFile = null_mut();
        if unsafe { ((*fs).open_volume)(fs, &mut root) } != EFI_SUCCESS || root.is_null() {
            return (null_mut(), false);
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
        let mut tag_file: *mut EfiFile = null_mut();
        if unsafe { ((*root).open)(root, &mut tag_file, tag_name.as_ptr(), 1, 0) } != EFI_SUCCESS
            || tag_file.is_null()
        {
            unsafe {
                let _ = ((*root).close)(root);
            }
            return (null_mut(), false);
        }
        let mut tag_buf = [0u8; 32];
        let mut tag_len = tag_buf.len();
        let ok_read = unsafe { ((*tag_file).read)(tag_file, &mut tag_len, tag_buf.as_mut_ptr()) }
            == EFI_SUCCESS;
        unsafe {
            let _ = ((*tag_file).close)(tag_file);
        }
        let tag_slice = if ok_read { &tag_buf[..tag_len] } else { &[] };
        let is_diag = tag_slice == b"ARRNET-DIAG-1";
        let is_live = tag_slice == b"LEVIATHAN-LIVE-1";
        if !is_diag && !is_live {
            unsafe {
                let _ = ((*root).close)(root);
            }
            return (null_mut(), false);
        }

        let log_name = [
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
        let mut out_file: *mut EfiFile = null_mut();
        let create_rw = 0x8000_0000_0000_0003u64;
        if unsafe { ((*root).open)(root, &mut out_file, log_name.as_ptr(), create_rw, 0) }
            != EFI_SUCCESS
        {
            out_file = null_mut();
        }
        unsafe {
            let _ = ((*root).close)(root);
        }
        (out_file, is_live)
    }
}

#[cfg(all(any(target_os = "uefi", feature = "host-check"), feature = "hardware"))]
pub mod hardware_boot {
    use core::fmt::Write;
    #[cfg(target_os = "uefi")]
    use core::panic::PanicInfo;
    use core::ptr::{null, read_volatile};
    use core::slice;

    use core::net::{Ipv4Addr as CoreIpv4, SocketAddrV4};

    use leviathan_efi::dsp_engine::BareMetalDspEngine;
    use leviathan_efi::hda::{scan_ecam_for_hda, HdaController, HdaDmaLayout, HDA_DMA_PAGES};
    use leviathan_efi::iommu_multi::{DualAmdViTableStorage, DualVtDTableStorage};
    use leviathan_efi::router::{
        MediaRouter, RouterConfig, DEFAULT_BYTEBUS_PORT, DEFAULT_RELAY_PORT,
    };
    use rnet_efi::acpi::{
        parse_dmar_for_bdf, parse_ivrs_for_bdf, parse_mcfg_for_segment, parse_rsdp_xsdt_addr,
        parse_xsdt_entries, McfgRegion,
    };
    use rnet_efi::alloc_arena::StaticArenaAllocator;
    use rnet_efi::clock::{sample_hw_entropy_u64, TscClock};
    use rnet_efi::core_bridge::BareMetalRng;
    use rnet_efi::dma::{BounceArenaLayout, ARENA_ALLOC_PAGES, PAGE_SIZE};
    use rnet_efi::gop_hud::{DualConsole, GopStatusHud};
    use rnet_efi::iommu::{ActiveIommu, AmdViController, VtDController};
    use rnet_efi::nic::ActiveNicPmd;
    use rnet_efi::pci::scan_ecam_for_nic;
    use rnet_efi::pmd::NicDriver;
    use rnet_efi::serial::Com1Serial;
    use rnet_efi::uefi_ffi::{
        discover_gop_framebuffer, find_acpi2_rsdp_phys, EfiHandle, EfiStatus, EfiSystemTable,
        EFI_ALLOCATE_ANY_PAGES, EFI_LOADER_DATA, EFI_SUCCESS,
    };
    use rnet_eth::{EthInterface, InterfaceConfig, Ipv4Addr as EthIpv4, RxOutcome, TxOutcome};

    #[cfg_attr(target_os = "uefi", global_allocator)]
    static HW_HEAP: StaticArenaAllocator = StaticArenaAllocator::uninitialized();

    const HEAP_PAGES: usize = 8192; // 32 MiB unmapped-from-IOMMU heap
    const AMDVI_DEV_PAGES: usize = 512;
    const LOCAL_IP: [u8; 4] = [192, 168, 77, 2];
    const PEER_IP: [u8; 4] = [192, 168, 77, 1];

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
        let mut nic_arena_phys = 0u64;
        let mut hda_dma_phys = 0u64;
        let mut iommu_tbl_phys = 0u64;
        let iommu_bytes = core::mem::size_of::<DualAmdViTableStorage<AMDVI_DEV_PAGES>>()
            .max(core::mem::size_of::<DualVtDTableStorage>());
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
                    &mut nic_arena_phys,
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

        // Discover NIC + Intel HDA and lock down Bus Master on BOTH before IOMMU activation!
        let nic_pci = match unsafe { scan_ecam_for_nic(mcfg) } {
            Some(n) => n,
            None => halt_forever(&mut hud_opt, "no I225/I226 or RTL8125/8126 NIC found"),
        };
        let hda_pci = match unsafe { scan_ecam_for_hda(mcfg) } {
            Some(h) => h,
            None => halt_forever(&mut hud_opt, "no PCIe 0403 Intel HDA controller found"),
        };
        unsafe {
            nic_pci.disable_bus_master_enable_mmio();
            hda_pci.disable_bus_master_enable_mmio();
        }

        let nic_arena = BounceArenaLayout::new(nic_arena_phys).unwrap();
        let hda_dma = HdaDmaLayout::new_iommu(hda_dma_phys).unwrap();

        let active_iommu: ActiveIommu = if let Some(dmar_bytes) = dmar_opt {
            let drhd = match parse_dmar_for_bdf(dmar_bytes, nic_pci.bdf) {
                Ok(d) => d,
                Err(_) => halt_forever(&mut hud_opt, "no VT-d DRHD covers NIC BDF"),
            };
            let vtd = unsafe { VtDController::new(drhd.register_base_phys as usize) };
            let vtd_storage = unsafe { &mut *(iommu_tbl_phys as *mut DualVtDTableStorage) };
            vtd_storage.populate(
                iommu_tbl_phys,
                nic_pci.bdf,
                nic_arena,
                Some((hda_pci.bdf, hda_dma)),
                vtd.prefers_3_level_agaw(),
            );
            let raw_bytes = unsafe {
                slice::from_raw_parts(
                    iommu_tbl_phys as *const u8,
                    core::mem::size_of::<DualVtDTableStorage>(),
                )
            };
            if !vtd.enable_translation(iommu_tbl_phys, raw_bytes, 1_000_000) {
                halt_forever(&mut hud_opt, "VT-d enable_translation timed out");
            }
            ActiveIommu::VtD(vtd)
        } else if let Some(ivrs_bytes) = ivrs_opt {
            let ivhd = match parse_ivrs_for_bdf(ivrs_bytes, nic_pci.bdf) {
                Ok(d) => d,
                Err(_) => halt_forever(&mut hud_opt, "no AMD-Vi IVHD covers NIC segment"),
            };
            let amd_storage =
                unsafe { &mut *(iommu_tbl_phys as *mut DualAmdViTableStorage<AMDVI_DEV_PAGES>) };
            if !amd_storage.populate(
                iommu_tbl_phys,
                nic_pci.bdf,
                nic_arena,
                Some((hda_pci.bdf, hda_dma)),
            ) {
                halt_forever(&mut hud_opt, "AMD-Vi dual-BDF populate failed");
            }
            let cmd_phys = DualAmdViTableStorage::<AMDVI_DEV_PAGES>::cmd_buf_phys(iommu_tbl_phys);
            let evt_phys = DualAmdViTableStorage::<AMDVI_DEV_PAGES>::evt_buf_phys(iommu_tbl_phys);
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
                    core::mem::size_of::<DualAmdViTableStorage<AMDVI_DEV_PAGES>>(),
                )
            };
            if !amdvi
                .enable_translation(nic_pci.bdf, 1, raw_bytes, 1_000_000, || clock.delay_us(10))
            {
                halt_forever(&mut hud_opt, "AMD-Vi COMPLETION_WAIT timed out");
            }
            ActiveIommu::AmdVi(amdvi)
        } else {
            halt_forever(&mut hud_opt, "neither DMAR nor IVRS present in ACPI");
        };

        unsafe {
            nic_pci.enable_bus_master();
            hda_pci.enable_bus_master();
        }

        let mut nic = match unsafe { ActiveNicPmd::init_discovered(nic_pci, nic_arena, 1_000_000) }
        {
            Ok(n) => n,
            Err(_) => halt_forever(&mut hud_opt, "NIC PMD init failed"),
        };
        if nic
            .verify_iommu_negative_control(&active_iommu, nic_pci.bdf.source_id(), 200_000, || {
                clock.delay_us(2)
            })
            .is_err()
        {
            halt_forever(&mut hud_opt, "0xDEAD_0000 IOMMU negative control failed");
        }

        let mut hda = match unsafe {
            HdaController::init(hda_pci.bar0_phys as usize, hda_dma, |us| clock.delay_us(us))
        } {
            Ok(c) => c,
            Err(_) => halt_forever(&mut hud_opt, "PCIe Intel HDA init failed"),
        };

        let mut rng = BareMetalRng::from_boot_entropy(
            [
                sample_hw_entropy_u64().0,
                sample_hw_entropy_u64().0,
                sample_hw_entropy_u64().0,
                sample_hw_entropy_u64().0,
            ],
            nic.mac_addr(),
            clock.cycles_per_ms(),
        );
        let mut prf_secret = [0u8; 16];
        rng.fill_bytes(&mut prf_secret);

        let mut dsp = BareMetalDspEngine::new_boot_demo();
        let peer_sock = SocketAddrV4::new(
            CoreIpv4::new(PEER_IP[0], PEER_IP[1], PEER_IP[2], PEER_IP[3]),
            DEFAULT_RELAY_PORT,
        );
        let mut router = match MediaRouter::new(RouterConfig {
            local_ip: CoreIpv4::new(LOCAL_IP[0], LOCAL_IP[1], LOCAL_IP[2], LOCAL_IP[3]),
            bytebus_port: DEFAULT_BYTEBUS_PORT,
            primary_peer: peer_sock,
            tx_stream: 1,
            rx_stream: 3,
            receive_selected: true,
            session_entropy: rng.next_u64(),
            prf_secret,
        }) {
            Some(r) => r,
            None => halt_forever(&mut hud_opt, "MediaRouter config invalid"),
        };

        let mut eth = match EthInterface::<16>::new(InterfaceConfig {
            local_mac: nic.mac_addr(),
            local_ip: EthIpv4(LOCAL_IP),
            netmask: EthIpv4([255, 255, 255, 0]),
            gateway: Some(EthIpv4(PEER_IP)),
            rx_policy: Default::default(),
            arp: Default::default(),
        }) {
            Ok(e) => e,
            Err(_) => halt_forever(&mut hud_opt, "EthInterface init failed"),
        };

        let _ = writeln!(
            DualConsole {
                hud: hud_opt.as_mut()
            },
            "[leviathan-efi] LIVE {} + HDA cad={} session={}",
            nic.driver_name(),
            hda.codec_cad(),
            router.endpoint().session()
        );

        let mut rx_buf = [0u8; 2048];
        let mut tx_frame = [0u8; 1514];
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

            for _ in 0..16 {
                let n = match nic.poll_rx(&mut rx_buf) {
                    Some(len) => len,
                    None => break,
                };
                if let Some(raw) = rx_buf.get(..n) {
                    match eth.rx_frame(raw, now_ms, &mut tx_frame) {
                        Ok(RxOutcome::ArpHandled { tx_reply_len, .. }) if tx_reply_len > 0 => {
                            let _ = nic.submit_tx(&tx_frame[..tx_reply_len]);
                        }
                        Ok(RxOutcome::Ipv4Packet { payload, .. }) => {
                            router.receive_ipv4(now_us, payload);
                        }
                        _ => {}
                    }
                }
            }

            let timing = dsp.audio_timing(hda.xruns());
            router.step(
                dsp.local_word(),
                dsp.bus_publications(),
                timing,
                now_us,
                |ipv4_pkt| {
                    if let Ok(TxOutcome::FrameReady(len)) =
                        eth.tx_ipv4(ipv4_pkt, now_ms, &mut tx_frame)
                    {
                        let _ = nic.submit_tx(&tx_frame[..len]);
                    }
                },
            );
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
    println!("Build for UEFI with: ./scripts/build_uefi.sh [snp-qemu|hardware]");
}
