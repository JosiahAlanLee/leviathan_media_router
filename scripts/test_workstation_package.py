# SPDX-License-Identifier: BSD-3-Clause
"""Exercise the release checks on temporary copies of the locally signed build."""
from pathlib import Path
import struct
import tempfile
import unittest
import zipfile

import workstation_package as pkg
from workstation_provenance import OUT


class Packaging(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        bundle = OUT / "private-workstation-release"
        cls.before = (bundle / "unsigned.efi").read_bytes()
        cls.after = (bundle / "BOOTX64.EFI").read_bytes()
        cls.opt = struct.unpack_from("<I", cls.before, 60)[0] + 24

    def test_pe(self):
        pkg.check_pair(self.before, self.after)
        o = self.opt
        for pos, fmt, value, reason in (
            (o+70, "H", 0, "NX_COMPAT"),
            (o+32, "I", 512, "alignment"),
            (o+68, "H", 3, "application"),
            (o+16, "I", 0, "Entry point"),
            (o+240+36, "I", 0xe0000020, "R/W/X"),
            (o+240+40+12, "I", 4096, "RVA"),
            (o+240+20, "I", 0, "file range"),
            (o+148, "I", 8, "certificate table"),
        ):
            with self.subTest(reason=reason):
                test = bytearray(self.before)
                struct.pack_into("<" + fmt, test, pos, value)
                with self.assertRaisesRegex(SystemExit, reason):
                    pkg.inspect_pe(bytes(test), False)

    def test_signing_difference(self):
        with self.assertRaisesRegex(SystemExit, "signing state"):
            pkg.inspect_pe(self.after, False)
        test = bytearray(self.after)
        test[struct.unpack_from("<I", test, self.opt+240+20)[0]] ^= 1
        with self.assertRaisesRegex(SystemExit, "differs"):
            pkg.check_pair(self.before, test)

    def test_archive(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            archive = base / "test.zip"
            with zipfile.ZipFile(archive, "w") as z:
                z.writestr(pkg.BOOT, self.before)
                z.writestr("RNET.TAG", pkg.TAG)
            with self.assertRaisesRegex(SystemExit, "ZIP payload"):
                pkg.check_usb(self.after, archive, None)
            with zipfile.ZipFile(archive, "a") as z:
                z.writestr("other", b"")
            with self.assertRaisesRegex(SystemExit, "ZIP contents"):
                pkg.check_usb(self.before, archive, None)

    def test_runtime(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "boot"
            monitor = Path(tmp) / "monitor"
            good = "MEM code_rx=true data_nx=true heap_nx=true stack_nx=true zero_rp=true"
            cpu = "CR0=80010033\nEFER=0000000000000d00\n0000000000001000-0000000000100000 000ff000 -rw\n"
            log.write_text(good)
            monitor.write_text(cpu)
            self.assertTrue(pkg.runtime(log, monitor, True))
            for evidence, regs in (("MEM attributes unavailable", cpu),
                                   (good.replace("stack_nx=true", "stack_nx=false"), cpu),
                                   (good, cpu.replace("1000-", "0000-")),
                                   (good, cpu.replace("0d00", "0500")),
                                   (good, cpu.replace("80010033", "80000033")),
                                   (good, "")):
                log.write_text(evidence)
                monitor.write_text(regs)
                with self.assertRaisesRegex(SystemExit, "Incomplete"):
                    pkg.runtime(log, monitor, True)


if __name__ == "__main__":
    unittest.main()
