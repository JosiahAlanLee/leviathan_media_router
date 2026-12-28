#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Run in a clean workstation checkout. All signing identities are disposable.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export XDG_DATA_HOME="$tmp/dev"
keys="$XDG_DATA_HOME/leviathan-efi/dev-signing"
trust="$tmp/trust"
work="$tmp/work"
mkdir "$trust"
review() {
    bash scripts/build_uefi.sh workstation-review "$1" "$trust" "$work"
}
reject() {
    if "$@" > "$tmp/failure.log" 2>&1; then
        echo "Unexpected success: $*" >&2
        exit 1
    fi
    test ! -e "$work/rehearsal-only" && test ! -e "$work/rehearsal-only.cab"
    echo "PASS rejected $case_name"
}
approve() {
    openssl cms -sign -binary -md sha256 -in "$work/$2" -outform DER -out "$work/$3" \
        -signer "$trust/$1.pem" -inkey "$tmp/$1.key" -nosmimecap -nocerts
}
bash scripts/sign_efi.sh init > "$tmp/init.log" 2>&1
python3 scripts/release_custody.py check-dev "$keys"
chmod 750 "$keys"
case_name="permissive development directory"
reject python3 scripts/release_custody.py check-dev "$keys"
chmod 700 "$keys"
for role in inventory security release; do
    openssl req -new -x509 -newkey rsa:2048 -nodes -sha256 -days 1 -subj "/CN=Temporary $role" \
        -addext basicConstraints=critical,CA:FALSE -addext keyUsage=critical,digitalSignature \
        -keyout "$tmp/$role.key" -out "$trust/$role.pem" 2>> "$tmp/init.log"
done
mv "$trust/release.pem" "$tmp/original"
cp "$keys/db.pem" "$trust/release.pem"
case_name="development certificate"
reject review request
cp "$trust/security.pem" "$trust/release.pem"
case_name="shared role key"
reject review request
mv "$tmp/original" "$trust/release.pem"
review request
approve security workstation.spdx.json workstation.spdx.json.p7s
case_name="wrong inventory signer"
reject review assemble
approve inventory workstation.spdx.json workstation.spdx.json.p7s
review assemble
approve security review.json security.p7s
case_name="missing release approval"
reject review handoff
cp "$work/security.p7s" "$work/release.p7s"
case_name="replayed security approval"
reject review handoff
approve release review.json release.p7s
mv "$work/unsigned.efi" "$tmp/original.efi"
sbsign --key "$keys/db.key" --cert "$keys/db.pem" --output "$work/unsigned.efi" "$tmp/original.efi"
case_name="development-signed PE"
reject review handoff
cp "$tmp/original.efi" "$work/unsigned.efi"
printf x >> "$work/unsigned.efi"
case_name="post-approval image change"
reject review handoff
mv "$tmp/original.efi" "$work/unsigned.efi"
review handoff
cmp "$work/unsigned.efi" "$work/rehearsal-only/BOOTX64.EFI"
test "$(ls -A "$work/rehearsal-only")" = BOOTX64.EFI
cabextract -p "$work/rehearsal-only.cab" | cmp - "$work/unsigned.efi"
echo "PASS single unsigned EFI handoff and flat CAB"
