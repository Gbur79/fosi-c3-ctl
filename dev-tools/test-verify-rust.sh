#!/usr/bin/env bash
# Regression tests for verify-rust.sh and lint-universalism.sh (temp fixtures, zero personal strings).
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
verify_sh="$script_dir/verify-rust.sh"
lint_sh="$script_dir/lint-universalism.sh"
tmp=$(mktemp -d /tmp/fosi-verify-test.XXXXXX)
trap 'rm -rf -- "$tmp"' EXIT

PASS=0; FAIL=0
ok() { PASS=$((PASS + 1)); }
bad() { FAIL=$((FAIL + 1)); printf 'FAIL %s: %s\n' "$1" "$2" >&2; }
check_rc() {
    local name="$1" want="$2"; shift 2
    local out rc=0
    out=$("$@" 2>&1) || rc=$?
    (( rc == want )) && ok || bad "$name" "want rc=$want got rc=$rc out=$out"
}
init_repo() {
    local d="$1"
    mkdir -p "$d/crates/fosi-a/src" "$d/crates/fosi-b/src" "$d/dev-tools"
    git -C "$d" init -q
    git -C "$d" config user.email "t@example.invalid"
    git -C "$d" config user.name "Test"
    printf '[workspace]\nmembers = ["crates/fosi-a", "crates/fosi-b"]\n[workspace.package]\nversion = "0.1.0"\n' > "$d/Cargo.toml"
    printf '[package]\nname = "fosi-a"\nversion.workspace = true\nedition = "2024"\n' > "$d/crates/fosi-a/Cargo.toml"
    printf '[package]\nname = "fosi-b"\nversion.workspace = true\nedition = "2024"\n' > "$d/crates/fosi-b/Cargo.toml"
    printf 'pub fn a() -> i32 {\n    1\n}\n' > "$d/crates/fosi-a/src/lib.rs"
    printf 'pub fn b() -> i32 {\n    2\n}\n' > "$d/crates/fosi-b/src/lib.rs"
    cp "$verify_sh" "$lint_sh" "$d/dev-tools/"
    git -C "$d" add . && git -C "$d" commit -qm init
}

# 1. Invalid flags exit 2
check_rc "unknown_arg" 2 bash "$verify_sh" --nope
check_rc "missing_diff_file" 2 bash "$verify_sh" --diff-file "$tmp/missing.patch"
check_rc "base_and_diff_file" 2 bash "$verify_sh" --base HEAD --diff-file "$verify_sh"
check_rc "bad_timeout" 2 env FOSI_TEST_TIMEOUT_SECS=0 bash "$verify_sh" --mutants-list

# 2. Stub cargo: --mutants-list implies mutants_only + --skip-footprint alias + empty diff skip
mkdir -p "$tmp/bin"
cat > "$tmp/bin/cargo" <<'EOF'
#!/usr/bin/env bash
[[ -n "${CARGO_LOG:-}" ]] && printf '%s\n' "$*" >> "$CARGO_LOG"
case "${1:-}" in
    mutants) [[ "${2:-}" == "--list" ]] && { printf 'stub_listed\n'; exit 0; }; exit 0 ;;
    clean) exit 0 ;;
    metadata) printf '%s\n' '{"packages":[{"name":"fosi-a","dependencies":[]},{"name":"fosi-b","dependencies":[{"name":"fosi-a"}]}]}'; exit 0 ;;
    *) printf 'UNEXPECTED_CARGO_CALL:%s\n' "$*" >&2; exit 99 ;;
esac
EOF
chmod +x "$tmp/bin/cargo"
printf 'diff --git a/crates/fosi-b/src/lib.rs b/crates/fosi-b/src/lib.rs\n--- a/crates/fosi-b/src/lib.rs\n+++ b/crates/fosi-b/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n' > "$tmp/leaf.patch"
out=$(PATH="$tmp/bin:$PATH" bash "$verify_sh" --skip-footprint --mutants-list --diff-file "$tmp/leaf.patch" 2>&1)
[[ "$out" == *"stub_listed"* && "$out" == *"VERIFY_RUST: PASS"* && "$out" != *"UNEXPECTED_CARGO_CALL"* ]] && ok || bad "mutants_list_skip_fp" "$out"
: > "$tmp/empty.patch"
out=$(PATH="$tmp/bin:$PATH" bash "$verify_sh" --mutants-only --diff-file "$tmp/empty.patch" 2>&1)
[[ "$out" == *"MUTANTS: SKIP (empty diff)"* && "$out" == *"VERIFY_RUST: PASS"* ]] && ok || bad "empty_diff_skip" "$out"

# 2b. Zero matching mutants skip + leaked delete-field narrowing (cargo-mutants 27.1.0 --re workaround)
r1="$tmp/repo_mut"; init_repo "$r1"; : > "$tmp/cargo.log"
mkdir -p "$tmp/bin2"
cat > "$tmp/bin2/cargo" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "mutants" && "${2:-}" == "--list" ]]; then
    [[ -n "${STUB_LIST:-}" ]] && printf '%b' "$STUB_LIST"; exit 0
fi
[[ "${1:-}" == "metadata" ]] && { printf '%s\n' '{"packages":[{"name":"fosi-a","dependencies":[]},{"name":"fosi-b","dependencies":[]}]}'; exit 0; }
exit 0
EOF
chmod +x "$tmp/bin2/cargo"
out=$(PATH="$tmp/bin2:$PATH" STUB_LIST="" bash "$r1/dev-tools/verify-rust.sh" --mutants-only --diff-file "$tmp/leaf.patch" 2>&1)
[[ "$out" == *"MUTANTS: SKIP (0 matching mutants)"* && "$out" == *"VERIFY_RUST: PASS"* ]] && ok || bad "zero_matching_mutants_skip" "$out"
out=$(PATH="$tmp/bin2:$PATH" STUB_LIST="crates/fosi-b/src/lib.rs:1:1: delete field foo in leaked\ncrates/fosi-b/src/lib.rs:2:1: replace target_fn with ()\n" bash "$r1/dev-tools/verify-rust.sh" --mutants-list --mutants-filter "target_fn" --diff-file "$tmp/leaf.patch" 2>&1)
[[ "$out" == *"replace target_fn"* && "$out" != *"delete field foo"* ]] && ok || bad "filter_drops_leaked_delete_field" "$out"

# 3. Scoped .fosi-mutants-dirty cleanup (leaf crate fosi-b only, not fosi-a)
PATH="$tmp/bin:$PATH" CARGO_LOG="$tmp/cargo.log" CARGO_TARGET_DIR="$tmp/tgt" bash "$r1/dev-tools/verify-rust.sh" --mutants-only --diff-file "$tmp/leaf.patch" >/dev/null 2>&1
grep -q 'clean.*-p fosi-b' "$tmp/cargo.log" && ! grep -q 'clean.*-p fosi-a' "$tmp/cargo.log" && ok || bad "scoped_dirty_cleanup" "$(cat "$tmp/cargo.log")"

# 4. Untracked .rs inclusion + real cargo mutants --in-diff --list compatibility [D-03]
printf 'pub mod extra;\npub fn b() -> i32 {\n    2\n}\n' > "$r1/crates/fosi-b/src/lib.rs"
git -C "$r1" add crates/fosi-b/src/lib.rs && git -C "$r1" commit -qm mod_extra
printf 'pub fn extra(x: i32) -> i32 { x + 1 }\n' > "$r1/crates/fosi-b/src/extra.rs"
printf 'pub fn skip() {}\n' > "$r1/crates/fosi-b/src/skip.rs.orig"
out=$(NO_COLOR=1 CARGO_TERM_COLOR=never bash "$r1/dev-tools/verify-rust.sh" --mutants-list 2>&1)
[[ "$out" == *"extra.rs"* && "$out" == *"replace extra"* && "$out" != *"skip.rs.orig"* ]] && ok || bad "untracked_mutants_list" "$out"

# 5. Quiet-mode failure log preservation + dynamic shellcheck discovery (SC2034 warning)
printf '#!/usr/bin/env bash\nunused_var="x"\n' > "$r1/dev-tools/bad-dynamic.sh"
out=""; rc=0
out=$(bash "$r1/dev-tools/verify-rust.sh" -q 2>&1) || rc=$?
logpath=$(printf '%s\n' "$out" | sed -n 's/.*see \(\/tmp\/fosi-c3-verify\.[^ ]*\.log\).*/\1/p')
if (( rc == 1 )) && [[ "$out" == *"VERIFY_RUST: FAIL (shellcheck)"* && -n "$logpath" && -f "$logpath" ]]; then
    grep -q "bad-dynamic.sh" "$logpath" && ok || bad "dynamic_shellcheck_log" "$(cat "$logpath")"
    rm -f -- "$logpath"
else bad "quiet_fail_log_preserved" "rc=$rc out=$out"; fi
rm -f "$r1/dev-tools/bad-dynamic.sh"

# 5b. Quiet-mode packaging failure must never be swallowed by check_packaging
mkdir -p "$r1/packaging" "$tmp/bin-fail"
printf 'SUBSYSTEM=="hidraw"\n' > "$r1/packaging/99-test.rules"
printf '#!/usr/bin/env bash\nexit 1\n' > "$tmp/bin-fail/udevadm" && chmod +x "$tmp/bin-fail/udevadm"
out=""; rc=0; out=$(PATH="$tmp/bin-fail:$PATH" bash "$r1/dev-tools/verify-rust.sh" -q 2>&1) || rc=$?
logpath=$(printf '%s\n' "$out" | sed -n 's/.*see \(\/tmp\/fosi-c3-verify\.[^ ]*\.log\).*/\1/p')
(( rc == 1 )) && [[ "$out" == *"VERIFY_RUST: FAIL (packaging)"* ]] && ok || bad "packaging_quiet_fail" "rc=$rc out=$out"
[[ -n "$logpath" ]] && rm -f -- "$logpath"; rm -rf -- "$r1/packaging"

# 6. lint-universalism.sh positive & negative fixtures (zero personal literals)
r2="$tmp/repo_lint"; init_repo "$r2"
check_rc "lint_clean_pass" 0 bash "$lint_sh" --root "$r2" -q
syn_home="/ho""me/alice/file.txt"
printf 'let p = "%s";\n' "$syn_home" > "$r2/crates/fosi-a/src/lib.rs"
check_rc "lint_opsec_path_fail" 1 bash "$lint_sh" --root "$r2" -q
printf 'pub fn a() -> i32 { 1 }\n#[cfg(test)]\nmod tests {\n  fn t() { let _ = "%s"; }\n}\n' "$syn_home" > "$r2/crates/fosi-a/src/lib.rs"
check_rc "lint_cfg_test_skip_pass" 0 bash "$lint_sh" --root "$r2" -q
printf 'let p = "%s"; // fosi-lint:allow opsec-path\n' "$syn_home" > "$r2/crates/fosi-a/src/lib.rs"
check_rc "lint_allow_comment_pass" 0 bash "$lint_sh" --root "$r2" -q
printf 'pub fn a() -> i32 { 1 }\n' > "$r2/crates/fosi-a/src/lib.rs"
printf 'secret\n' > "$r2/AUDIT_MATRIX.md"; git -C "$r2" add AUDIT_MATRIX.md
check_rc "lint_opsec_file_fail" 1 bash "$lint_sh" --root "$r2" -q
git -C "$r2" rm -qf AUDIT_MATRIX.md
printf '[package]\nname="fosi-a"\nversion="9.9.9"\n' > "$r2/crates/fosi-a/Cargo.toml"
check_rc "lint_version_sync_fail" 1 bash "$lint_sh" --root "$r2" -q
r3="$tmp/repo_strict"; init_repo "$r3"; mkdir -p "$r3/crates/fosi-c3-core/src/bin" "$r3/crates/fosi-c3-gui/src"
for case in \
    'usr_bin_fail:1:pub fn x() { let _ = "/usr/bin/wpctl"; }' \
    'usr_bin_allow:0:pub fn x() { let _ = "/usr/bin/wpctl"; } // fosi-lint:allow hardcoded-usr-bin' \
    'unsafe_fail:1:pub fn x() { unsafe { let _ = 1; } }' \
    'unsafe_pass:0:pub fn x() {\n // SAFETY: test\n unsafe { let _ = 1; }\n}' \
    'sys_proc_fail:1:pub fn x() { let _ = "/sys/class/hidraw"; }' \
    'sys_proc_doc_pass:0:/// reads /proc/asound\npub fn x() {}'; do
    name="${case%%:*}"; rest="${case#*:}"; want="${rest%%:*}"; body="${rest#*:}"
    printf '%b\n' "$body" > "$r3/crates/fosi-c3-core/src/lib.rs"
    check_rc "lint_$name" "$want" bash "$lint_sh" --root "$r3" -q
done
printf 'fn main() {}\n' > "$r3/crates/fosi-c3-gui/src/main.rs"
check_rc "lint_zero_root_fail" 1 bash "$lint_sh" --root "$r3" -q
printf 'fn main() { let _ = check_not_root(1000); }\n' > "$r3/crates/fosi-c3-gui/src/main.rs"
check_rc "lint_zero_root_pass" 0 bash "$lint_sh" --root "$r3" -q

(( FAIL == 0 )) || { printf 'FAIL %d/%d\n' "$PASS" "$((PASS + FAIL))" >&2; exit 1; }
printf 'PASS %d/%d\n' "$PASS" "$((PASS + FAIL))"
