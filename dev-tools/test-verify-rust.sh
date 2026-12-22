#!/usr/bin/env bash
# Fast regression tests for dev-tools/verify-rust.sh CLI parsing and --mutants-list behavior.
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
verify_sh="$script_dir/verify-rust.sh"
tmp=$(mktemp -d /tmp/fosi-verify-test.XXXXXX)
trap 'rm -rf -- "$tmp"' EXIT

PASS=0
FAIL=0
check_rc() {
    local name="$1" want="$2"; shift 2
    local out rc=0
    out=$("$@" 2>&1) || rc=$?
    if (( rc == want )); then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
        printf 'FAIL %s: want rc=%d got rc=%d out=%s\n' "$name" "$want" "$rc" "$out" >&2
    fi
}

# 1. Invalid flags must exit 2
check_rc "unknown_arg_exits_2" 2 bash "$verify_sh" --nope
check_rc "missing_diff_file_exits_2" 2 bash "$verify_sh" --diff-file "$tmp/missing.patch"
check_rc "base_and_diff_file_exit_2" 2 bash "$verify_sh" --base HEAD --diff-file "$verify_sh"
check_rc "bad_timeout_exits_2" 2 env FOSI_TEST_TIMEOUT_SECS=0 bash "$verify_sh" --mutants-list

# 2. --mutants-list must imply mutants_only=1 (never invokes fmt/clippy/test/shellcheck)
mkdir -p "$tmp/bin"
cat > "$tmp/bin/cargo" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "mutants" && "${2:-}" == "--list" ]]; then
    printf 'stub_listed\n'
    exit 0
fi
printf 'UNEXPECTED_CARGO_CALL:%s\n' "$*" >&2
exit 99
EOF
chmod +x "$tmp/bin/cargo"
printf 'diff --git a/crates/x/src/lib.rs b/crates/x/src/lib.rs\n--- a/crates/x/src/lib.rs\n+++ b/crates/x/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n' > "$tmp/nonempty.patch"
out=$(PATH="$tmp/bin:$PATH" bash "$verify_sh" --mutants-list --diff-file "$tmp/nonempty.patch" 2>&1)
if [[ "$out" == *"stub_listed"* && "$out" == *"VERIFY_RUST: PASS"* && "$out" != *"UNEXPECTED_CARGO_CALL"* ]]; then
    PASS=$((PASS + 1))
else
    FAIL=$((FAIL + 1))
    printf 'FAIL mutants_list_implies_mutants_only: out=%s\n' "$out" >&2
fi

if (( FAIL > 0 )); then
    printf 'FAIL %d/%d\n' "$PASS" "$((PASS + FAIL))" >&2
    exit 1
fi
printf 'PASS %d/%d\n' "$PASS" "$((PASS + FAIL))"
