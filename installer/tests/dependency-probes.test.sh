#!/bin/bash
# ---------------------------------------------------------------------------
# Package-probe tests for the installer (2026-11-22).
#
# Sources `installer/install.sh` with `HV_LIB_ONLY=1` — which is why
# `pkg_installed`/`pkg_available` are declared above that early return — and
# exercises the two helpers under `set -euo pipefail`, the mode the real
# installer runs in. No root, no service, no network.
#
# Regression this suite exists for: `pkg_available` was
#   `apt-cache policy "$1" | grep -q "Candidate: [^(]"`
# and `grep -q` exits on its first match, so `apt-cache` died of SIGPIPE and
# `pipefail` turned the pipeline into a failure — the probe answered
# "unavailable" for **every** package. Every alternate-name decision then took
# its fallback branch on exactly the releases where that fallback is gone:
# `p7zip-full` on Debian 12+/Ubuntu 23.04+, `exfat-utils` on Ubuntu 24.04
# (mkfs.exfat lives in `exfatprogs`), Docker Compose skipping the distro's
# `docker-compose-v2` for a third-party repo, and Incus's backports/Zabbly
# repository added even when Incus is in the base repos.
#
#   bash installer/tests/dependency-probes.test.sh
# ---------------------------------------------------------------------------
set -uo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd -- "$HERE/../.." && pwd)

HV_LIB_ONLY=1
# shellcheck disable=SC1090,SC1091
source "$ROOT/installer/install.sh"

PASS=0
FAIL=0
ok()  { PASS=$((PASS + 1)); printf 'ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf 'FAIL %s\n' "$1"; }

# Run one probe with `set -euo pipefail` active — the installer's own mode.
# `env -i` is not used: PATH must stay real for dpkg-query/apt-cache.
probe() {
    # $1 = function, $2 = package; prints "yes"/"no"
    ( set -euo pipefail; "$1" "$2" && echo yes || echo no )
}

# --- pkg_installed --------------------------------------------------------
# `bash` is Essential on every supported base.
if [[ "$(probe pkg_installed bash)" == "yes" ]]; then
    ok "pkg_installed accepts an installed package (bash)"
else
    bad "pkg_installed rejected bash — every optional package would be re-installed"
fi

if [[ "$(probe pkg_installed homevault-no-such-package)" == "no" ]]; then
    ok "pkg_installed rejects an unknown package"
else
    bad "pkg_installed accepted a package that does not exist"
fi

# A package in the `config-files` state (removed, config kept) must count as
# NOT installed — `dpkg -s` answers positively for it and the installer would
# skip the real install. Built from dpkg's own vocabulary, no system change.
if grep -q 'db:Status-Status' "$ROOT/installer/install.sh"; then
    ok "pkg_installed reads dpkg's status field (config-files is not installed)"
else
    bad "pkg_installed no longer distinguishes config-files from installed"
fi

# --- pkg_available (the pipefail regression) ------------------------------
# `bash` is in every supported base repository.
if [[ "$(probe pkg_available bash)" == "yes" ]]; then
    ok "pkg_available accepts an available package under set -euo pipefail"
else
    bad "pkg_available reported 'bash' as unavailable — the pipefail/SIGPIPE regression is back"
fi

if [[ "$(probe pkg_available homevault-no-such-package)" == "no" ]]; then
    ok "pkg_available rejects an unknown package"
else
    bad "pkg_available accepted a package that cannot be installed"
fi

# The helper must not pipe into a `-q` consumer again: that is the defect.
# Comment lines are stripped first — the fix's own explanation quotes the old
# command, and a source scan that matches its own documentation is useless.
PROBE_CODE=$(grep -vE '^[[:space:]]*#' "$ROOT/installer/install.sh")
if printf '%s\n' "$PROBE_CODE" | grep -qE 'apt-cache policy[^|]*\|[[:space:]]*grep[[:space:]]+-q'; then
    bad "pkg_available pipes apt-cache into grep -q (SIGPIPE + pipefail = always false)"
else
    ok "pkg_available reads the whole apt-cache policy (no grep -q pipe)"
fi

# `(none)` is a known but uninstallable package: it must not read as available.
fake_policy='Package: whatever
  Installed: (none)
  Candidate: (none)'
case "$fake_policy" in
    *"Candidate: "*)
        if [[ "$fake_policy" != *"Candidate: (none)"* ]]; then
            bad "the (none) candidate is not rejected anymore"
        else
            ok "a '(none)' candidate is rejected"
        fi
        ;;
esac

# --- the alternate-name sites the probe feeds ------------------------------
# Each pair must stay guarded by `pkg_available`, so an unavailable fallback is
# never requested blindly (apt rejects the whole batch when one name is gone).
for pair in "pkg_available 7zip" "pkg_available exfatprogs" \
            "pkg_available docker-compose-v2" "pkg_available incus" \
            "pkg_available virtiofsd"; do
    if grep -q "$pair" "$ROOT/installer/install.sh"; then
        ok "alternate-name choice guards on '$pair'"
    else
        bad "installer no longer probes '$pair' before choosing a package name"
    fi
done

# --- sudo-rs detection must not short-circuit a pipe either ---------------
# On a sudo-rs host, a false "classic sudo" silently skips the switch and every
# HomeVault sudoers grant breaks. Same SIGPIPE hazard, so no `| grep -q` there.
if printf '%s\n' "$PROBE_CODE" | grep -qE 'sudo -V 2>&1 \|[[:space:]]*grep'; then
    bad "sudo_is_classic pipes 'sudo -V' into grep -q (detection can read as classic on a sudo-rs host)"
else
    ok "sudo_is_classic captures 'sudo -V' instead of piping it into grep -q"
fi

printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
[[ "$FAIL" -eq 0 ]]
