#![cfg_attr(target_os = "uefi", no_std)]
#![cfg_attr(target_os = "uefi", no_main)]

#[cfg(target_os = "uefi")]
mod firmware;

// Also accept seller-provided PCI IDs without booting any device.
#[cfg(not(target_os = "uefi"))]
fn main() {
    use leviathan_efi::hda::laptop_audio_supported;
    use rnet_efi::pci::classify_nic;
    let mut ids = std::env::args().skip(1).peekable();
    if ids.peek().is_none() {
        eprintln!("Usage: fitcheck VVVV:DDDD [VVVV:DDDD ...]");
        std::process::exit(2)
    }
    for arg in ids {
        let parse = |s: &str| {
            if s.len() == 4 && s.bytes().all(|x| x.is_ascii_hexdigit()) {
                u16::from_str_radix(s, 16).ok()
            } else {
                None
            }
        };
        let Some((v, d)) = arg
            .split_once(':')
            .and_then(|(v, d)| parse(v).zip(parse(d)))
        else {
            eprintln!("Expected a PCI ID such as 8086:51c8");
            std::process::exit(2)
        };
        let msg = if laptop_audio_supported(v, d, 4, 1) {
            "workstation audio ID match if class 0401 or 0403"
        } else if laptop_audio_supported(v, d, 4, 3) {
            "workstation audio ID match if class 0403"
        } else if classify_nic(v, d).is_some() {
            "arr_net NIC ID match if class 0200"
        } else {
            "no workstation audio or native arr_net NIC ID match"
        };
        println!("{v:04x}:{d:04x}  {msg}");
    }
    println!("ID screening only. Verify the device class, firmware and real operation.");
}
