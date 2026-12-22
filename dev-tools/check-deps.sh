#!/usr/bin/env bash
# Adapted from SysPilot's check-deps.sh
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)
cd "$repo_root"

net_timeout_secs="${FOSI_NET_TIMEOUT_SECS:-60}"
if [[ ! "$net_timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    printf 'Invalid FOSI_NET_TIMEOUT_SECS: %s\n' "$net_timeout_secs" >&2
    exit 2
fi

timeout -k 10 "$net_timeout_secs" cargo update --dry-run
if ! command -v cargo-audit >/dev/null 2>&1; then
    printf 'CHECK_DEPS: FAIL (cargo-audit not installed; fail-closed)\n' >&2
    exit 1
fi
timeout -k 10 "$net_timeout_secs" cargo audit
printf 'CHECK_DEPS: PASS\n'
