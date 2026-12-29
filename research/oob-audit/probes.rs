use oob_dma::*;
use oob_hal_spt::*;
use oob_serial_mux::*;
use oob_watchdog::*;

const NIC: PciBdf = PciBdf::new(0, 2, 0, 0);
const TX: DmaDirection = DmaDirection::HostToDevice;
type Arena = ReclaimingDmaArena<2>;

#[derive(Default)]
struct Model {
    live: Vec<(PciBdf, u64, u64, usize, DmaDirection)>,
    fail_after_first_page: bool,
    fail_unmap: bool,
}
impl IommuMapper for Model {
    fn map_pages(
        &mut self,
        b: PciBdf,
        i: u64,
        p: u64,
        n: usize,
        d: DmaDirection,
    ) -> Result<(), DmaError> {
        if self.fail_after_first_page {
            self.live.push((b, i, p, 1, d));
            return Err(DmaError::OutOfArenaSpace);
        }
        self.live.push((b, i, p, n, d));
        Ok(())
    }
    fn unmap_pages(&mut self, b: PciBdf, i: u64, n: usize) -> Result<(), DmaError> {
        if self.fail_unmap {
            return Err(DmaError::BdfMismatch);
        }
        // Idempotent success for an absent mapping in this domain.
        self.live.retain(|r| (r.0, r.1, r.3) != (b, i, n));
        Ok(())
    }
}
#[test]
fn control_failed_unmap_pins_pages_and_reuse_rejects_old_handle() {
    let mut a = Arena::new(4096, 8192);
    let mut m = Model::default();
    let h = a.alloc_for_device(&mut m, NIC, 4097, TX).unwrap();
    assert_eq!(m.live, [(NIC, 8192, 4096, 2, TX)]);
    m.fail_unmap = true;
    assert!(a.reclaim(&mut m, h).is_err());
    assert_eq!(a.active_page_count(), 2);
    assert!(a.alloc_for_device(&mut m, NIC, 1, TX).is_err());
    m.fail_unmap = false;
    a.reclaim(&mut m, h).unwrap();
    a.alloc_for_device(&mut m, NIC, 1, TX).unwrap();
    assert_eq!(a.reclaim(&mut m, h), Err(DmaError::StaleOrUnknownHandle));
    assert_eq!(m.live.len(), 1);
}
#[test]
fn foreign_handle_releases_another_arenas_grant() {
    let mut a = Arena::new(4096, 8192);
    let mut b = Arena::new(65536, 32768);
    let mut m = Model::default();
    let h = a.alloc_for_device(&mut m, NIC, 1, TX).unwrap();
    let other = b.alloc_for_device(&mut m, NIC, 8192, TX).unwrap();
    b.reclaim(&mut m, h).unwrap();
    assert_eq!(m.live, [(NIC, h.iova(), h.phys(), 1, TX)]);
    assert_eq!(b.active_page_count(), 0);
    assert!(b.reclaim(&mut m, other).is_err());
}
#[test]
fn different_mapper_can_leave_original_grant_live() {
    let mut a = Arena::new(4096, 8192);
    let mut m = Model::default();
    let h = a.alloc_for_device(&mut m, NIC, 1, TX).unwrap();
    a.reclaim(&mut Model::default(), h).unwrap();
    assert_eq!((a.active_page_count(), m.live.len()), (0, 1));
}
#[test]
fn partial_backend_error_permits_physical_reuse() {
    let mut a = Arena::new(4096, 8192);
    let mut m = Model {
        fail_after_first_page: true,
        ..Model::default()
    };
    assert!(a.alloc_for_device(&mut m, NIC, 8192, TX).is_err());
    m.fail_after_first_page = false;
    let h = a
        .alloc_for_device(&mut m, PciBdf::new(0, 3, 0, 0), 1, TX)
        .unwrap();
    assert_ne!(m.live[0].0, h.bdf());
    assert_eq!(m.live[0].2, h.phys());
}
#[test]
fn accepted_span_extends_past_address_space() {
    let mut a = Arena::new(u64::MAX - 4095, 8192);
    let h = a
        .alloc_for_device(&mut Model::default(), NIC, 8192, TX)
        .unwrap();
    assert!(h.phys().checked_add(h.len() as u64 - 1).is_none());
}
#[test]
fn invalid_requester_aliases_valid_one() {
    assert_eq!(NIC, PciBdf::new(0, 2, 32, 8));
}
#[test]
fn full_serial_queue_still_reports_success() {
    let mut mux = SerialConsoleMux::new();
    assert!(mux.queue_tx(0, &[0; PORT_RING_BYTES]));
    assert!(mux.queue_tx(0, &[1]));
    assert_eq!(mux.tx_to_uart[0].len(), PORT_RING_BYTES);
}
struct Dummy;
impl HardwareWatchdog for Dummy {
    fn arm(&mut self, _: u16) {}
    fn pet(&mut self) {}
    fn force_immediate_reset(&mut self) {
        panic!()
    }
}
#[test]
fn complementary_incomplete_ticks_pet_watchdog() {
    let mut w = WatchdogSupervisor::new(Dummy, 30, 123);
    w.check_in(QUORUM_NIC_POLL);
    w.verify_stack_canary(123);
    assert!(!w.finish_tick());
    w.check_in(QUORUM_WG_TIMERS | QUORUM_XHCI_RING);
    w.verify_stack_canary(123);
    assert!(w.finish_tick());
}
#[test]
fn descriptor_codec_does_not_check_grant_size() {
    let h = Arena::new(4096, 8192)
        .alloc_for_device(&mut Model::default(), NIC, 64, TX)
        .unwrap();
    let tx = encode_e1000e_tx_desc(h.iova(), 4097, None);
    assert!(usize::from(u16::from_le_bytes([tx[8], tx[9]])) > h.len());
    let mut rx = [0; 16];
    rx[12] = E1000_RXD_STAT_DD | E1000_RXD_STAT_EOP;
    rx[8..10].copy_from_slice(&4097u16.to_le_bytes());
    assert_eq!(decode_e1000e_rx_desc(&rx), Some((4097, None)));
}
