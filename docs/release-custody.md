# Release custody and signing incident runbook

**Status · rehearsal only.** The inventory still carries provisional development metadata. No production signer, Microsoft account, trust store or submission endpoint is configured. Never submit an output from this rehearsal. The role split below is a project control. Microsoft describes its [UEFI submission requirements](https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/file-signing-reqs) and [UEFI signing policy](https://techcommunity.microsoft.com/blog/hardware-dev-center/updated-microsoft-uefi-signing-requirements/1062916) separately.

## Trust boundaries

- The development identity signs VM builds only. It is an unencrypted local test key. The scripts check its owner, restrictive permissions, file type, link count, certificate subject, expiry and public key match. Keep it off production workers.
- The inventory signer reviews the source and SPDX record. A security reviewer examines the exact binary, package inventory, known issues and test evidence. A separate release owner checks version, audience, hardware support and rollback readiness. Each uses a separate key.
- For production, provision non-exportable keys in an organization-controlled hardware security module or managed signing service. Keep the EV submission identity separate from all three roles. Limit it to the protected packaging job with named operators, MFA, independent approval, short-lived authorization and immutable audit logs. Deny arbitrary signing requests from build jobs. Never provide a PFX, private key, PIN or signing token to these scripts, CI variables or the evidence archive.
- Administrators maintain approved certificate fingerprints and key status outside the workspace. Deliver only the approved leaf certificates through an independently authenticated, read-only channel. Verify their pins before each operation. Remove suspended, expired or revoked identities immediately. Recheck status at the signing service. Rotate with a reviewed trust change, a fresh rehearsal and new approvals. Retain retired public certificates and audit evidence.
- The local verifier checks distinct public keys, certificate signatures on the supplied material and consistency of the review record. It cannot establish independent human control, check online revocation, enforce a protected signer policy or prevent reuse of a complete old evidence set. A trusted operator must check the release register and current trust policy. Do not take a trust directory from the candidate bundle.

## Rehearse an external handoff

Use the [workstation prerequisites](../README.md#restricted-workstation-release-candidate), OpenSSL 3, gcab, cabextract and three clean checkouts at the reviewed revisions. Use a trusted machine without concurrent writers. The review path needs no local signing key. The automated test creates its own disposable keys and exercises both acceptance and denial.

```sh
RUSTC_BOOTSTRAP=1 bash scripts/test_release_custody.sh
```

For a manual rehearsal, set TRUST to an external directory containing exactly one PEM leaf per role in inventory.pem, security.pem and release.pem. Set WORK to a fresh, absent directory under a private parent outside all checkouts. Use absolute paths. Each external approval is a detached binary CMS signature in DER format over the exact file bytes, using SHA-256. Preserve all intermediate evidence. Restart with a fresh WORK after an input or policy change.

1. Run `RUSTC_BOOTSTRAP=1 bash scripts/build_uefi.sh workstation-review request "$TRUST" "$WORK"`. Have the inventory reviewer check the source fingerprints, licenses and notices, then sign workstation.spdx.json externally. Place the result in WORK as workstation.spdx.json.p7s.
2. Run `RUSTC_BOOTSTRAP=1 bash scripts/build_uefi.sh workstation-review assemble "$TRUST" "$WORK"`. This rechecks the inputs, verifies the external signature and builds a fresh unsigned application. Both approvers independently compare review.json with the source commits, certificate fingerprints, evidence and unsigned.efi hash. Sign review.json independently and return security.p7s and release.p7s to WORK.
3. Run `RUSTC_BOOTSTRAP=1 bash scripts/build_uefi.sh workstation-review handoff "$TRUST" "$WORK"`. The only exported file is rehearsal-only/BOOTX64.EFI. Check its SHA-256 against review.json. The embedded inventory remains signed. The [package checks](final-packaging.md) also export an unsigned rehearsal-only.cab beside the directory. No upload, firmware enrollment or publishing action occurs.

## Production release register

Before enabling real submission, confirm eligibility, organization identity, accepted inventory format, audit scope, licenses, advisories and hardware results. Replace provisional metadata through a separately reviewed change. Require an approved immutable build environment and independent verification on a protected worker. A local approval file alone grants no production authority.

Allocate one unique release ID per candidate in an organization-controlled append-only register. Record UTC time and named operator for each transition. Store evidence by SHA-256 in protected storage. Reject reused IDs, stale approvals and unexpected transitions.

| Transition | Evidence to retain |
| --- | --- |
| Candidate | Product version, target boards, source commits and trees, toolchain and flags, notices, signed inventory, unsigned EFI digest and test report |
| Approved | Review digest, reviewer identities, detached approvals, trusted certificate fingerprints, live status checks and approval expiry |
| Submitted | Rechecked EFI digest, flat CAB contents, organization-signed CAB digest, EV certificate fingerprint, signing audit event and Partner Center submission ID |
| Returned | Original returned package and EFI digests, Microsoft signature and chain verification, comparison of executable sections and embedded inventory with the candidate |
| Published | Returned EFI retest results, supported hardware matrix, shipped ZIP and image digests, release URL, publication time and previous safe version |
| Withdrawn or superseded | Affected digests, reason, incident or replacement ID, notification history, revocation status and recovery verification |

Use the authorized organization service for the CAB signature. Keep development signatures, test certificates, logs and approval evidence out of the submission CAB. Recheck the application under Secure Boot after Microsoft returns it. Publish only the exact tested bytes. Any rebuild, fix or update starts a new record. Roll back only to a verified, still-trusted build unaffected by the incident.

## Suspected exposure or unsafe release

1. Halt signing, upload and publication. Disable affected credentials and pending jobs. Preserve service logs, approvals, timestamps, access history and artifact hashes. Do not collect private key bytes.
2. Identify affected submissions, returns and shipped copies through the register. Quarantine them and suspend downloads. Notify the incident lead, certificate issuer and relevant partners. Report affected UEFI signing incidents through [MSRC](https://msrc.microsoft.com/report/) and coordinate withdrawal or firmware revocation with Microsoft and OEMs.
3. Revoke compromised organization credentials through the issuer and rotate the service identity. Revoking a CAB certificate does not remove trust in previously Microsoft-signed EFI binaries. Track those separately. For development-only exposure, retire the VM key, discard affected disposable firmware stores and rebuild them with a fresh identity.
4. Verify a safe recovery path, provide users with replacement media and instructions, and test the replacement before a coordinated firmware block where feasible. Never restore an affected version. Record remediation, audit decisions and explicit authorization to resume.
