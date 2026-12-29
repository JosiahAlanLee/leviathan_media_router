use fitcheck::*;
use rnet_efi::acpi::PciBdf;
fn dev(vendor: u16, id: u16, class: u8, sub: u8) -> Device {
    Device {
        vendor,
        id,
        class,
        sub,
        interface: 0,
        bdf: PciBdf::new(0, 1, class, 0),
    }
}
fn report(devs: &[Device], t: Tables) -> String {
    let mut s = Scan::default();
    s.screen = Some((1024, 768, true));
    for &d in devs {
        s.add(d)
    }
    let mut out = String::new();
    s.report(&t, &mut out).unwrap();
    assert!(out.lines().all(|l| l.len() < 80));
    out
}
fn acpi(sig: &[u8], n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    v[..4].copy_from_slice(sig);
    v[4..8].copy_from_slice(&(n as u32).to_le_bytes());
    v
}
fn checksum(v: &mut [u8]) {
    v[9] = v.iter().fold(0u8, |a, &b| a.wrapping_sub(b))
}
#[test]
fn allowlist() {
    for (id, sub, yes) in [
        (0x2668, 3, true),
        (0x0f04, 3, true),
        (0x51ca, 1, true),
        (0x51c8, 3, true),
        (0x0f28, 1, false),
        (0x293e, 3, false),
        (0x9d71, 3, false),
    ] {
        let text = report(&[dev(0x8086, id, 4, sub)], Tables::default());
        assert_eq!(text.contains("CANDIDATE - verify actual playback"), yes);
    }
}
#[test]
fn no_false_positive() {
    let a = dev(0x8086, 0x2668, 4, 3);
    let mut s = Scan::default();
    s.add(a);
    s.partial = true;
    let mut o = String::new();
    s.report(&Tables::default(), &mut o).unwrap();
    assert_eq!(o.matches("UNKNOWN - incomplete scan").count(), 2);
    assert!(
        report(&[dev(0x8086, 0x15b7, 2, 0)], Tables::default()).contains("no native driver match")
    );
    assert!(report(&[dev(0x10ec, 0x8125, 2, 0)], Tables::default()).contains("verify ACPI"));
}
#[test]
fn router_evidence() {
    let mut m = acpi(b"MCFG", 60);
    m[47] = 0xe0;
    m[55] = 255;
    checksum(&mut m);
    for amd in [true, false] {
        let mut i = if amd {
            acpi(b"IVRS", 72)
        } else {
            acpi(b"DMAR", 64)
        };
        if amd {
            i[48] = 16;
            i[50] = 24;
        } else {
            i[50] = 16;
            i[52] = 1;
        }
        i[59] = 0xfe;
        checksum(&mut i);
        let ds = [dev(0x1022, 0x15e3, 4, 3), dev(0x10ec, 0x8125, 2, 0)];
        for broken in [false, true] {
            if broken {
                i[9] ^= 1
            }
            let t = Tables {
                mcfg: Some(&m),
                ivrs: amd.then_some(&i),
                dmar: (!amd).then_some(&i),
            };
            let text = report(&ds, t);
            assert_eq!(text.contains("shared unit indicated"), !broken);
            assert!(text.contains("NO MATCH - audio allowlist"));
        }
    }
}
#[test]
fn range_checks() {
    let mut d = [0u8; 48];
    d[0] = 9;
    d[9] = 16;
    d[24] = 1;
    assert!(acpi_range(&d, 48, 4096, 4096));
    for (addr, len) in [(4096, 4097), (0, 10), (8191, 2), (u64::MAX, 10), (4096, 0)] {
        assert!(!acpi_range(&d, 48, addr, len))
    }
    for k in [0, 7, 10, 11] {
        d[0] = k;
        assert!(!acpi_range(&d, 48, 4096, 1))
    }
    assert!(!acpi_range(&d, 0, 1, 1))
}
#[test]
fn audio_display_and_lan_are_independent() {
    let list = [
        dev(0x8086, 0x125c, 2, 0),
        dev(0x10ec, 0x8126, 2, 0),
        dev(0x10de, 0x1234, 4, 3),
    ];
    let t = report(&list, Tables::default());
    assert!(
        t.contains("Ethernet 2")
            && t.contains("CHECK - display audio only")
            && t.contains("NO MATCH - audio allowlist")
    );
    let mut s = Scan::default();
    s.add(dev(0x8086, 0x51c8, 4, 1));
    let mut o = String::new();
    s.report(&Tables::default(), &mut o).unwrap();
    assert!(o.contains("CHECK DISPLAY"));
}
