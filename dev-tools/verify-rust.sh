#!/usr/bin/env bash
# Lean, zero-friction Rust verification gate for fosi-c3-ctl.
# Lessons applied from sysPilot:
#   - Stay small so the gate itself never becomes a friction source.
#   - Use mktemp logs (no /tmp race), bounded test timeout, locked offline checks.
#   - Run cargo-mutants in /var/tmp workdir while reusing warm CARGO_TARGET_DIR
#     and cleaning mutated crates via .fosi-mutants-dirty to prevent stale artifacts.
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)
cd "$repo_root"

quiet=0
run_cov=0
run_mutants=0
mutants_only=0
mutants_list=0
mutants_filter=""
diff_base=""
external_diff=""
test_timeout_secs="${FOSI_TEST_TIMEOUT_SECS:-180}"
if [[ ! "$test_timeout_secs" =~ ^[1-9][0-9]*$ ]]; then
    printf 'Invalid FOSI_TEST_TIMEOUT_SECS: %s\n' "$test_timeout_secs" >&2
    exit 2
fi
while (( $# > 0 )); do
    case "$1" in
        -q|--quiet) quiet=1; shift ;;
        --cov) run_cov=1; shift ;;
        --mutants-diff) run_mutants=1; shift ;;
        --mutants-only) mutants_only=1; run_mutants=1; shift ;;
        --mutants-list) mutants_list=1; mutants_only=1; run_mutants=1; shift ;;
        --mutants-filter)
            if (( $# < 2 )); then printf 'Missing regex after %s\n' "$1" >&2; exit 2; fi
            mutants_filter="$2"; run_mutants=1; shift 2 ;;
        --base)
            if (( $# < 2 )); then printf 'Missing git ref after %s\n' "$1" >&2; exit 2; fi
            diff_base="$2"; shift 2 ;;
        --diff-file)
            if (( $# < 2 )); then printf 'Missing patch path after %s\n' "$1" >&2; exit 2; fi
            external_diff="$2"; shift 2 ;;
        *) printf 'Unknown arg: %s\n' "$1" >&2; exit 2 ;;
    esac
done

if [[ -n "$diff_base" && -n "$external_diff" ]]; then
    printf 'Cannot combine --base and --diff-file\n' >&2
    exit 2
fi
if [[ -n "$external_diff" && ! -f "$external_diff" ]]; then
    printf 'Diff file not found: %s\n' "$external_diff" >&2
    exit 2
fi

target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
dirty_stamp="$target_dir/.fosi-mutants-dirty"
log=$(mktemp /tmp/fosi-c3-verify.XXXXXX.log)
diff_file=""
mut_dir=""
keep_log=0

clean_dirty_pkgs() {
    [[ -f "$dirty_stamp" ]] || return 0
    local pkg
    while IFS= read -r pkg; do
        [[ -n "$pkg" ]] || continue
        cargo clean --target-dir "$target_dir" -p "$pkg" >/dev/null 2>&1 || true
    done < "$dirty_stamp"
    rm -f -- "$dirty_stamp"
}

cleanup() {
    clean_dirty_pkgs
    if [[ -n "$mut_dir" && -d "$mut_dir" ]]; then
        rm -rf -- "$mut_dir"
    fi
    if [[ -n "$diff_file" && -e "$diff_file" ]]; then
        rm -f -- "$diff_file"
    fi
    if (( ! keep_log )) && [[ -n "$log" && -e "$log" ]]; then
        rm -f -- "$log"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Clear stale mutated crate artifacts left by an earlier interrupted run.
clean_dirty_pkgs

run_step() {
    local label="$1"; shift
    if (( quiet )); then
        if ! "$@" >>"$log" 2>&1; then
            keep_log=1
            printf 'VERIFY_RUST: FAIL (%s) — see %s\n' "$label" "$log" >&2
            tail -n 30 "$log" >&2
            exit 1
        fi
    else
        printf '=== %s ===\n' "$label"
        "$@"
    fi
}

if (( ! mutants_only )); then
    run_step "shellcheck" shellcheck -S warning dev-tools/verify-rust.sh dev-tools/check-deps.sh dev-tools/test-verify-rust.sh dev-tools/install-local.sh
    run_step "fmt" cargo fmt --all -- --check
    run_step "clippy" cargo clippy --workspace --all-targets --locked --offline -- -D warnings
    run_step "test" timeout -k 10 "$test_timeout_secs" cargo test --workspace --locked --offline
fi

if (( run_cov && ! mutants_only )); then
    run_step "llvm-cov" timeout -k 10 "$test_timeout_secs" cargo llvm-cov --workspace --locked --offline --summary-only
fi

if (( run_mutants )); then
    local_diff=""
    if [[ -n "$external_diff" ]]; then
        local_diff="$external_diff"
    else
        diff_file=$(mktemp /tmp/fosi-c3-diff.XXXXXX.patch)
        if [[ -n "$diff_base" ]]; then
            git diff "$diff_base" >"$diff_file"
        elif git rev-parse --verify HEAD >/dev/null 2>&1; then
            git diff HEAD >"$diff_file"
        else
            git diff >"$diff_file"
        fi
        local_diff="$diff_file"
    fi
    if [[ ! -s "$local_diff" ]]; then
        printf 'MUTANTS: SKIP (empty diff)\n'
    else
        mut_args=(--in-diff "$local_diff")
        if [[ -n "$mutants_filter" ]]; then
            mut_args+=(--re "$mutants_filter")
        fi
        if (( mutants_list )); then
            cargo mutants --list "${mut_args[@]}"
        else
            mut_dir=$(mktemp -d /var/tmp/fosi-c3-mutants.XXXXXX)
            mkdir -p -- "$target_dir"
            # Track all local workspace crates so cleanup removes mutated debug binaries
            # (including crates depending on a mutated fosi-c3-core) while keeping external deps warm.
            find "$repo_root/crates" -mindepth 1 -maxdepth 1 -type d -printf '%f\n' | sort -u > "$dirty_stamp"
            run_step "mutants-diff" env TMPDIR="$mut_dir" CARGO_TARGET_DIR="$target_dir" CARGO_NET_OFFLINE=true \
                cargo mutants "${mut_args[@]}" --output "$mut_dir" --copy-target=false --copy-vcs=false --timeout 60
            clean_dirty_pkgs
        fi
    fi
    if [[ -n "$diff_file" ]]; then
        rm -f -- "$diff_file"
        diff_file=""
    fi
fi

printf 'VERIFY_RUST: PASS\n'
