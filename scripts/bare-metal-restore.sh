#!/usr/bin/env bash
# =============================================================================
# File          : bare-metal-restore.sh
# Author        : Nicolas Le Roux
# Created       : 19/11/2026
# Version       : 1.0.0
#
# Description:
#   Bare-metal rehearsal helper (P2-9). Runs the read-only restore drill
#   (`homevault --restore-drill`) against a data directory copied from the
#   failed machine, then prints the re-attach checklist in the order the
#   disaster-recovery guide requires. It never mounts a pool, never formats a
#   disk and never writes to the data directory.
#
# Usage:
#   sudo scripts/bare-metal-restore.sh --data-dir /var/lib/homevault
#   scripts/bare-metal-restore.sh --data-dir /mnt/old-homevault --binary ./target/release/homevault
#   HV_BACKUP_PASSPHRASE=… scripts/bare-metal-restore.sh --data-dir /var/lib/homevault
# =============================================================================
set -euo pipefail

DATA_DIR="/var/lib/homevault"
BINARY=""
PLAN=0

say() { printf '==> %s\n' "$*"; }
die() { printf 'xx %s\n' "$*" >&2; exit 1; }

usage() {
    sed -n '2,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --data-dir) DATA_DIR="$2"; shift 2 ;;
        --binary) BINARY="$2"; shift 2 ;;
        --plan) PLAN=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1" ;;
    esac
done

[[ -d "$DATA_DIR" ]] || die "data directory not found: $DATA_DIR"

if [[ -z "$BINARY" ]]; then
    for candidate in /usr/local/bin/homevault "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/target/release/homevault"; do
        if [[ -x "$candidate" ]]; then BINARY="$candidate"; break; fi
    done
fi
[[ -n "$BINARY" && -x "$BINARY" ]] || die "no homevault binary found; pass --binary PATH"

cat <<TXT
==> restore rehearsal
    data directory : $DATA_DIR
    binary         : $BINARY
    drill          : read-only (no mount, no format, no write)
TXT

if (( PLAN )); then
    "$BINARY" --version
    say "plan only; re-run without --plan to execute the drill"
    exit 0
fi

started=$(date +%s)
set +e
report=$(HV_BACKUP_PASSPHRASE="${HV_BACKUP_PASSPHRASE:-}" "$BINARY" --restore-drill --data-dir "$DATA_DIR")
code=$?
set -e
elapsed=$(( $(date +%s) - started ))

printf '%s\n' "$report"
say "drill finished in ${elapsed}s (exit $code)"

ready=no
if printf '%s' "$report" | grep -q '"ready": true'; then ready=yes; fi

cat <<TXT

==> next steps (disaster-recovery.md, scenario 4)
    1. install the same release and complete the setup wizard up to an admin
    2. restore the configuration archive (Settings → Configuration backup)
    3. re-attach the data, in order: import the old pool, reverse replication,
       restic restore, or rsync from another copy — never recreate a pool
    4. unlock encrypted volumes (a lost passphrase means lost data)
    5. re-issue TLS/SSH/share/API/passkey credentials bound to the old machine
    6. Health → Security Advisor must be green before going back on the network

verdict: $([[ $ready == yes ]] && echo 'READY TO RESTORE' || echo 'NOT READY — see the failing check above')
TXT

[[ $ready == yes ]] || exit 1
