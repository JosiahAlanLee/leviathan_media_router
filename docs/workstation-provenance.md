# Workstation build evidence

Follow the [workstation build steps](../README.md#restricted-workstation-release-candidate). Use Python 3.11+ and a Rust installation with library sources and license texts. Build from a trusted local workspace with no concurrent builds. The scripts use the private development certificate only.

## Inputs

[scripts/workstation_pins.json](../scripts/workstation_pins.json) pins the sibling Git revisions that Cargo.lock cannot identify. Review changes to both the pins and the local package allowlist before upgrading. The build checks the package names and manifest directories reported by Cargo, uses a fresh target directory and compares the input snapshot before and after compilation.

Set `WS_REQUIRE_CLEAN=1` on the build command for a clean-source rehearsal. It rejects staged, unstaged and nonignored untracked changes in any of the three repositories. Development mode permits changes and records dirty flags. The digest alone cannot recover edits. Archive modified sources separately or repeat from clean commits for release evidence.

The signed SPDX document includes the SHA-256 of `workstation.inputs.json`. This record covers Git commits and tree IDs, working files, Cargo.lock, verbose Rust and Cargo versions, Cargo arguments, RUSTFLAGS with the home directory normalized, bootstrap mode, the generated SSE2 target and Rust library sources. Each tree digest hashes sorted relative paths followed by a zero byte and the binary SHA-256 of each file. Git inputs include tracked and nonignored untracked files. The Rust digest covers the installed library tree including core, alloc and compiler-builtins.

This assumes trusted host tools, environment, Git configuration and ignored files. It does not isolate the build host or prove reproducibility. Inventory timestamps, namespaces and signatures vary across builds.

## Verify and archive

Use a trusted local copy of the public certificate. Keep the private key outside the evidence directory.

```sh
out=target/uefi/private-workstation-release
cert="${XDG_DATA_HOME:-$HOME/.local/share}/leviathan-efi/dev-signing/db.pem"
python3 scripts/workstation_provenance.py verify "$out" "$cert"
python3 scripts/test_workstation_provenance.py
```

Archive SHA256SUMS, SHA256SUMS.p7s and the nine files named in SHA256SUMS together before rebuilding. Verification checks the detached CMS signature against the supplied certificate and recomputes a fixed list of hashes. It checks the signed EFI and matches its embedded SPDX and signature to the archived copies. The signed inventory binds the input record, which in turn binds the notices. The Secure Boot suite verifies the bundle before launching QEMU. Preserve the VM logs separately.

## Review scope

The six local packages declare BSD-3-Clause or MIT OR Apache-2.0. The inventory includes the Rust runtime crates and the compiler-builtins license expression. Keep `workstation.notices.txt` alongside distributed test artifacts. It collects the project and dependency notices, including the separate Devin Acker uPD933 attribution, Rust licenses and LLVM exception. The USB ZIP itself contains the boot file and volume marker only.

Before public release, review the final source revisions and Rust toolchain against current advisories, confirm all third-party notices and distribution terms, and archive the decisions. Package declarations and collected texts alone cannot establish clearance. Organization identity, eligibility, independent assessment and production signing remain separate.

For an isolated clean build with external inventory approval, see the [release custody and incident runbook](release-custody.md).
