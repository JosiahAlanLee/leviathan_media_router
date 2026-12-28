# SPDX-License-Identifier: BSD-3-Clause
"""Run after private workstation signing. Mutate temporary copies only."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import workstation_provenance as prov
from workstation_inventory import verify


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name)

    def test_checkout(self):
        def git(*args):
            subprocess.run(["git", "-C", self.folder, *args], check=True)
        git("init", "-q")
        source = self.folder / "src"
        source.write_text("first")
        git("add", "src")
        git("-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qm", "fixture")
        clean = prov.checkout(self.folder)
        with self.assertRaisesRegex(SystemExit, "revision"):
            prov.checkout(self.folder, "0" * 40)
        source.write_text("second")
        with patch.dict(os.environ, WS_REQUIRE_CLEAN="1"):
            with self.assertRaisesRegex(SystemExit, "Dirty"):
                prov.checkout(self.folder)
        with patch.dict(os.environ, WS_REQUIRE_CLEAN="0"):
            dirty = prov.checkout(self.folder)
            self.assertNotEqual(clean["workingTreeSha256"], dirty["workingTreeSha256"])
            (self.folder / "other").write_text("third")
            self.assertNotEqual(dirty["workingTreeSha256"],
                                prov.checkout(self.folder)["workingTreeSha256"])

    def test_signed_evidence(self):
        bundle = prov.OUT / "private-workstation-release"
        cert = Path(os.getenv("XDG_DATA_HOME") or Path.home() / ".local/share") / "leviathan-efi/dev-signing/db.pem"
        for name in (*prov.ARTIFACTS, "SHA256SUMS", "SHA256SUMS.p7s"):
            shutil.copyfile(bundle / name, self.folder / name)
        prov.verify_bundle(self.folder, cert)
        for name, reason in ((prov.INPUTS, "build inputs"), (prov.NOTICES, "notices"),
                             (prov.SPDX, "Embedded"), (prov.SPDX + ".p7s", "Embedded")):
            with self.subTest(name=name):
                path = self.folder / name
                original = path.read_bytes()
                path.write_bytes(original + b" ")
                with self.assertRaisesRegex(SystemExit, reason):
                    verify(self.folder / "BOOTX64.EFI", cert, self.folder)
                path.write_bytes(original)
        (self.folder / "leviathan-private-usb.zip").write_bytes(b"wrong archive")
        with self.assertRaisesRegex(SystemExit, "artifact"):
            prov.verify_bundle(self.folder, cert)
        (self.folder / "SHA256SUMS").write_bytes(prov.checksums(self.folder))
        with self.assertRaises(subprocess.CalledProcessError):
            prov.verify_bundle(self.folder, cert)


if __name__ == "__main__":
    unittest.main()
