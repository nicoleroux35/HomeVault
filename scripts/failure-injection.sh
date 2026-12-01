#!/usr/bin/env bash
# =============================================================================
# File          : failure-injection.sh
# Author        : Nicolas Le Roux
# Created       : 19/11/2026
# Version       : 1.0.0
#
# Description:
#   Safe failure-injection harness (FIAB-20): creates a disposable loop device
#   and a device-mapper `flakey`/`error` target for the recovery rehearsals.
#   Prints the exact commands by default; `run` requires root, an explicit
#   opt-in (HV_ALLOW_DESTRUCTIVE=1) and a loop device created by this script.
#   It never formats, mounts or writes to a real block device.
#
# Usage:
#   scripts/failure-injection.sh check
#   scripts/failure-injection.sh loop --size 64M
#   scripts/failure-injection.sh plan flakey --device /dev/loop12
#   sudo HV_ALLOW_DESTRUCTIVE=1 scripts/failure-injection.sh run flakey --device /dev/loop12
#   sudo HV_ALLOW_DESTRUCTIVE=1 scripts/failure-injection.sh network-loss
#   scripts/failure-injection.sh cleanup
# =============================================================================
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LOOP_STATE="${TMPDIR:-/tmp}/homevault-failure-loop"
DM_PREFIX="hv-test"
NET_IF="hv-test0"

say() { printf '==> %s\n' "$*"; }
die() { printf 'xx %s\n' "$*" >&2; exit 1; }

require_tool() {
    command -v "$1" >/dev/null 2>&1 || die "missing tool: $1"
}

usage() {
    sed -n '2,25p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

cmd_check() {
    say "tools"
    for tool in dmsetup losetup blockdev mdadm restic; do
        if command -v "$tool" >/dev/null 2>&1; then
            printf '  %-10s %s\n' "$tool" "$(command -v "$tool")"
        else
            printf '  %-10s MISSING\n' "$tool"
        fi
    done
    say "kernel modules"
    for module in dm_flakey dm_mod loop; do
        if [[ -d "/sys/module/$module" ]]; then
            printf '  %-10s loaded\n' "$module"
        else
            printf '  %-10s not loaded\n' "$module"
        fi
    done
    say "privileges: $(id -u) (0 = root); destructive opt-in: ${HV_ALLOW_DESTRUCTIVE:-0}"
}

cmd_loop() {
    local size="64M"
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --size) size="$2"; shift 2 ;;
            *) die "unknown loop option: $1" ;;
        esac
    done
    require_tool losetup
    require_tool truncate
    local image
    image="$(mktemp "${TMPDIR:-/tmp}/hv-failure-XXXXXX.img")"
    truncate -s "$size" "$image"
    local device
    device="$(losetup --find --show "$image")"
    printf '%s\n%s\n' "$device" "$image" >"$LOOP_STATE"
    say "loop device $device on $image ($size)"
    say "inject with: sudo HV_ALLOW_DESTRUCTIVE=1 $0 run flakey --device $device"
    say "cleanup with: $0 cleanup"
}

cmd_plan() {
    local kind="${1:-flakey}"; shift || true
    local device=""
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --device) device="$2"; shift 2 ;;
            --up) UP="$2"; shift 2 ;;
            --down) DOWN="$2"; shift 2 ;;
            *) die "unknown plan option: $1" ;;
        esac
    done
    [[ -n "$device" ]] || die "plan needs --device /dev/loopN"
    local sectors
    sectors="$(blockdev --getsz "$device")"
    case "$kind" in
        flakey)
            printf 'dmsetup create %s-flakey --table "0 %s flakey %s 0 %s %s"\n' \
                "$DM_PREFIX" "$sectors" "$device" "${UP:-60}" "${DOWN:-5}"
            ;;
        error)
            printf 'dmsetup create %s-error --table "0 %s error"\n' "$DM_PREFIX" "$sectors"
            ;;
        *) die "unknown injection kind: $kind (flakey|error)" ;;
    esac
}

cmd_run() {
    local kind="${1:-flakey}"; shift || true
    local device=""
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --device) device="$2"; shift 2 ;;
            --up) UP="$2"; shift 2 ;;
            --down) DOWN="$2"; shift 2 ;;
            *) die "unknown run option: $1" ;;
        esac
    done
    [[ "$(id -u)" -eq 0 ]] || die "run needs root (sudo)"
    [[ "${HV_ALLOW_DESTRUCTIVE:-0}" == "1" ]] || die "set HV_ALLOW_DESTRUCTIVE=1 to acknowledge the rehearsal"
    [[ -n "$device" ]] || die "run needs --device /dev/loopN"
    [[ "$device" == /dev/loop* ]] || die "refusing $device: only a loop device may be injected"
    require_tool dmsetup
    require_tool blockdev

    local sectors
    sectors="$(blockdev --getsz "$device")"
    case "$kind" in
        flakey)
            dmsetup create "${DM_PREFIX}-flakey" --table \
                "0 $sectors flakey $device 0 ${UP:-60} ${DOWN:-5}"
            say "created /dev/mapper/${DM_PREFIX}-flakey (up ${UP:-60}s / down ${DOWN:-5}s)"
            ;;
        error)
            dmsetup create "${DM_PREFIX}-error" --table "0 $sectors error"
            say "created /dev/mapper/${DM_PREFIX}-error (every I/O fails)"
            ;;
        *) die "unknown injection kind: $kind (flakey|error)" ;;
    esac
    say "point the rehearsal at /dev/mapper/${DM_PREFIX}-${kind}, then run: $0 cleanup"
}

cmd_network_loss() {
    [[ "$(id -u)" -eq 0 ]] || die "network-loss needs root (sudo)"
    [[ "${HV_ALLOW_DESTRUCTIVE:-0}" == "1" ]] || die "set HV_ALLOW_DESTRUCTIVE=1 to acknowledge the rehearsal"
    require_tool ip
    require_tool tc
    if ip link show "$NET_IF" >/dev/null 2>&1; then
        say "reusing dummy interface $NET_IF"
    else
        ip link add "$NET_IF" type dummy
        say "created dummy interface $NET_IF"
    fi
    ip link set "$NET_IF" up
    tc qdisc replace dev "$NET_IF" root netem loss 100%
    say "100% loss on $NET_IF (a real link is never touched)"
    say "run the network rehearsal against $NET_IF, then: $0 cleanup"
}

cmd_network_cleanup() {
    if command -v tc >/dev/null 2>&1; then
        tc qdisc del dev "$NET_IF" root 2>/dev/null || true
    fi
    if command -v ip >/dev/null 2>&1 && ip link show "$NET_IF" >/dev/null 2>&1; then
        ip link del "$NET_IF" && say "removed dummy interface $NET_IF"
    fi
}

cmd_unplug() {
    [[ -s "$LOOP_STATE" ]] || die "no loop device created by this harness"
    local device
    device="$(head -n1 "$LOOP_STATE")"
    [[ "$device" == /dev/loop* ]] || die "refusing $device: not a loop device"
    require_tool losetup
    losetup -d "$device" && say "detached $device (simulated unplug)"
    rm -f "$LOOP_STATE" "$(sed -n 2p "$LOOP_STATE" 2>/dev/null || true)"
}

cmd_cleanup() {
    require_tool dmsetup
    for name in "${DM_PREFIX}-flakey" "${DM_PREFIX}-error"; do
        if dmsetup info "$name" >/dev/null 2>&1; then
            dmsetup remove "$name" && say "removed /dev/mapper/$name"
        fi
    done
    if [[ -s "$LOOP_STATE" ]]; then
        local device image
        device="$(sed -n 1p "$LOOP_STATE")"
        image="$(sed -n 2p "$LOOP_STATE")"
        if [[ "$device" == /dev/loop* ]] && losetup "$device" >/dev/null 2>&1; then
            losetup -d "$device" && say "detached $device"
        fi
        rm -f "$image" "$LOOP_STATE"
    fi
    cmd_network_cleanup
    say "clean (only ${DM_PREFIX}-* targets, $NET_IF and tracked loop devices were touched)"
}

case "${1:-}" in
    check) cmd_check ;;
    loop) shift; cmd_loop "$@" ;;
    plan) shift; cmd_plan "$@" ;;
    run) shift; cmd_run "$@" ;;
    network-loss) cmd_network_loss ;;
    unplug) cmd_unplug ;;
    cleanup) cmd_cleanup ;;
    *) usage; exit 1 ;;
esac
