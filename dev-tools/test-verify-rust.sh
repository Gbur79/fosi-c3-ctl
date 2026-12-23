#!/usr/bin/env bash
# Regression tests for verify-rust.sh and lint-universalism.sh (temp fixtures, zero personal strings).
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
verify_sh="$script_dir/verify-rust.sh"
lint_sh="$script_dir/lint-universalism.sh"
tmp=$(mktemp -d /tmp/fosi-verify-test.XXXXXX)
trap 'rm -rf -- "$tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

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
rc=0
PATH="$tmp/bin:$PATH" CARGO_LOG="$tmp/cargo.log" CARGO_TARGET_DIR="$tmp/tgt" bash "$r1/dev-tools/verify-rust.sh" --mutants-only --diff-file "$tmp/leaf.patch" >/dev/null 2>&1 || rc=$?
(( rc == 0 )) && grep -q 'clean.*-p fosi-b' "$tmp/cargo.log" && ! grep -q 'clean.*-p fosi-a' "$tmp/cargo.log" && ok || bad "scoped_dirty_cleanup" "rc=$rc log=$(cat "$tmp/cargo.log")"

# 3b. Non-quiet --mutants-list must not leak /tmp/fosi-c3-verify.*.log
before_logs=$(find /tmp -maxdepth 1 -name 'fosi-c3-verify.*.log' | sort)
PATH="$tmp/bin:$PATH" bash "$verify_sh" --mutants-list --diff-file "$tmp/empty.patch" >/dev/null 2>&1
after_logs=$(find /tmp -maxdepth 1 -name 'fosi-c3-verify.*.log' | sort)
[[ "$before_logs" == "$after_logs" ]] && ok || bad "no_nonquiet_log_leak" "leaked log in /tmp"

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

# 7. lint-universalism.sh non-git root fails cleanly (no traceback)
mkdir -p "$tmp/nogit"
out=""; rc=0; out=$(bash "$lint_sh" --root "$tmp/nogit" -q 2>&1) || rc=$?
(( rc == 1 )) && [[ "$out" == *"LINT_UNIVERSALISM: FAIL"* && "$out" != *"Traceback"* ]] && ok || bad "lint_nogit_clean_fail" "rc=$rc out=$out"

# 8. install-local.sh --uninstall / --dry-run / symlink-log hardening (isolated HOME)
install_sh="$script_dir/install-local.sh"
if [[ -f "$install_sh" ]]; then
    ih="$tmp/home"; istate="$ih/.local/state/fosi-c3"; icfg="$ih/.config/fosi-c3"
    mkdir -p "$ih/.local/bin" "$ih/.local/share/applications" "$ih/.config/autostart" "$ih/Desktop" \
        "$ih/.local/share/icons/hicolor/scalable/apps" "$istate" "$icfg"
    : > "$ih/.local/bin/fosi-c3"; : > "$ih/.local/bin/fosi-c3-tray"; : > "$ih/.local/bin/fosi-c3-gui"
    : > "$ih/.local/bin/fosi-c3-unrelated"
    : > "$ih/.local/share/applications/fosi-c3-gui.desktop"
    : > "$ih/.config/autostart/fosi-c3-tray.desktop"
    : > "$ih/Desktop/fosi-c3-gui.desktop"
    : > "$ih/.local/share/icons/hicolor/scalable/apps/fosi-c3-gui.svg"
    : > "$icfg/profiles.toml"; : > "$istate/work_snapshot.json"
    check_rc "install_uninstall_conflict" 2 env HOME="$ih" XDG_CONFIG_HOME="$ih/.config" bash "$install_sh" --uninstall --autostart
    out=""; rc=0; out=$(env HOME="$ih" XDG_CONFIG_HOME="$ih/.config" XDG_STATE_HOME="$ih/.local/state" bash "$install_sh" --uninstall --dry-run 2>&1) || rc=$?
    (( rc == 0 )) && [[ "$out" == *"DRY-RUN: rm -f"* && "$out" == *"UNINSTALL_LOCAL: PASS"* && -f "$ih/.local/bin/fosi-c3-gui" ]] && ok || bad "install_uninstall_dry_run" "rc=$rc out=$out"
    out=""; rc=0; out=$(env HOME="$ih" XDG_CONFIG_HOME="$ih/.config" XDG_STATE_HOME="$ih/.local/state" bash "$install_sh" --uninstall 2>&1) || rc=$?
    (( rc == 0 )) && [[ ! -e "$ih/.local/bin/fosi-c3-gui" && ! -e "$ih/.config/autostart/fosi-c3-tray.desktop" && ! -e "$ih/Desktop/fosi-c3-gui.desktop" && ! -e "$ih/.local/share/icons/hicolor/scalable/apps/fosi-c3-gui.svg" && -f "$ih/.local/bin/fosi-c3-unrelated" && -f "$icfg/profiles.toml" && -f "$istate/work_snapshot.json" ]] && ok || bad "install_uninstall_real" "rc=$rc out=$out"
    # Custom absolute XDG_CONFIG_HOME respected; relative/root falls back to HOME/.config
    mkdir -p "$tmp/altcfg/autostart" && : > "$tmp/altcfg/autostart/fosi-c3-tray.desktop"
    out=""; rc=0; out=$(env HOME="$ih" XDG_CONFIG_HOME="$tmp/altcfg" XDG_STATE_HOME="$ih/.local/state" bash "$install_sh" --uninstall --dry-run 2>&1) || rc=$?
    (( rc == 0 )) && [[ "$out" == *"$tmp/altcfg/autostart/fosi-c3-tray.desktop"* ]] && ok || bad "install_xdg_config_custom" "rc=$rc out=$out"
    mkdir -p "$ih/.config/autostart" && : > "$ih/.config/autostart/fosi-c3-tray.desktop"
    out=""; rc=0; out=$(env HOME="$ih" XDG_CONFIG_HOME="rel/cfg" XDG_STATE_HOME="$ih/.local/state" bash "$install_sh" --uninstall --dry-run 2>&1) || rc=$?
    (( rc == 0 )) && [[ "$out" == *"$ih/.config/autostart/fosi-c3-tray.desktop"* && "$out" != *"rel/cfg"* ]] && ok || bad "install_xdg_config_rel_fallback" "rc=$rc out=$out"
    out=""; rc=0; out=$(env HOME="$ih" XDG_CONFIG_HOME="/" XDG_STATE_HOME="$ih/.local/state" bash "$install_sh" --uninstall --dry-run 2>&1) || rc=$?
    (( rc == 0 )) && [[ "$out" == *"$ih/.config/autostart/fosi-c3-tray.desktop"* ]] && ok || bad "install_xdg_config_root_fallback" "rc=$rc out=$out"
    rm -f "$ih/.config/autostart/fosi-c3-tray.desktop"
    # Restart dry-run must point to XDG state dir, never /tmp
    out=""; rc=0; out=$(env HOME="$ih" XDG_STATE_HOME="$ih/.local/state" bash "$install_sh" --skip-build --restart --dry-run 2>&1) || rc=$?
    (( rc == 0 )) && [[ "$out" == *"$istate/fosi-c3-tray.log"* && "$out" != *"/tmp/fosi-c3-"* ]] && ok || bad "install_restart_log_dir" "rc=$rc out=$out"
    # Isolated --restart positive (0700 dir, 0600 log, setsid -f) + symlink log/dir rejection (stub pkill/pgrep/ldd)
    mkdir -p "$tmp/fakerepo/dev-tools" "$tmp/fakerepo/packaging" "$tmp/fakerepo/target/release" \
        "$tmp/okstate/fosi-c3" "$tmp/slinkstate/fosi-c3" "$tmp/fakebin"
    chmod 755 "$tmp/okstate/fosi-c3"
    cp "$install_sh" "$tmp/fakerepo/dev-tools/"
    : > "$tmp/fakerepo/packaging/fosi-c3-gui.svg"
    printf '#!/usr/bin/env bash\nprintf "HELLO_TRAY\\n"\n' > "$tmp/fakerepo/target/release/fosi-c3-tray"
    printf '#!/usr/bin/env bash\nprintf "HELLO_GUI\\n"\n' > "$tmp/fakerepo/target/release/fosi-c3-gui"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$tmp/fakerepo/target/release/fosi-c3"
    chmod +x "$tmp/fakerepo/target/release/"fosi-c3*
    printf '#!/usr/bin/env bash\nexit 0\n' > "$tmp/fakebin/ldd"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$tmp/fakebin/pkill"
    printf '#!/usr/bin/env bash\nexit 1\n' > "$tmp/fakebin/pgrep"
    printf '#!/usr/bin/env bash\nout=""\nwhile (( $# > 0 )); do [[ "$1" == "-o" ]] && { out="$2"; shift 2; continue; }; shift; done\n[[ -n "$out" ]] && : > "$out"\n' > "$tmp/fakebin/rsvg-convert"
    chmod +x "$tmp/fakebin/ldd" "$tmp/fakebin/pkill" "$tmp/fakebin/pgrep" "$tmp/fakebin/rsvg-convert"
    out=""; rc=0; out=$(PATH="$tmp/fakebin:$PATH" HOME="$ih" XDG_CONFIG_HOME="$ih/.config" XDG_STATE_HOME="$tmp/okstate" bash "$tmp/fakerepo/dev-tools/install-local.sh" --skip-build --restart 2>&1) || rc=$?
    for _ in $(seq 1 20); do [[ -s "$tmp/okstate/fosi-c3/fosi-c3-tray.log" && -s "$tmp/okstate/fosi-c3/fosi-c3-gui.log" ]] && break; sleep 0.05; done
    dir_mode=$(stat -c '%a' "$tmp/okstate/fosi-c3")
    log_mode=$(stat -c '%a' "$tmp/okstate/fosi-c3/fosi-c3-tray.log" 2>/dev/null || printf 'missing')
    (( rc == 0 )) && [[ "$dir_mode" == "700" && "$log_mode" == "600" ]] && grep -q "HELLO_TRAY" "$tmp/okstate/fosi-c3/fosi-c3-tray.log" && grep -q "HELLO_GUI" "$tmp/okstate/fosi-c3/fosi-c3-gui.log" && ok || bad "install_restart_secure_log" "rc=$rc dir=$dir_mode log=$log_mode out=$out"
    ln -s "$tmp/victim.log" "$tmp/slinkstate/fosi-c3/fosi-c3-tray.log"
    out=""; rc=0; out=$(PATH="$tmp/fakebin:$PATH" HOME="$ih" XDG_CONFIG_HOME="$ih/.config" XDG_STATE_HOME="$tmp/slinkstate" bash "$tmp/fakerepo/dev-tools/install-local.sh" --skip-build --restart 2>&1) || rc=$?
    (( rc != 0 )) && [[ "$out" == *"unsafe log file"* && ! -e "$tmp/victim.log" ]] && ok || bad "install_reject_symlink_log" "rc=$rc out=$out"
    mkdir -p "$tmp/slinkparent" && ln -s "$tmp/okstate/fosi-c3" "$tmp/slinkparent/fosi-c3"
    out=""; rc=0; out=$(PATH="$tmp/fakebin:$PATH" HOME="$ih" XDG_CONFIG_HOME="$ih/.config" XDG_STATE_HOME="$tmp/slinkparent" bash "$tmp/fakerepo/dev-tools/install-local.sh" --skip-build --restart 2>&1) || rc=$?
    (( rc != 0 )) && [[ "$out" == *"unsafe or inaccessible log dir"* ]] && ok || bad "install_reject_symlink_dir" "rc=$rc out=$out"
    mkdir -p "$tmp/fifostate/fosi-c3" && mkfifo "$tmp/fifostate/fosi-c3/fosi-c3-tray.log"
    out=""; rc=0; out=$(PATH="$tmp/fakebin:$PATH" HOME="$ih" XDG_CONFIG_HOME="$ih/.config" XDG_STATE_HOME="$tmp/fifostate" bash "$tmp/fakerepo/dev-tools/install-local.sh" --skip-build --restart 2>&1) || rc=$?
    (( rc != 0 )) && [[ "$out" == *"unsafe log file"* ]] && ok || bad "install_reject_fifo_log" "rc=$rc out=$out"
fi

# 9. hid-capture.py & hid-probe.py security / NO-OTA-COLLISION-001 checks
cap_py="$script_dir/hid-capture.py"
probe_py="$script_dir/hid-probe.py"
if [[ -f "$cap_py" ]]; then
    check_rc "cap_bad_minutes" 2 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$cap_py" "$tmp/cap.log" 0
    ln -s "$tmp/cap_target.log" "$tmp/cap_sym.log"
    check_rc "cap_reject_symlink_log" 1 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$cap_py" "$tmp/cap_sym.log" 1
    mkfifo "$tmp/cap_fifo.log"
    check_rc "cap_reject_fifo_log" 1 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$cap_py" "$tmp/cap_fifo.log" 1
    out=""; rc=0
    out=$(PYTHONDONTWRITEBYTECODE=1 python3 -B - "$script_dir" <<'PY' 2>&1
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("hid_capture", pathlib.Path(sys.argv[1]) / "hid-capture.py")
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
assert "[BLOCKED_OTA_CMD:167]" in m.format_report(bytes([0x01, 0x77, 167, 0]), 1)
assert "[BLOCKED_OTA_CMD:168]" in m.format_report(bytes([0x01, 0x77, 168, 0]), 1)
assert "BLOCKED_OTA_CMD" not in m.format_report(bytes([0x01, 0x77, 151, 0]), 1)
print("OK")
PY
    ) || rc=$?
    (( rc == 0 )) && [[ "$out" == "OK" ]] && ok || bad "cap_ota_tag" "rc=$rc out=$out"
fi
if [[ -f "$probe_py" ]]; then
    check_rc "probe_block_ota_167" 1 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$probe_py" get 167
    check_rc "probe_block_ota_168" 1 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$probe_py" get 168
    check_rc "probe_block_write_cmd" 1 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$probe_py" get 147 00
    check_rc "probe_bad_hex_byte" 1 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$probe_py" get 151 100
    check_rc "probe_invalid_device_path" 1 env PYTHONDONTWRITEBYTECODE=1 python3 -B "$probe_py" --device /dev/null get 151
    ln -s "$tmp/snap_target.json" "$tmp/snap_sym.json"
    out=""; rc=0
    out=$(PYTHONDONTWRITEBYTECODE=1 python3 -B - "$script_dir" "$tmp" <<'PY' 2>&1
import importlib.util, os, pathlib, sys
spec = importlib.util.spec_from_file_location("hid_probe", pathlib.Path(sys.argv[1]) / "hid-probe.py")
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
tmp = pathlib.Path(sys.argv[2])
try:
    m.validate_cmd_and_payload(167, b"")
    raise AssertionError("167 not blocked")
except ValueError as e:
    assert "NO-OTA-COLLISION-001" in str(e)
try:
    m.validate_cmd_and_payload(151, b"\x00" * 62)
    raise AssertionError("62B payload not blocked")
except ValueError:
    pass
try:
    m.write_json_atomic_safe(str(tmp / "snap_sym.json"), {"a": 1})
    raise AssertionError("symlink output not blocked")
except OSError:
    pass
bad_rt = tmp / "rt_link"
real_rt = tmp / "rt_real"
real_rt.mkdir(mode=0o700)
bad_rt.symlink_to(real_rt)
os.environ["XDG_RUNTIME_DIR"] = str(bad_rt)
try:
    m.with_device("/dev/hidraw0", lambda _fd: None)
    raise AssertionError("symlink runtime dir not blocked")
except OSError:
    pass
print("OK")
PY
    ) || rc=$?
    (( rc == 0 )) && [[ "$out" == "OK" ]] && ok || bad "probe_guards" "rc=$rc out=$out"
fi

(( FAIL == 0 )) || { printf 'FAIL %d (passed %d/%d)\n' "$FAIL" "$PASS" "$((PASS + FAIL))" >&2; exit 1; }
printf 'PASS %d/%d\n' "$PASS" "$((PASS + FAIL))"
