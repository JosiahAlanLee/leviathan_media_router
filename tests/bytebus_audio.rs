// SPDX-License-Identifier: BSD-3-Clause
use leviathan_core::bytebus_lan::{ClientKind, Endpoint, Frame, Ingest, LEASE_MICROS};
use leviathan_efi::{dsp_engine::BareMetalDspEngine, hda::HDA_QUANTUM_FRAMES};

#[test]
fn remote_state_changes_pcm_without_echoing_into_the_local_register() {
    let mut reference = BareMetalDspEngine::new_boot_demo();
    let mut controlled = BareMetalDspEngine::new_boot_demo();
    let mut peer = Endpoint::new(ClientKind::Leviathan, 1, 3, 99).unwrap();
    let mut changed = false;
    for quantum in 0..750 {
        let now = quantum * 64_000 / 48;
        if quantum == 375 {
            let frame = Frame {
                word: Some(0xa5),
                stream: 3,
                session: 500,
                seq: 1,
                publications: 1,
                micros: now,
            };
            assert_eq!(
                peer.ingest(&frame.encode(), now),
                Ingest::StateAccepted(frame)
            );
        }
        let mut dry = [[0i16; 2]; HDA_QUANTUM_FRAMES];
        let mut wet = dry;
        reference.render_quantum(None, &mut dry, None);
        controlled.render_quantum(peer.remote_word(now), &mut wet, None);
        assert_eq!(reference.local_word(), controlled.local_word());
        if quantum < 375 {
            assert_eq!(dry, wet);
        } else {
            changed |= dry != wet;
        }
    }
    assert!(changed);
    assert_eq!(peer.remote_word(500_000 + LEASE_MICROS), None);
}
