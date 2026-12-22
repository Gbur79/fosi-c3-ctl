# fosi-c3-ctl

Offline Linux controller for the **Fosi Audio C3** (SPIDER S) USB DAC/amp.
Provides a CLI (`fosi-c3`), system tray (`fosi-c3-tray`), and desktop GUI (`fosi-c3-gui`, Slint software renderer, zero OpenGL dependency).

## Features
- Direct USB/HID control (volume, hardware mute, gain, chassis LED, UAC 1.0/2.0 mode switch, AI NR experimental toggle)
- Hardware 8-band PEQ management and PipeWire filter-chain export
- Audio Quality Advisor & diagnostics (`fosi-c3 doctor`)
- Work/Music mode presets with PipeWire profile and volume hygiene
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

## Quick Start
```bash
fosi-c3 status
fosi-c3 doctor
fosi-c3 panic
```

## Audit Status (`v0.1.1`)
- **Audited & Hardened:**
  - `crates/fosi-c3-tray` (event loop, worker serialization, `switch_busy`/`mic_busy`/`panic_busy`, update-state SSOT merge, child reaping, DBusMenu `_` escaping, error reporting, clean `shutdown().wait()`, unused `libc` removal)
  - `crates/fosi-c3-core/src/hid.rs` (lock & stamp symlink/FIFO/UID guards, atomic temp creation, `O_CLOEXEC` on `/dev/hidrawN`, cancellable `StampWatcherHandle` with `poll` error break)
  - `crates/fosi-c3-core/src/mic.rs` (`timeout -k 2` bounds, `rate_hz == 0` guard, chunked writes, `EINTR` retry, `SIGTERM` forwarding to `timeout`)
  - `crates/fosi-c3-gui/src/main.rs` (watcher handle retention only)
- **Pending Future Audit:** remaining `hid.rs` protocol/transport logic, `pipewire_hygiene.rs`, full `fosi-c3-gui`, `audio.rs`, `doctor.rs`, `peq.rs`, `update.rs`, and `fosi-c3` CLI.

## License
MIT
