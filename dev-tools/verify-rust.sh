#!/usr/bin/env bash
# Lean Rust verification gate for fosi-c3-ctl (locked offline, isolated cov target, scoped mutants cleanup).
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)
cd "$repo_root"

quiet=0; run_cov=0; run_cov_diff=0; run_mutants=0; mutants_only=0; mutants_list=0
run_zero_gl=0; run_deny=0; strict_tools=0
mutants_filter=""; diff_base=""; external_diff=""
test_timeout_secs="${FOSI_TEST_TIMEOUT_SECS:-180}"
[[ "$test_timeout_secs" =~ ^[1-9][0-9]*$ ]] || { printf 'Invalid FOSI_TEST_TIMEOUT_SECS: %s\n' "$test_timeout_secs" >&2; exit 2; }
[[ "${CI:-}" == "true" ]] && strict_tools=1

while (( $# > 0 )); do
    case "$1" in
        -q|--quiet) quiet=1; shift ;;
        --cov) run_cov=1; shift ;;
        --cov-diff) run_cov_diff=1; shift ;;
        --skip-footprint) shift ;; # No-op alias for AGENTS.md parity (Q5).
        --mutants-diff) run_mutants=1; shift ;;
        --mutants-only) mutants_only=1; run_mutants=1; shift ;;
        --mutants-list) mutants_list=1; mutants_only=1; run_mutants=1; shift ;;
        --mutants-filter) (( $# >= 2 )) || { printf 'Missing regex after %s\n' "$1" >&2; exit 2; }; mutants_filter="$2"; run_mutants=1; shift 2 ;;
        --base) (( $# >= 2 )) || { printf 'Missing git ref after %s\n' "$1" >&2; exit 2; }; diff_base="$2"; shift 2 ;;
        --diff-file) (( $# >= 2 )) || { printf 'Missing patch path after %s\n' "$1" >&2; exit 2; }; external_diff="$2"; shift 2 ;;
        --zero-gl) run_zero_gl=1; shift ;;
        --deny) run_deny=1; shift ;;
        --strict-tools) strict_tools=1; shift ;;
        *) printf 'Unknown arg: %s\n' "$1" >&2; exit 2 ;;
    esac
done
[[ -n "$diff_base" && -n "$external_diff" ]] && { printf 'Cannot combine --base and --diff-file\n' >&2; exit 2; }
[[ -n "$external_diff" && ! -f "$external_diff" ]] && { printf 'Diff file not found: %s\n' "$external_diff" >&2; exit 2; }

target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
cov_target_dir="$target_dir/llvm-cov"
dirty_stamp="$target_dir/.fosi-mutants-dirty"
log=""; diff_file=""; filtered_diff=""; list_out=""; mut_dir=""; keep_log=0

clean_dirty_pkgs() {
    if [[ ! -f "$dirty_stamp" || -L "$dirty_stamp" ]]; then
        return 0
    fi
    local pkg
    while IFS= read -r pkg; do
        if [[ -n "$pkg" ]]; then
            cargo clean --target-dir "$target_dir" -p "$pkg" >/dev/null 2>&1 || true
        fi
    done < "$dirty_stamp"
    rm -f -- "$dirty_stamp"
}
cleanup() {
    clean_dirty_pkgs
    if [[ -n "$mut_dir" && -d "$mut_dir" ]]; then rm -rf -- "$mut_dir"; fi
    if [[ -n "$diff_file" && -e "$diff_file" ]]; then rm -f -- "$diff_file"; fi
    if [[ -n "$filtered_diff" && -e "$filtered_diff" ]]; then rm -f -- "$filtered_diff"; fi
    if [[ -n "$list_out" && -e "$list_out" ]]; then rm -f -- "$list_out"; fi
    if (( ! keep_log )) && [[ -n "$log" && -e "$log" ]]; then rm -f -- "$log"; fi
}
trap cleanup EXIT; trap 'exit 130' INT; trap 'exit 143' TERM
if (( quiet )); then
    log=$(mktemp /tmp/fosi-c3-verify.XXXXXX.log)
fi
clean_dirty_pkgs

require_cmd() { command -v "$1" >/dev/null 2>&1 || { printf 'VERIFY_RUST: FAIL (missing required tool: %s)\n' "$1" >&2; exit 1; }; }
run_step() {
    local label="$1"; shift
    if (( quiet )); then
        if ! "$@" >>"$log" 2>&1; then
            keep_log=1; printf 'VERIFY_RUST: FAIL (%s) — see %s\n' "$label" "$log" >&2
            tail -n 30 "$log" >&2; exit 1
        fi
    else
        printf '=== %s ===\n' "$label"; "$@"
    fi
}
check_pkg_tool() {
    local tool="$1"; shift
    (( $# > 0 )) || return 0
    if command -v "$tool" >/dev/null 2>&1; then "$@"
    elif (( strict_tools )); then printf 'missing required tool: %s\n' "$tool" >&2; return 1
    else printf 'WARN/SKIP: %s not installed\n' "$tool" >&2; fi
}
check_packaging() {
    shopt -s nullglob
    local rules=(packaging/*.rules) desktops=(packaging/*.desktop) rc=0
    shopt -u nullglob
    if (( ${#rules[@]} > 0 )); then check_pkg_tool udevadm udevadm verify "${rules[@]}" || rc=1; fi
    if (( ${#desktops[@]} > 0 )); then check_pkg_tool desktop-file-validate desktop-file-validate "${desktops[@]}" || rc=1; fi
    return "$rc"
}
build_diff() {
    local out="$1" f rc
    if [[ -n "$diff_base" ]]; then git diff "$diff_base" >"$out"
    elif git rev-parse --verify HEAD >/dev/null 2>&1; then git diff HEAD >"$out"
    else git diff >"$out"; fi
    while IFS= read -r -d '' f; do
        [[ "$f" == *.orig ]] && continue
        rc=0; git diff --no-index -- /dev/null "$f" >>"$out" || rc=$?
        (( rc <= 1 )) || { printf 'git diff --no-index failed (rc=%d) for %s\n' "$rc" "$f" >&2; exit 1; }
    done < <(git ls-files -z --others --exclude-standard -- 'crates/*.rs' 'crates/**/*.rs')
}
dirty_crates_for_diff() {
    PYTHONDONTWRITEBYTECODE=1 python3 -B - "$1" <<'PY'
import json, pathlib, re, subprocess, sys
touched = set(re.findall(r"^(?:\+\+\+ b/|--- a/)crates/([^/]+)/", pathlib.Path(sys.argv[1]).read_text(errors="replace"), re.M))
if not touched: sys.exit(0)
meta = json.loads(subprocess.check_output(["cargo", "metadata", "--offline", "--no-deps", "--format-version", "1"]))
pkgs = {p["name"] for p in meta["packages"]}
rev = {p: set() for p in pkgs}
for p in meta["packages"]:
    for d in p.get("dependencies", []):
        if d["name"] in pkgs: rev[d["name"]].add(p["name"])
seen, stack = set(), list(touched & pkgs)
while stack:
    cur = stack.pop()
    if cur not in seen: seen.add(cur); stack.extend(rev.get(cur, ()))
print("\n".join(sorted(seen or touched)))
PY
}
check_zero_gl() {
    local gl_re='libGL\.so|libGLX\.so|libEGL\.so|libvulkan\.so|libgbm\.so|libOpenGL\.so' bin out bins_raw
    local bins=()
    bins_raw=$(PYTHONDONTWRITEBYTECODE=1 python3 -B -c 'import json,subprocess; m=json.loads(subprocess.check_output(["cargo","metadata","--offline","--no-deps","--format-version","1"])); print("\n".join(t["name"] for p in m["packages"] for t in p["targets"] if "bin" in t["kind"]))') || {
        printf 'ZERO-GL: failed to query workspace binaries\n' >&2; return 1
    }
    [[ -n "$bins_raw" ]] || { printf 'ZERO-GL: no workspace binaries found\n' >&2; return 1; }
    mapfile -t bins <<<"$bins_raw"
    for bin in "${bins[@]}"; do
        local path="$target_dir/debug/$bin"
        [[ -x "$path" ]] || { printf 'ZERO-GL: missing binary %s\n' "$path" >&2; return 1; }
        out=$(LC_ALL=C ldd "$path") || { printf 'ZERO-GL: ldd failed on %s\n' "$path" >&2; return 1; }
        if grep -qE "$gl_re" <<<"$out"; then
            printf 'ZERO-GL: forbidden GL/Vulkan/GBM lib in %s:\n' "$path" >&2; grep -E "$gl_re" <<<"$out" >&2; return 1
        fi
    done
}

if (( ! mutants_only )); then
    for tool in cargo rustc shellcheck python3 cargo-clippy cargo-fmt; do require_cmd "$tool"; done
    (( run_deny )) && require_cmd cargo-deny
    (( run_zero_gl )) && require_cmd ldd
    (( run_cov || run_cov_diff )) && require_cmd cargo-llvm-cov
    shopt -s nullglob; sh_files=(dev-tools/*.sh); py_files=(dev-tools/*.py); shopt -u nullglob
    (( ${#sh_files[@]} > 0 )) || { printf 'VERIFY_RUST: FAIL (no dev-tools/*.sh found)\n' >&2; exit 1; }
    run_step "shellcheck" shellcheck -S warning "${sh_files[@]}"
    (( ${#py_files[@]} > 0 )) && run_step "python-ast" env PYTHONDONTWRITEBYTECODE=1 python3 -B -c 'import ast,pathlib,sys; [ast.parse(pathlib.Path(p).read_bytes(),p) for p in sys.argv[1:]]' "${py_files[@]}"
    run_step "packaging" check_packaging
    if (( quiet )); then run_step "lint-universalism" bash dev-tools/lint-universalism.sh -q
    else run_step "lint-universalism" bash dev-tools/lint-universalism.sh; fi
    run_step "fmt" cargo fmt --all -- --check
    run_step "clippy" cargo clippy --workspace --all-targets --locked --offline -- -D warnings
    run_step "test" timeout -k 10 "$test_timeout_secs" cargo test --workspace --locked --offline
    (( run_deny )) && run_step "deny" cargo deny --offline check licenses bans sources
    if (( run_zero_gl )); then
        run_step "build-bins" cargo build --workspace --bins --locked --offline
        run_step "zero-gl" check_zero_gl
    fi
fi

if (( (run_cov || run_cov_diff) && ! mutants_only )); then
    cov_env=(CARGO_TARGET_DIR="$cov_target_dir")
    [[ -z "${LLVM_COV:-}" ]] && command -v llvm-cov >/dev/null 2>&1 && cov_env+=(LLVM_COV="$(command -v llvm-cov)")
    [[ -z "${LLVM_PROFDATA:-}" ]] && command -v llvm-profdata >/dev/null 2>&1 && cov_env+=(LLVM_PROFDATA="$(command -v llvm-profdata)")
    if (( run_cov )); then
        run_step "llvm-cov" env "${cov_env[@]}" timeout -k 10 "$test_timeout_secs" cargo llvm-cov --workspace --locked --offline --summary-only
    else
        if [[ -n "$external_diff" ]]; then cov_diff="$external_diff"
        else diff_file=$(mktemp /tmp/fosi-c3-covdiff.XXXXXX.patch); build_diff "$diff_file"; cov_diff="$diff_file"; fi
        cov_args=()
        if grep -qE '^(\+\+\+ b/|--- a/)(Cargo\.toml|Cargo\.lock|crates/[^/]+/Cargo\.toml)$|^[+-].*#\[cfg\(feature' "$cov_diff"; then
            cov_args=(--workspace)
        else
            mapfile -t cov_pkgs < <(grep -oE '^(\+\+\+ b/|--- a/)crates/[^/]+/.*\.rs$' "$cov_diff" | cut -d/ -f3 | sort -u || true)
            for p in "${cov_pkgs[@]}"; do [[ -n "$p" ]] && cov_args+=(-p "$p"); done
        fi
        [[ -n "$diff_file" ]] && { rm -f -- "$diff_file"; diff_file=""; }
        if (( ${#cov_args[@]} == 0 )); then printf 'COV_DIFF: SKIP (no crate .rs or manifest changes)\n'
        else run_step "llvm-cov-diff" env "${cov_env[@]}" timeout -k 10 "$test_timeout_secs" cargo llvm-cov "${cov_args[@]}" --locked --offline --summary-only; fi
    fi
    (( ! quiet )) || { grep -E '^TOTAL[[:space:]]' "$log" | tail -n 1 || true; }
fi

if (( run_mutants )); then
    require_cmd cargo-mutants
    if [[ -n "$external_diff" ]]; then local_diff="$external_diff"
    else diff_file=$(mktemp /tmp/fosi-c3-diff.XXXXXX.patch); build_diff "$diff_file"; local_diff="$diff_file"; fi
    if [[ ! -s "$local_diff" ]]; then printf 'MUTANTS: SKIP (empty diff)\n'
    else
        mut_args=(--in-diff "$local_diff")
        [[ -n "$mutants_filter" ]] && mut_args+=(--re "$mutants_filter")
        filtered_diff=$(mktemp /tmp/fosi-c3-mutfilter.XXXXXX.patch); list_out=$(mktemp /tmp/fosi-c3-mutlist.XXXXXX.txt)
        NO_COLOR=1 CARGO_TERM_COLOR=never cargo mutants --list "${mut_args[@]}" >"$list_out"
        filter_rc=0
        PYTHONDONTWRITEBYTECODE=1 python3 -B - "$list_out" "$mutants_filter" "$filtered_diff" <<'PY' || filter_rc=$?
import pathlib, re, sys
lines = [l for l in pathlib.Path(sys.argv[1]).read_text(errors="replace").splitlines() if l.strip()]
pat, out_patch = sys.argv[2], pathlib.Path(sys.argv[3])
if not pat: sys.exit(10 if not lines else 0)
rx = re.compile(pat)
kept = [l for l in lines if rx.search(l)]
if not kept: sys.exit(10)
if len(kept) == len(lines): sys.exit(0)
by_file = {}
for l in kept:
    if (m := re.match(r"^([^:]+):(\d+):", l)): by_file.setdefault(m.group(1), set()).add(int(m.group(2)))
if not by_file: sys.exit(0)
chunks = []
for f, lns in sorted(by_file.items()):
    src = pathlib.Path(f).read_text(encoding="utf-8", errors="replace").splitlines()
    chunks.append(f"diff --git a/{f} b/{f}\n--- a/{f}\n+++ b/{f}\n")
    chunks.extend(f"@@ -{ln},0 +{ln},1 @@\n+{src[ln - 1]}\n" for ln in sorted(lns) if 1 <= ln <= len(src))
out_patch.write_text("".join(chunks), encoding="utf-8")
pathlib.Path(sys.argv[1]).write_text("\n".join(kept) + "\n", encoding="utf-8")
sys.exit(20)
PY
        if (( filter_rc == 10 )); then printf 'MUTANTS: SKIP (0 matching mutants)\n'
        elif (( filter_rc == 20 )); then mut_args=(--in-diff "$filtered_diff" --re "$mutants_filter")
        elif (( filter_rc != 0 )); then exit "$filter_rc"; fi
        if (( filter_rc != 10 )); then
            if (( mutants_list )); then cat "$list_out"
            else
                mut_dir=$(mktemp -d /var/tmp/fosi-c3-mutants.XXXXXX); mkdir -p -- "$target_dir"
                if ! dirty_crates_for_diff "$local_diff" >"$dirty_stamp" 2>/dev/null || [[ ! -s "$dirty_stamp" ]]; then
                    find "$repo_root/crates" -mindepth 1 -maxdepth 1 -type d -printf '%f\n' | sort -u > "$dirty_stamp"
                fi
                run_step "mutants-diff" env TMPDIR="$mut_dir" CARGO_TARGET_DIR="$target_dir" CARGO_NET_OFFLINE=true \
                    cargo mutants "${mut_args[@]}" --output "$mut_dir" --copy-target=false --copy-vcs=false --timeout 60
                clean_dirty_pkgs
            fi
        fi
        rm -f -- "$filtered_diff" "$list_out"; filtered_diff=""; list_out=""
    fi
    [[ -n "$diff_file" ]] && { rm -f -- "$diff_file"; diff_file=""; }
fi
printf 'VERIFY_RUST: PASS\n'
