# Changelog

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
