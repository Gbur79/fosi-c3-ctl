# fosi-c3-ctl

Offline Linux controller for the **Fosi Audio C3** (SPIDER S) USB DAC/amp.
Provides a CLI (`fosi-c3`), system tray (`fosi-c3-tray`), and desktop GUI (`fosi-c3-gui`, Slint software renderer, zero OpenGL dependency).

## Features
- Direct USB/HID control (volume, hardware mic mute `177/178`, output mute `vol mute`, gain, chassis LED, UAC 1.0/2.0 mode switch, FW 1.6+ AI NR, opt-in Mic Monitor/Sidetone, Voice Change, Blast Suppression DRC)
- Hardware 8-band PEQ management, 10-band FPS PEQ (`183..188`, `198/199`), read-only Game Config inspection (`201`), and PipeWire filter-chain export
- Audio Quality Advisor & diagnostics (`fosi-c3 doctor` — double-EQ/NR/AEC conflicts, plugin availability, non-destructive mic readiness)
- Work / Call Mode with snapshot/restore, optional 4-stage Comms Clarity PipeWire filter-chain, and local Profiles (`~/.config/fosi-c3/profiles.toml`)
- Safety guards: hardware volume jump protection, `panic` safe drop (-50 dB), UAC switch mute guard, no DAC firmware flashing
- Non-blocking tray daemon with serialized worker queue, fast-path safe drop, bounded mic-test timeouts, and symlink-safe runtime lock/stamp files
- Local udev rule (`packaging/65-fosi-c3-uaccess.rules`) and desktop entry

## Requirements
- Linux with PipeWire and `hidraw`
- Rust toolchain (edition 2024, `rustc >= 1.85`)
- Optional non-root HID access: install `packaging/65-fosi-c3-uaccess.rules`

## Build & Install
```bash
./dev-tools/install-local.sh --desktop-shortcut
sudo cp packaging/65-fosi-c3-uaccess.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```
To uninstall local binaries/desktop entries without removing `~/.config/fosi-c3/` or `~/.local/state/fosi-c3/`:
```bash
./dev-tools/install-local.sh --uninstall --dry-run
./dev-tools/install-local.sh --uninstall --restart
```

## Work / Call Mode & Profiles
`fosi-c3` provides a snapshot-safe Work / Call workflow alongside Music / Hi-Fi listening and user-managed profiles stored in `~/.config/fosi-c3/profiles.toml` (`0600`, schema v1):

- **Work / Call Mode (`--snapshot`, `--comms-clarity`, `--autoeq <file.txt>`):** Switches safely to UAC 1.0 (`NO-HDMI-BLAST-001` mute guard), enables duplex mic routing, optionally saves your prior setup to `~/.local/state/fosi-c3/work_snapshot.json`, and keeps `AI NR` / `Mic Monitor (Sidetone)` opt-in. With `--comms-clarity` (also available as a 1-click button in GUI Tab 2 and a Checkmark item in Tray via the shared `apply_work_call_comms_clarity_opts_at` SSOT path), it holds a single `RuntimeLock`, disables HW EQ without overwriting `Custom 1`, and writes `61-fosi-c3-comms.conf` **after** switching to UAC 1.0 (4-stage cascade with mono mic hygiene and graceful EQ-only fallback when `lsp-plugins`/`swh-plugins` are not installed). Optional `--autoeq <file.txt>` loads a local AutoEQ/APO profile offline (`O_NOFOLLOW | O_NONBLOCK`, `65_536 B` cap) into Stage 1. GUI and Tray highlight `Work / Call` and `Work / Call + Comms Clarity` mutually exclusively based on `61-fosi-c3-comms.conf`.
- **Music / Hi-Fi Mode (`mode music`):** Removes any stale `61-fosi-c3-comms.conf` post-switch so PipeWire Comms Clarity filters are never left active during Hi-Fi playback.
- **Restore Previous (`mode restore` / GUI & Tray button):** Removes `61-fosi-c3-comms.conf` **before** restoring hardware EQ (preventing `NO-DOUBLE-EQ`), restores your saved UAC mode/gain/EQ slot **without overwriting `Custom 1`**, and warns if any fallback sink was left muted.
- **Profiles (CLI, GUI Tab 2, Tray `Profiles` submenu):** Create, save current hardware state, apply, rename (returning the exact sanitized name), and delete named profiles across UAC 1.0 and UAC 2.0 (with `--json` and `--dry-run` support in CLI).

```bash
fosi-c3 mode work --snapshot --comms-clarity --autoeq /path/to/autoeq.txt
fosi-c3 mode restore
fosi-c3 profile add "Work MMX" --uac 1 --gain low --eq comms --headphone "mmx 330 pro" --mic-mono --mic-hpf 95
fosi-c3 profile list
fosi-c3 profile save "My Listening"
fosi-c3 profile apply "Work MMX"
```

## Quick Start
```bash
fosi-c3 --version
fosi-c3 status
fosi-c3 doctor
fosi-c3 mic-check --secs 2
fosi-c3 panic
```
<img width="885" height="620" alt="image" src="https://github.com/user-attachments/assets/22caab3b-eb7b-43fc-bde1-ba6d731e8b9d" />

<img width="526" height="673" alt="image" src="https://github.com/user-attachments/assets/3685b212-43b3-4e85-8c78-c506bbf60069" />

<img width="432" height="88" alt="image" src="https://github.com/user-attachments/assets/12fcf11b-d789-4476-87b9-9d8cc84588b0" />

## Audit Status (`v0.3.4+`)
- **Audited & Hardened (Priority 1 & Priority 2 complete):**
  - `crates/fosi-c3-core/src/hid.rs` & `proto.rs` (lock & stamp symlink/FIFO/UID guards, `O_NOFOLLOW`/char-device hidraw open, `O_CLOEXEC`, bounded sysfs reads, single-write `Set*` commands, `send_game_mode_once`, `panic_safe_drop`, `set_gain(High)` readback, EQ & FPS PEQ finite/bounds validation, live-verified 15-byte `SET_FPS_EQ_BAND (185)` fix & `SET_GAME_CONFIG (200)` roundtrip, `GameConfig` `57 B` decoder, `C3Client::cycle_drc`, OOB-before-RO slot guard, `ProbeOutcome::Error`, structured `HidError` variants, cancellable `StampWatcherHandle`)
  - `crates/fosi-c3-core/src/update.rs` & `exec.rs` (strict segment-validated release URL allowlist, `O_NOFOLLOW | O_NONBLOCK` bounded `65_536 B` cache + atomic `0600` writes, structured `ReleaseError`/`ReleaseCheckOutcome` with `sanitize_inline` & `short_label()`, strict HTTP trailer & rate-limit/offline/timeout classification, TOCTOU-free `open_regular_nofollow` fd piped to `sha256sum -`, `SHA256SUMS` verifier, `ZERO-GL` symlink guard + `ldd --`, `"cargo"` allowlist closure + `TimeoutExecOpts`/`run_capture_timeout_ext`, timeout-bounded `git`/`cargo` updates with `GIT_TERMINAL_PROMPT=0`, pre-merge `is_valid_git_oid`, honest rollback reporting)
  - `crates/fosi-c3-core/src/profiles.rs`, `peq.rs`, `doctor.rs`, `pipewire_hygiene.rs`, `audio.rs` (atomic `0600` `profiles.toml` & `work_snapshot.json`, sanitized `rename_profile` return, 4-stage Comms Clarity cascade with offline `--autoeq` & graceful plugin fallback, multi-distro `x86_64`/`aarch64` LADSPA/LV2 scanner, mono mic hygiene & virtual source filtering, safe post-switch `61-fosi-c3-comms.conf` lifecycle including `mode music` cleanup, `NO-DOUBLE-EQ`/`DOUBLE-NR`/`DOUBLE-AEC`/`WORK-CALL-DSP` checks, timeout-bounded PipeWire/ALSA subprocesses, fail-closed `wpctl status` check, two-phase mute readback & post-settle verification, unified guarded UAC & Spatial 7.1 switching)
  - `crates/fosi-c3-tray` (event loop, worker serialization, `HotplugTracker` power-on/unplug/UAC detection with `!switch_busy` guard, `switch_busy`/`mic_busy`/`panic_busy`, `Profiles` submenu with DBusMenu `_` escaping, `Restore Previous`, update-state SSOT merge + concise `app_update_note`, child reaping, `hid_contention` preservation, clean `shutdown().wait()`, unused `libc` removal)
  - `crates/fosi-c3-core/src/mic.rs` (`--raw` on `pw-record`/`pw-play`, `timeout -k 2` bounds, `rate_hz == 0` guard, chunked writes, `EINTR` retry, `SIGTERM` forwarding to `timeout`)
  - `crates/fosi-c3` CLI (POSIX `--` separator, extra-arg rejection, fail-closed `--dry-run`, `--json` error envelopes on `game`/`uac`/`pipewire`, bounded `eq import`, `pw-hybrid` `NO-DOUBLE-EQ` reorder, `parse_step_magnitude`)
  - `crates/fosi-c3-gui` & `main.slint` (coalesced `SliderTick` wakeup, linearized `state_mu` claim/I/O/commit with `vol_in_flight`/`mic_in_flight`, drag-end flush preserving `+5.0 dB` anchor, cap-only `grab-offset` drags with `cancel` handling, mouse wheel & `−`/`+` nudges, fixed `14px` cap-warning slot, `ActionBtn` `vertical-stretch: 0`, pre-I/O `Safe Drop` drag cancel, `LockBusy` retry backoff, explicit `wrote_hw` stamp guard, `MIC` error revert, detached update restart, named `hid-worker`, full error logging, Tab 2 Voice/DRC `ComboBox` pickers, Profile Manager, `Restore Previous`, poll-safe `ModelRc` updates, concise update error tooltips, `hid_contention` preservation, guarded Spatial 7.1 transitions, explicit `ProbeOutcome::Error`, watcher handle retention)
  - `dev-tools/` (`install-local.sh` with `--uninstall` & `0700`/`0600` XDG logs, read-only `hid-probe.py` blocking `167/168`, `O_RDONLY` `hid-capture.py`, hardened `verify-rust.sh` / `lint-universalism.sh` / `test-verify-rust.sh`)
- **Pending Future Audit (Priority 3):** `doctor.rs`, `audio.rs`, `peq.rs`, `icon.rs`, `peq_plot.rs`, `flight.rs`, `reducer.rs`.

## License
MIT
