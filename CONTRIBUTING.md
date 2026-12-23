# Contributing to fosi-c3-ctl

Thank you for contributing to `fosi-c3-ctl`. Keep changes minimal, tested offline, and aligned with the project's safety and privacy invariants.

## Prerequisites

- Linux with `pkg-config`, `fontconfig`, `wayland`, `x11`, and `xkbcommon` development headers
- Rust stable toolchain (edition 2024, `rust-version = "1.85"`) with `rustfmt` and `clippy`
- `shellcheck` and `python3` (required by `dev-tools/verify-rust.sh`)
- Optional (required under `--strict-tools` / CI): `udevadm`, `desktop-file-validate`, `cargo-deny`, `cargo-mutants`
- Optional coverage: `cargo-llvm-cov` with system `llvm-cov` and `llvm-profdata`

## Verification Commands

Run the full verification gate before opening a pull request:

```bash
./dev-tools/verify-rust.sh --strict-tools --zero-gl --deny
./dev-tools/test-verify-rust.sh
```

> Tip: `.git/hooks/` is local-only (not pushed to GitHub). You can optionally add an executable `.git/hooks/pre-commit` that runs `cargo fmt --check` when staged `*.rs` files are present to catch formatting issues before committing.

Targeted options supported by `dev-tools/verify-rust.sh`:

- `-q` / `--quiet`: concise output; preserves `/tmp/fosi-c3-verify.*.log` on failure
- `--zero-gl`: rebuilds workspace binaries and verifies via `ldd` that no GL/Vulkan/GBM libraries are linked
- `--deny`: runs `cargo deny --offline check licenses bans sources` against `deny.toml`
- `--cov-diff`: runs `cargo llvm-cov` in an isolated `target/llvm-cov` directory for changed crates
- `--mutants-diff`: runs `cargo mutants --in-diff` (including untracked `.rs` files) in `/var/tmp`
- `./dev-tools/check-deps.sh`: online check (`cargo update --dry-run` + `cargo audit`)

## Workspace Lints & Code Conventions

- **Formatting & Clippy:** `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`. Workspace lints deny `dbg!`, `todo!`, and `unimplemented!`, and warn on `unwrap_used` in production code (allowed in tests via `clippy.toml`).
- **Subprocess Execution:** Direct `std::process::Command::new` is disallowed by `clippy.toml`. Route external tools through `fosi_c3_core::exec::{new_std_command, run_capture_timeout, run_capture_timeout_ext}` (allowlisted bare basenames, sanitized `PATH`, `LC_ALL=C`, bounded `timeout -k`) or `new_self_command` for verified self/sibling binaries.
- **Unsafe Code:** Avoid `unsafe` whenever safe Rust suffices. Every `unsafe` block requires an adjacent `// SAFETY:` justification comment.
- **Pure Core Modules:** Modules under `crates/fosi-c3-core/src/*.rs` must remain unit-testable via `*_at(root: &Path)` helpers without reading live `/sys` or `/proc` directly.
- **Version Sync:** Keep `[workspace.package].version` in `Cargo.toml` synchronized across member crates and release metadata.

## Runtime & Safety Invariants

- **Zero-GL GUI:** `fosi-c3-gui` uses the Slint software renderer exclusively; never enable GL/Vulkan/GBM backends or features.
- **Zero-Root Execution:** `fosi-c3-gui` and `fosi-c3-tray` refuse to run as `euid=0` because root breaks user PipeWire/D-Bus/Wayland sessions. The `fosi-c3` CLI warns when run as root so users can run diagnostics before installing `packaging/65-fosi-c3-uaccess.rules`.
- **Hardware Safety:** Preserve ear-safety volume jump limits, safe-drop (`panic`) defaults, and UAC mode-switch mute guards. Never add DAC firmware-flashing or DFU commands.
- **IPC, Process & Subprocess Hygiene:** Keep runtime locks and atomic stamp files symlink-safe (`O_NOFOLLOW | O_CLOEXEC`, `is_file() && uid == euid`, `create_new` for stamp temps), open `/dev/hidrawN` with `O_CLOEXEC`, retain `StampWatcherHandle` for clean shutdown, reap spawned children non-blockingly, escape `_` (`__`) in dynamic DBusMenu labels, and bound external subprocesses (`pw-record`/`pw-play`, PipeWire/ALSA, `curl`, `git`, `cargo`, `sha256sum`, `ldd`) with `timeout -k`.
- **No Personal Data / OPSEC:** Never commit hardcoded home directory paths, local IP addresses, hostnames, hardware serials, or internal planning/audit documents. `dev-tools/lint-universalism.sh` enforces these rules automatically.

## Testing Guidelines

- All unit and regression tests must run offline without requiring a physical Fosi Audio C3, live D-Bus session, or PipeWire daemon.
- Headless Slint tests must call `let _ = slint::platform::set_platform(...)` per thread using `MinimalSoftwareWindow` (Slint stores its context in `thread_local!`; do not wrap it in a process-wide `Once`).
- Entrypoint binaries (`fosi-c3`, `fosi-c3-gui`, `fosi-c3-tray`) must cover argument parsing, state binding, menu/action wiring, busy guards, and root checks.
- Keep `dev-tools/` compact and covered by `dev-tools/test-verify-rust.sh`.

## Pull Requests

1. Keep changes scoped and focused; avoid bundling unrelated refactors with behavioral fixes.
2. Do not modify `Cargo.lock` manually; sync dependencies through Cargo and ensure `deny.toml` remains passing.
3. Verify `ci.yml` checks pass locally (`verify-rust.sh --strict-tools --zero-gl --deny` and `test-verify-rust.sh`).
