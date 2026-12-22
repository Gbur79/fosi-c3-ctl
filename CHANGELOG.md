# Changelog

## [0.1.2] - 2026-12-22
### Fixed & Hardened
- **`fosi-c3-core/src/exec.rs`:** Added `run_capture_timeout` (`timeout -k 2 <secs>`, `PW_CMD_TIMEOUT_SECS = 4`), validating bare allowlisted binary names before spawning `timeout`, resolving target binaries from sanitized `PATH`, and mapping exit codes `124`/`137` to `TimedOut`.
- **`fosi-c3-core/src/audio.rs`:** Routed PipeWire and ALSA helper subprocess calls through `run_capture_timeout`; failed closed in `probe_pipewire_checked()` when `wpctl status` parses 0 sinks; excluded the `Fosi C3 Hybrid PEQ (...)` filter-chain sink when matching the hardware sink; added `parse_fosi_pw_sink_name()` and shared `resolve_config_home()` ignoring relative `XDG_CONFIG_HOME`/`HOME`.
- **`fosi-c3-core/src/pipewire_hygiene.rs`:** Verified `muted == true` readback before dispatching re-enumerating switches; re-verified `default_sink_is_fosi` after the 180 ms stream settle delay; returned unmute errors from `FallbackMuteGuard::restore_all()` instead of swallowing them; unified UAC and Spatial 7.1 guarded switches (preserving current UAC mode when polling, single-shot writes, post-switch `game_mode` verification, UAC 1.0 duplex mic restoration); checked writable custom EQ slots before switching in Work/Call mode; wrote the `"uac"` stamp immediately after switching and kept `wpctl set-mute` recovery hints on both error and success messages; hardened `stage_pipewire_unity()` (fail-closed probe, hardware-only sink selection, `VolumeVerifyMismatch`, clean error if hardware sink missing); made PipeWire config writes atomic/`O_NOFOLLOW`/symlink-refusing, config removal dangling-symlink-safe, sanitized `title` values against SPA-JSON/comment injection, rejected non-finite preamp/filter parameters, and stopped hardcoding UAC 2.0 `target.object`.
- **`fosi-c3-core/src/hid.rs` & `proto.rs`:** Hardened `LinuxHidTransport::open` (`O_NOFOLLOW` + char-device check), write classification (`EINTR`, `ShortWrite`, disconnect errnos), single-write `query_write` for `Set*` commands, `set_ns_process` FW `>= 1.5` guard, `panic_safe_drop` ordering, `set_gain(High)` readback check, EQ band finite/bounds validation and unused slot zero-fill, bounded `O_NOFOLLOW | O_NONBLOCK` sysfs reads, char-boundary-safe `truncate_utf8_bytes`, explicit `ProbeOutcome::Error` handling, `send_game_mode_once()`, and structured `HidError::{VolumeVerifyMismatch, NoCustomEqSlot, GuardedSwitchFailed}` variants.
- **`fosi-c3`, `fosi-c3-gui`, `fosi-c3-tray`:** Routed *all* entering and leaving `Spatial71` transitions through guarded helpers (`set_game_mode_locked_at` / `toggle_game_mode_safe_at`) and handled `ProbeOutcome::Error` explicitly.

### Audit Status
- Audited & hardened: `hid.rs`, `pipewire_hygiene.rs`, `fosi-c3-tray`, `mic.rs`, and targeted hardening in `exec.rs`, `audio.rs`, `proto.rs`, `fosi-c3` CLI, and `fosi-c3-gui`.
- Pending audit: `update.rs`, remaining `fosi-c3-gui` / `main.slint`, `doctor.rs`, `peq.rs`, and remaining CLI/parser/tooling reviews.

## [0.1.1] - 2026-12-22
### Fixed & Hardened
- **`fosi-c3-tray`:** Moved blocking HID/PipeWire/mode/UAC actions onto a serialized `tray-worker` thread; added single-flight `mic-check` and fast-path `panic-drop` threads so `Quit` and `Safe Drop (-50 dB)` never block.
- **`fosi-c3-tray`:** Fixed `switch_busy` atomic reservation (prevents queued double-clicks) with live D-Bus menu updates via `BusyGuard`.
- **`fosi-c3-tray`:** Fixed silent update-banner clobber by routing `AppUpdate` events through the main-loop SSOT state (`merge_worker_state`).
- **`fosi-c3-tray`:** Logged previously swallowed errors across all tray actions, stamp writes, URL validation, and thread spawns; escaped `_` (`__`) across all dynamic DBusMenu labels (including custom EQ preset names).
- **`fosi-c3-tray`:** Replaced detached per-click `gui-reaper` threads and dropped `xdg-open` handles with bounded non-blocking child reaping (overflow reaped off-thread); added `handle.shutdown().wait()`; skipped unnecessary `collect_state()` after `OpenGui`/`OpenReleasePage`; removed unused `libc` dependency.
- **`fosi-c3-core/src/hid.rs`:** Hardened both `SingleInstanceLock` and `RuntimeLock` with shared `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` + regular-file/UID checks; switched `write_stamp_atomic` to `create_new` unique temp files with error cleanup; added `O_CLOEXEC` to `/dev/hidrawN` open; added cancellable `StampWatcherHandle` (`pipe2` + `poll` with `POLLERR | POLLHUP | POLLNVAL` break).
- **`fosi-c3-core/src/mic.rs`:** Bounded `pw-record`/`pw-play` calls with `timeout -k 2`, validated `rate_hz > 0`, batched playback writes, retried `EINTR`, propagated exit errors, and sent `SIGTERM` to `timeout` (preventing orphaned `pw-record`).
- **`fosi-c3-gui`:** Retained `StampWatcherHandle` for clean shutdown on exit.

### Audit Status
- Audited & hardened: `fosi-c3-tray`, `hid.rs` (lock/stamp/CLOEXEC/watcher), `mic.rs`, and `fosi-c3-gui` watcher binding.
- Pending audit: remaining `hid.rs`, `pipewire_hygiene.rs`, full `fosi-c3-gui`, `audio.rs`, `doctor.rs`, `peq.rs`, `update.rs`, and `fosi-c3` CLI.

## [0.1.0] - 2026-12-21
- Initial release of `fosi-c3` CLI, `fosi-c3-tray`, and Zero-GL `fosi-c3-gui` (with hardening phases 1–3 and CI tooling).
