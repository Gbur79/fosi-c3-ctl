# fosi-c3-ctl

Offline Linux controller for the **Fosi Audio C3** (SPIDER S) USB DAC/amp.
Provides a CLI (`fosi-c3`), system tray (`fosi-c3-tray`), and desktop GUI (`fosi-c3-gui`, Slint software renderer, zero OpenGL dependency).

## Features
- Direct USB/HID control (volume, hardware mic mute `177/178`, output mute `vol mute`, gain, chassis LED, UAC 1.0/2.0 mode switch, FW 1.6+ AI NR, opt-in Mic Monitor/Sidetone, Voice Change, Blast Suppression DRC)
- Hardware 8-band PEQ management, 10-band FPS PEQ (`183..188`, `198/199`), read-only Game Config inspection (`201`), and PipeWire filter-chain export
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
<img width="885" height="620" alt="image" src="https://github.com/user-attachments/assets/22caab3b-eb7b-43fc-bde1-ba6d731e8b9d" />

<img width="411" height="556" alt="image" src="https://github.com/user-attachments/assets/fcf55ac6-ec9b-4b8e-a644-74334831c533" />

<img width="432" height="88" alt="image" src="https://github.com/user-attachments/assets/12fcf11b-d789-4476-87b9-9d8cc84588b0" />

## Audit Status (`v0.2.0`)
- **Audited & Hardened:**
  - `crates/fosi-c3-core/src/hid.rs` & `proto.rs` (lock & stamp symlink/FIFO/UID guards, `O_NOFOLLOW`/char-device hidraw open, `O_CLOEXEC`, bounded sysfs reads, single-write `Set*` commands, `send_game_mode_once`, `panic_safe_drop`, `set_gain(High)` readback, EQ & FPS PEQ finite/bounds validation, `GameConfig` `57 B` decoder, `C3Client::cycle_drc`, OOB-before-RO slot guard, `ProbeOutcome::Error`, structured `HidError` variants, cancellable `StampWatcherHandle`)
  - `crates/fosi-c3-core/src/pipewire_hygiene.rs`, `exec.rs`, `audio.rs` (timeout-bounded PipeWire/ALSA subprocesses, fail-closed `wpctl status` check, two-phase mute readback & post-settle verification, reported unmute failures, unified guarded UAC & Spatial 7.1 switching, hardware-only sink matching, atomic symlink-safe config writes, dangling-symlink-safe removal, SPA-JSON title sanitization, finite preamp/filter validation)
  - `crates/fosi-c3-tray` (event loop, worker serialization, `switch_busy`/`mic_busy`/`panic_busy`, update-state SSOT merge, child reaping, DBusMenu `_` escaping, error reporting, clean `shutdown().wait()`, unused `libc` removal)
  - `crates/fosi-c3-core/src/mic.rs` (`timeout -k 2` bounds, `rate_hz == 0` guard, chunked writes, `EINTR` retry, `SIGTERM` forwarding to `timeout`)
  - `crates/fosi-c3` CLI & `crates/fosi-c3-gui/src/main.rs` (all entering/leaving Spatial 7.1 transitions routed through guarded helpers, explicit `ProbeOutcome::Error`, watcher handle retention)
- **Pending Future Audit:** `update.rs`, remaining full `fosi-c3-gui` / `main.slint`, `doctor.rs`, `peq.rs`, and remaining CLI/parser/tooling reviews.

## License
MIT
