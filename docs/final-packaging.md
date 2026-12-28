# Final packaging and runtime verification

The local rehearsal covers the offline x86-64 workstation. Microsoft describes [NX and page-zero expectations in items 16 and 17](https://techcommunity.microsoft.com/blog/hardware-dev-center/updated-microsoft-uefi-signing-requirements/1062916) and [UEFI CAB requirements](https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/file-signing-reqs). Our checks deliberately target the current linker layout.

## Package checks

Follow the [private build steps](../README.md#restricted-workstation-release-candidate). The build checks the unsigned EFI, the ZIP members and both FAT payloads, then compares the decompressed disk with the original. At signing and before VM launch the verifier checks the signed manifest, compares unsigned and signed applications allowing only PE checksum and certificate changes, and checks the signed ZIP and disk against the standalone EFI and expected marker. It verifies the EFI signature and embedded signed inventory separately. The ZIP permits two entries. The FAT check compares the boot file and marker, without auditing unrelated disk sectors.

The PE checker requires an x64 EFI application, 4096-byte section alignment, NX_COMPAT, nonoverlapping bounded sections, an entry point within executable code and the expected permissions on all seven sections. Only .text may execute. Only .data may be writable. The header flag alone cannot prove runtime protection.

The [custody rehearsal](release-custody.md) additionally needs gcab and cabextract. After approvals it creates a flat rehearsal-only.cab containing just the unsigned BOOTX64.EFI with its signed inventory. It checks the member list and compares independently extracted bytes. Keep the CAB digest with review.json. This CAB is unsigned and provisional. Never upload it. Production requires a separate organization signature and verification of the actual submitted and returned artifacts.

## Runtime checks

Use a trusted Secure Boot OVMF pair with the optional [UEFI memory attribute protocol](https://uefi.org/specs/UEFI/2.10/37_Secure_Technologies.html#memory-protection), NX and null-page protection enabled. Set OVMF_DIR to the directory with OVMF_CODE_4M.secboot.fd and OVMF_VARS_4M.fd, or the matching OVMF_CODE.secboot.fd and OVMF_VARS.fd. Use a blank variables template. Preserve the printed firmware digests and VM evidence directory.

```sh
python3 scripts/test_workstation_package.py
WS_REQUIRE_MEMORY=1 bash scripts/test_secure_boot.sh workstation-release
```

The application samples the entry point, a writable static, a live stack variable and the full 32 MiB heap allocation at startup. It queries page zero without reading it. It uses only GetMemoryAttributes. It never changes permissions or executes code from stack, heap, score or recording data. The workstation has no external loader or JIT. Adding one requires a new review.

The strict signed-boot check requires readable, executable, read-only code, writable non-executable data, stack and heap, and read protection at address zero. The QEMU monitor must separately report CR0.WP, EFER.NXE and a first virtual mapping at 4096. These are startup samples and a VM snapshot. They cannot establish every mapping throughout execution. The ordinary compatibility run reports incomplete evidence on older firmware and continues the functional tests. Never count that as a memory protection pass.

Repeat the checks on the final Microsoft return with an independently verified signature chain and appropriate firmware trust. Capture physical boot logs and firmware versions on supported hardware. Record any unsupported attribute queries as unknown. The private VM certificate does not establish factory trust.
