#!/usr/bin/env python3
"""TCG only. Ephemeral OVMF state and a read-only FAT image, no passthrough."""
import hashlib, os, re, shutil, subprocess as sp, tempfile, time
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor

prefix = Path(os.environ.get("RNET_VM_PREFIX", "/usr"))
fw = Path(os.environ.get("OVMF_DIR", prefix / "share/OVMF"))
os.environ.setdefault("QEMU_MODULE_DIR",str(prefix / "lib/x86_64-linux-gnu/qemu"))
os.environ["PATH"] = f"{prefix}/bin:" + os.environ["PATH"]
os.environ["LD_LIBRARY_PATH"] = f"{prefix}/lib/x86_64-linux-gnu:" + os.environ.get("LD_LIBRARY_PATH", "")
os.chdir(Path(__file__).resolve().parent)
out = Path("target/checks").resolve()
out.mkdir(exist_ok=True, parents=True)
efi = Path("target/x86_64-unknown-uefi/release/fitcheck.efi").resolve()
def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

cases = {
    "intel": ["intel-hda", "intel-iommu", "e1000e"],
    "amd": ["ich9-intel-hda", "amd-iommu", "e1000"],
    "silent": [],
}

def boot(name):
    with tempfile.TemporaryDirectory() as folder:
        base = Path(folder)
        shutil.copyfile(fw / "OVMF_VARS_4M.fd", base / "vars.fd")
        cmd = ["qemu-system-x86_64", "-L", str(prefix / "share/qemu"),
               "-machine", "q35,accel=tcg", "-m", "256", "-nodefaults", "-no-reboot",
               "-nic", "none", "-display", "none", "-serial", "file:boot.log", "-monitor", "stdio",
               "-drive", f"if=pflash,format=raw,readonly=on,file={fw}/OVMF_CODE_4M.fd",
               "-drive", "if=pflash,format=raw,file=vars.fd",
               "-device", "bochs-display,romfile=", "-device", "qemu-xhci,id=xhci",
               "-drive", f"file={img},format=raw,if=none,id=stick,readonly=on",
               "-device", "usb-storage,bus=xhci.0,drive=stick,bootindex=1",
               "-device", "usb-kbd,bus=xhci.0"]
        for part in cases[name]:
            cmd += ["-device",part+(",romfile=" if part.startswith("e1000") else "")]
        with (out / f"{name}.err").open("w") as err:
            proc = sp.Popen(cmd, cwd=folder, stdin=sp.PIPE, stdout=sp.DEVNULL, stderr=err)
            try:
                for _ in range(240):
                    time.sleep(.1)
                    if proc.poll() is not None:
                        raise RuntimeError((out / f"{name}.err").read_text())
                    text = (base/"boot.log").read_bytes().decode("ascii","replace")
                    if "No files saved." in text:
                        break
                proc.stdin.write(b"screendump screen.ppm\n")
                proc.stdin.flush()
                time.sleep(.6)
                if (base/"screen.ppm").exists():
                    shutil.copyfile(base/"screen.ppm",out/f"{name}.ppm")
                text=re.sub(r"\x1b\[[0-9;?]*[A-Za-z]","",text).replace("\r","")
                text=text[text.find("LEVIATHAN"):] if "LEVIATHAN" in text else text[-900:]
                (out/f"{name}.txt").write_text(text)
                print(name,text,flush=True)
                assert "No files saved." in text, name
                expected = {
                    "intel": ("8086:2668", "DMAR seen", "8086:10d3", "CANDIDATE - verify actual playback"),
                    "amd": ("8086:293e", "IVRS seen", "8086:100e", "NO MATCH - audio allowlist"),
                    "silent": ("Audio         none seen", "DMAR unknown", "IVRS unknown", "NO MATCH - audio allowlist"),
                }
                for marker in (*expected[name], "MCFG seg 0", "1b36:000d", "NO MATCH - Ethernet ID", "RGB/BGR usable", "Secure Boot off"):
                    if marker not in text:
                        raise RuntimeError(f"{name} missing {marker}")
                if "(partial)" in text:
                    raise RuntimeError(f"{name} partial scan")
            finally:
                proc.terminate()
                proc.wait(timeout=5)

with tempfile.TemporaryDirectory() as tmp:
    img=Path(tmp)/"check.img"
    with img.open("wb") as stream:
        stream.truncate(32*1024*1024)
    sp.run(["mformat","-i",img,"::"], check=True)
    sp.run(["mmd","-i",img,"::EFI","::EFI/BOOT"], check=True)
    sp.run(["mcopy","-i",img,efi,"::EFI/BOOT/BOOTX64.EFI"], check=True)
    before=digest(img)
    with ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(boot,cases))
    assert before==digest(img)
    print("Boot media unchanged. EFI SHA256",digest(efi))
