# fosi-c3-ctl

Offline Linux controller for the **Fosi Audio C3** (SPIDER S) USB DAC/amp.
Provides a CLI (`fosi-c3`), system tray (`fosi-c3-tray`), and desktop GUI (`fosi-c3-gui`, Slint software renderer, zero OpenGL dependency).

## Features
- Direct USB/HID control (volume, hardware mute, gain, chassis LED, UAC 1.0/2.0 mode switch, AI NR experimental toggle)
- Hardware 8-band PEQ management and PipeWire filter-chain export
- Audio Quality Advisor & diagnostics (`fosi-c3 doctor`)
- Work/Music mode presets with PipeWire profile and volume hygiene
- Safety guards: hardware volume jump protection, `panic` safe drop (-50 dB), UAC switch mute guard, no DAC firmware flashing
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

## License
MIT
