#!/usr/bin/env bash
# =============================================================================
# File          : generate-signing-keys.sh
# Author        : Nicolas Le Roux
# Created       : 19/11/2026
# Version       : 1.0.0
#
# Description:
#   Generate the release and catalogue signing keys (FIAB-12, P2-8) outside the
#   repository, print their fingerprints, and show the installer variables.
#   Private keys are written with mode 0600 and must never be committed.
#
#   The release chain uses a PEM public key (what `installer/install.sh
#   --verify-manifest` and the update engine read). The catalogue chain uses
#   Ed25519 only and expects the raw 32-byte key, so the script also writes
#   `catalog-key.ed25519` (base64) at exactly the path the binary checks.
#
# Usage:
#   scripts/generate-signing-keys.sh --out /secure/keys
#   scripts/generate-signing-keys.sh --out /secure/keys --rsa --dry-run
# =============================================================================
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT=""
RSA=0
DRY=0

say() { printf '==> %s\n' "$*"; }
die() { printf 'xx %s\n' "$*" >&2; exit 1; }

usage() {
    sed -n '2,22p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out) OUT="$2"; shift 2 ;;
        --rsa) RSA=1; shift ;;
        --dry-run) DRY=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1" ;;
    esac
done

[[ -n "$OUT" ]] || die "--out is required (a directory outside the repository)"
OUT="$(mkdir -p "$OUT" && cd "$OUT" && pwd)"
case "$OUT/" in
    "$REPO"/*) die "refusing to write private keys inside the repository: $OUT" ;;
esac
command -v openssl >/dev/null 2>&1 || die "openssl is required"

# generate <name> <keygen args...>
generate() {
    local name=$1; shift
    local private="$OUT/$name.pem"
    local public="$OUT/$name.pub.pem"
    say "$name → $private"
    if (( DRY )); then
        printf '  openssl genpkey %s -out %q\n' "$*" "$private"
        printf '  openssl pkey -in %q -pubout -out %q\n' "$private" "$public"
        return
    fi
    [[ -e "$private" ]] && die "$private already exists; move it away first"
    openssl genpkey "$@" -out "$private"
    chmod 600 "$private"
    openssl pkey -in "$private" -pubout -out "$public"
    chmod 644 "$public"
    say "public fingerprint"
    openssl pkey -pubin -in "$public" -outform DER | openssl dgst -sha256
}

if (( RSA )); then
    generate release-key -algorithm RSA -pkeyopt rsa_keygen_bits:4096
else
    generate release-key -algorithm ED25519
fi

# The catalogue signature chain is Ed25519-only (`ring`), so it is always
# Ed25519 even when the release chain is RSA.
generate catalog-key -algorithm ED25519

if (( ! DRY )); then
    # The binary reads the catalogue key as raw hex/base64, never as PEM.
    openssl pkey -pubin -in "$OUT/catalog-key.pub.pem" -outform DER \
        | tail -c 32 | base64 -w0 > "$OUT/catalog-key.ed25519"
    chmod 644 "$OUT/catalog-key.ed25519"
    say "catalogue key written as raw base64 → $OUT/catalog-key.ed25519"

    cat <<TXT

Keep the private keys offline, back them up encrypted, and publish only the
.pub.pem files plus catalog-key.ed25519. On the appliance:

  HV_RELEASE_PUBKEY=$OUT/release-key.pub.pem \\
  HV_CATALOG_PUBKEY=$OUT/catalog-key.ed25519 \\
  sudo -E bash installer/install.sh

Rotation: publish the new public key, install it, then retire the old one.
Never commit a private key or paste it into a chat.
TXT
fi
