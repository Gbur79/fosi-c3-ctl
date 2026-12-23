#!/usr/bin/env bash
# Lean universalism & OPSEC linter for fosi-c3-ctl (strict Phase 2 rules enabled).
set -Eeuo pipefail
IFS=$'\n\t'
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
root=$(cd -- "$script_dir/.." && pwd -P)
quiet=0
while (( $# > 0 )); do
    case "$1" in
        -q|--quiet) quiet=1; shift ;;
        --root) (( $# >= 2 )) || { printf 'Missing dir after --root\n' >&2; exit 2; }; root="$2"; shift 2 ;;
        *) printf 'Unknown arg: %s\n' "$1" >&2; exit 2 ;;
    esac
done
PYTHONDONTWRITEBYTECODE=1 python3 -B - "$root" "$quiet" <<'PY'
import pathlib, re, subprocess, sys
root, quiet, errors = pathlib.Path(sys.argv[1]).resolve(), sys.argv[2] == "1", []
# Split literals so this script never matches its own regexes.
HOME_PATH_RE = re.compile(r"/" + r"home/[a-zA-Z0-9._-]+/")
USR_BIN_RE = re.compile(r'"/' + r'usr/bin/[A-Za-z0-9._-]+')
UNSAFE_RE = re.compile(r"\bunsafe\s*(\{|fn\b)")
SYS_PROC_RE = re.compile(r'"/' + r'(sys|proc)/')
PURE_MOD_RE = re.compile(r"^crates/fosi-c3-core/src/[^/]+\.rs$")
FORBIDDEN_FILE_RE = re.compile(
    r"(^|/)(AUDIT_MATRIX\.md|OBSERVED_ISSUES\.md|DEVELOPMENT_PROPOSALS\.md|"
    r"ROADMAP_STATUS\.md|pending-patches\.md|[^/]+_PLAN\.md|architektura_[^/]*|"
    r"specyfikacja_[^/]*|[^/]+-generator\.py)$|^docs/(BLUEPRINT_|DESIGN_MASTER\.md$|captures/)|"
    r"^dev-tools/[^/]+\.json$"
)
ALLOW_RE = re.compile(r"fosi-lint:allow\s+([a-z0-9_,-]+)")
CFG_TEST_RE = re.compile(r"^\s*#\[\s*cfg\s*\(\s*test\s*\)\s*\]")
WS_VER_RE = re.compile(r'\[workspace\.package\].*?^version\s*=\s*"([^"]+)"', re.S | re.M)
CRATE_VER_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.M)
CRATE_WS_VER_RE = re.compile(r"^version\.workspace\s*=\s*true\b", re.M)
CHANGELOG_VER_RE = re.compile(r"^##\s+\[?v?([0-9]+\.[0-9]+\.[0-9][0-9A-Za-z.+-]*)", re.M)
PKGVER_RE = re.compile(r"^pkgver\s*=\s*([^\s]+)", re.M)
ROOT_BINS = ("crates/fosi-c3-gui/src/main.rs", "crates/fosi-c3-tray/src/main.rs", "crates/fosi-c3-core/src/bin/fosi-c3.rs")

def allowed(line, rule):
    m = ALLOW_RE.search(line)
    return bool(m and rule in m.group(1).split(","))

def iter_prod_lines(text, is_rust):
    pending, depth, in_test = False, 0, False
    for lineno, line in enumerate(text.splitlines(), 1):
        if is_rust:
            code = line.split("//", 1)[0]
            if in_test:
                depth += code.count("{") - code.count("}")
                if depth <= 0:
                    in_test, depth = False, 0
                continue
            if CFG_TEST_RE.match(code) or pending:
                if "{" in code:
                    depth = code.count("{") - code.count("}")
                    pending, in_test = False, depth > 0
                elif CFG_TEST_RE.match(code):
                    pending = True
                elif code.strip().endswith(";"):
                    pending = False
                continue
        yield lineno, line
if not root.is_dir():
    print(f"LINT_UNIVERSALISM: FAIL (root directory not found: {root})", file=sys.stderr)
    sys.exit(1)
try:
    out = subprocess.check_output(
        ["git", "-C", str(root), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        stderr=subprocess.PIPE,
    )
except (subprocess.CalledProcessError, FileNotFoundError) as exc:
    detail = exc.stderr.decode("utf-8", "replace").strip() if isinstance(exc, subprocess.CalledProcessError) and exc.stderr else str(exc)
    print(f"LINT_UNIVERSALISM: FAIL (git ls-files failed: {detail})", file=sys.stderr)
    sys.exit(1)
bin_prod = {}
for rel in (p.decode("utf-8", "surrogateescape") for p in out.split(b"\0") if p):
    if FORBIDDEN_FILE_RE.search(rel):
        errors.append(f"opsec-filename: {rel}")
    path = root / rel
    if not path.is_file() or path.is_symlink() or b"\0" in (raw := path.read_bytes()):
        continue
    is_rs, is_pure, recent, has_root_guard = rel.endswith(".rs"), bool(PURE_MOD_RE.match(rel)), [], False
    for lineno, line in iter_prod_lines(raw.decode("utf-8", "replace"), is_rs):
        if not allowed(line, "opsec-path") and HOME_PATH_RE.search(line):
            errors.append(f"opsec-path: {rel}:{lineno}: hardcoded home path")
        if is_rs:
            code = line.split("//", 1)[0]
            if USR_BIN_RE.search(code) and not allowed(line, "hardcoded-usr-bin"):
                errors.append(f"hardcoded-usr-bin: {rel}:{lineno}")
            if is_pure and SYS_PROC_RE.search(code) and not allowed(line, "pure-sys-proc"):
                errors.append(f"pure-sys-proc: {rel}:{lineno}")
            if UNSAFE_RE.search(code) and not allowed(line, "unsafe-safety") and not any("SAFETY:" in p for p in recent[-2:]):
                errors.append(f"unsafe-safety: {rel}:{lineno}: missing // SAFETY:")
            has_root_guard |= "check_not_root" in code or allowed(line, "zero-root")
            if line.strip():
                recent.append(line)
    if rel in ROOT_BINS:
        bin_prod[rel] = has_root_guard
for rel in ROOT_BINS:
    if rel in bin_prod and not bin_prod[rel]:
        errors.append(f"zero-root: {rel}: missing check_not_root guard")
root_cargo = root / "Cargo.toml"
if root_cargo.is_file() and (m := WS_VER_RE.search(root_cargo.read_text(encoding="utf-8", errors="replace"))):
    ws_ver = m.group(1)
    for cp in sorted((root / "crates").glob("*/Cargo.toml")):
        ct = cp.read_text(encoding="utf-8", errors="replace")
        if not CRATE_WS_VER_RE.search(ct):
            cm = CRATE_VER_RE.search(ct)
            if not cm or cm.group(1) != ws_ver:
                errors.append(f"version-sync: {cp.relative_to(root)} != {ws_ver}")
    for rel_p, rx in (("CHANGELOG.md", CHANGELOG_VER_RE), ("packaging/PKGBUILD", PKGVER_RE)):
        if (fp := root / rel_p).is_file():
            fm = rx.search(fp.read_text(encoding="utf-8", errors="replace"))
            if fm and fm.group(1) != ws_ver:
                errors.append(f"version-sync: {rel_p} ({fm.group(1)}) != {ws_ver}")
if errors:
    print("\n".join(errors) + f"\nLINT_UNIVERSALISM: FAIL ({len(errors)})", file=sys.stderr)
    sys.exit(1)
if not quiet:
    print("LINT_UNIVERSALISM: PASS")
PY
