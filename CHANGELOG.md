# Changelog

## [0.3.5] - 2026-12-25
### Fixed & Hardened
- **GUI `VOL` & `MIC` Sliders and Wayland Safety (`fosi-c3-gui`, `main.slint`):**
  - Replaced the up-to-1 s idle sleep latency with coalesced `GuiAction::SliderTick` worker wakeups (`wake_slider`, `next_slider_wait`), keeping immediate first ticks and immediate downward drops (`peek_vol > last_hw` when `vol_lock_retries == 0`) while pacing upward slew to `66 ms` (`+1.0 dB/tick`) and capping each gesture to `+5.0 dB`.
  - Linearized slider transitions via `state_mu` and `vol_in_flight` / `mic_in_flight` claim/I/O/commit phases so quick releases flush cleanly without dropping targets or losing the `+5.0 dB` cap anchor; `begin_vol_drag` / `begin_mic_drag` skip redundant HID / `wpctl` writes when grabbing at the current value.
  - Prevented accidental Wayland focus-click volume jumps by requiring left-button grabs on the draggable fader cap (`over-cap` + `grab-offset`, `grab`/`grabbing` cursor), separating `PointerEventKind.cancel` from `up`, keeping `TouchArea` enabled while dragging across unplugs, and rejecting scroll events mid-drag.
  - Added mouse-wheel scroll control and `−`/`+` nudge buttons (`±1.0 dB` on `VOL`, `±5%` on `MIC`), a fixed-height `14px` cap-warning slot (`"Cap +5 dB/drag"`) to prevent mid-drag track jumps, `ActionBtn` `vertical-stretch: 0`, pre-I/O drag cancellation on `Safe Drop`, bounded `LockBusy` retry backoff, explicit `wrote_hw` gating for `record_stamp("vol")`, and `MIC` error UI revert.
  - Closed Priority 2 GUI silent-error gaps (`record_stamp`, detached `spawn_restart_after_update` with `Stdio::null()` + `process_group(0)`, named fail-closed `hid-worker`, `update-check` / `mic-check` / mutex-poison logging, `restart_queued` guard on `quit_event_loop()`, `u8::try_from` DRC option cast).
- **CLI Priority 2 Audit (`fosi-c3` — `80d701d`):** Added POSIX `--` end-of-options separator, extra-arg rejection, fail-closed `supports_dry_run`, `--json` error envelopes on `game`/`uac`/`pipewire`, bounded `read_apo_file_bounded` for `eq import`, and `pw-hybrid` `NO-DOUBLE-EQ` reorder (`set_eq_enabled(false)` before config write).

### Audit Status
- Priority 1 & Priority 2 audits complete (`hid.rs`, `pipewire_hygiene.rs`, `update.rs`, `proto.rs`, `exec.rs`, `fosi-c3` CLI, `fosi-c3-gui`, `main.slint`).
- Pending audit: Priority 3 lower-risk modules (`doctor.rs`, `audio.rs`, `peq.rs`, `icon.rs`, `peq_plot.rs`, `flight.rs`, `reducer.rs`).

## [0.3.4] - 2026-12-24
### Fixed & Hardened
- **Sysfs Hotplug / Power-On Detection (`fosi-c3-core::hid`, `fosi-c3-tray`, `fosi-c3-gui`):** Added pure sysfs `DevicePresence` / `probe_device_presence_at` and `HotplugTracker` (zero `/dev/hidraw` opens, zero USB I/O, zero subprocesses; `MultipleDevices -> None`; bounded `MAX_CONNECT_RETRIES = 3` for `udev` `uaccess` ACL timing races; `record_probe(None, true)` guard against async disconnect swallow). Wired into both `fosi-c3-tray` (guarded by `!switch_busy`) and `fosi-c3-gui` (pre-probe presence linearization) so powering on, unplugging, or externally switching UAC mode updates the tray icon and GUI immediately even while ALSA stays `idle`.
- **CLI Relative Volume Step Guard (`fosi-c3`):** Added `parse_step_magnitude` in `parse_vol_arg` requiring non-empty ASCII digits before `parse::<i16>()`, rejecting malformed or overflowing inputs (`+`, `-`, `--10`, `+-10`, `--32768`, `-32768`) instead of silently flipping `--10` louder or overflowing `-n`, while preserving `-32767..=+32767`.

### Audit Status
- Priority 1 modules complete: `hid.rs`, `pipewire_hygiene.rs`, and `update.rs`; `proto.rs` and `exec.rs` also audited & hardened (`629b9d7`).
- Pending audit: Priority 2 (`fosi-c3-gui`, `main.slint`, `fosi-c3` CLI full review).

## [0.3.3] - 2026-12-23
### Added
- **CLI Version Flag (`fosi-c3`):** Added `-V` / `--version` / `version` printing `fosi-c3 <CARGO_PKG_VERSION>`.
- **GUI & Tray Comms Clarity Action (`fosi-c3-core`, `fosi-c3-gui`, `fosi-c3-tray` — incl. `4b02570`):** Exposed 1-click `Work / Call + Comms Clarity (HPF 95 Hz + Mono)` in GUI Tab 2 and Tray menu via shared `apply_work_call_comms_clarity_at` / `_opts_at` (`NO-DOUBLE-EQ`, preserves `Custom 1`, saves pre-Work/Call snapshot when requested).

### Fixed & Hardened
- **`mic-check` Raw PipeWire Format (`fosi-c3-core::mic` — `4b02570`):** Added `--raw` to `pw-record` / `pw-play` so raw S16LE PCM streaming works cleanly without WAV headers interfering with RMS/peak diagnostics or playback.
- **Unified `mode work --comms-clarity` SSOT (`pipewire_hygiene.rs`, `fosi-c3` CLI):** Eliminated duplicate `open_client` / `set_eq_enabled(false)` / `write_comms_clarity_conf_for_profile_with_autoeq_at` logic in CLI by extending `apply_work_call_comms_clarity_with` + `apply_work_call_comms_clarity_opts_at` with `CommsClarityApplyOpts` (optional `snapshot_state_home`, `--device` override via `RealSwitchDeps<'a>`, `allow_untested_fw`, `work_opts`, and offline `stage1_autoeq` under a single `RuntimeLock` without overwriting `Custom 1`).
- **Mutually Exclusive Active-Mode Highlighting (`pipewire_hygiene.rs`, `fosi-c3-gui`, `main.slint`, `fosi-c3-tray`):** Added `has_comms_clarity_conf_at` (`61-fosi-c3-comms.conf` check inside worker/snapshot builders, zero UI-thread I/O), `comms-clarity-active` property in Slint (`Work / Call` uses `is-uac1 && !comms-clarity-active`, `Comms Clarity` uses `comms-clarity-active`), Tray `Checkmark` item + `[Work/Call+Comms]` tooltip badge (mutually exclusive with `Work / Call` and `Music / Hi-Fi`).

### Audit Status
- Priority 1 modules complete: `hid.rs`, `pipewire_hygiene.rs`, and `update.rs`.
- Pending audit: Priority 2 (`fosi-c3-gui`, `main.slint`, `fosi-c3` CLI, `proto.rs`, `exec.rs` full review).

## [0.3.2] - 2026-12-23
### Fixed & Hardened
- **Updater & Release Verification Hardening (`fosi-c3-core::update`, `exec.rs`, `hid.rs` — `BP-NEON-20261223-FOSI-C3-RFC-C`):**
  - Tightened `is_allowed_release_url` to reject empty `/releases/`, `.`/`..`/empty segments, percent-encoding, and non-ASCII characters; added `validate_release_entry` across API fetch, cache read, and cache write.
  - Hardened release cache (`get_release_cache_path_from` rejects relative env vars, `read_cached_release_checked` uses `read_bounded` `O_NOFOLLOW | O_NONBLOCK` + literal `65_537` cap distinguishing `NotFound` from symlink/FIFO/corrupt/oversized, `write_cached_release` reuses atomic `0o600` `write_file_atomic_nofollow_mode`).
  - Added structured `ReleaseError`, `ReleaseCheckOutcome`, `parse_curl_release_response` (strict 3-digit HTTP trailer, `body.len() > 65_536`, explicit `429`/rate-limit `403`/non-2xx/timeout/offline classification), `sanitize_inline`, and `ReleaseError::short_label()` so untrusted stderr/tags/URLs never inject control chars or bloat GUI tooltips / DBusMenu items.
  - Hardened `SHA256SUMS` (`<= 65_536 B`, safe filename check, `verify_file_against_sha256sums`), `compute_file_sha256` (`open_regular_nofollow` fd piped to allowlisted timeout-bounded `sha256sum -` — zero symlink TOCTOU), and `check_zero_gl_binary` (`symlink_metadata().is_file()` + timeout-bounded `ldd --`).
  - Closed `exec.rs` allowlist bypass by adding `"cargo"` to `ALLOWED_BINS` and adding `TimeoutExecOpts` + `run_capture_timeout_ext`; routed all `git`/build steps in `execute_git_update_at` through timeouts with `GIT_TERMINAL_PROMPT=0`, pre-merge `manifest_path` & `is_valid_git_oid` checks, and honest rollback status reporting (`format_rollback_outcome`).
- **GUI & Tray Update Error Parity (`fosi-c3-gui`, `fosi-c3-tray`):** Wired both callers to `check_upstream_release_detailed(false)`, logging full errors/cache warnings to `stderr` and displaying concise single-line `status_note()` reasons (offline, HTTP 429/403/5xx, timeout, corrupt cache) instead of silently claiming `offline`.

### Audit Status
- Priority 1 modules complete: `hid.rs`, `pipewire_hygiene.rs`, and `update.rs` (`BP-NEON-20261223-FOSI-C3-RFC-C`).
- Pending audit: Priority 2 (`fosi-c3-gui`, `main.slint`, `fosi-c3` CLI, `proto.rs`, `exec.rs` full review).

## [0.3.1] - 2026-12-23
### Added
- **Offline AutoEQ for Comms Clarity (`fosi-c3-core`, CLI):** Added optional `--autoeq <file.txt>` to `fosi-c3 mode work --comms-clarity`, wired directly into `CommsCascadeRequest.stage1_autoeq` via `write_comms_clarity_conf_for_profile_with_autoeq_at` (100% offline, `read_bounded` `O_NOFOLLOW | O_NONBLOCK` + `65_536 B` cap, rejects missing/empty/comment-only/invalid APO files and `--autoeq` without `--comms-clarity` before any device/PipeWire mutation, full `--dry-run` & `--json` output).
- **ARM64 Debian/Ubuntu Plugin Paths (`peq.rs`):** Added `/usr/lib/aarch64-linux-gnu/ladspa` and `/usr/lib/aarch64-linux-gnu/lv2` to `detect_audio_plugins_with_env` alongside `x86_64-linux-gnu`.
- **Safe Uninstall Helper (`dev-tools/install-local.sh`):** Added exact-path `--uninstall` (`--dry-run`, `--restart`, preserves `~/.config/fosi-c3/` & `~/.local/state/fosi-c3/`).

### Fixed & Hardened
- **`mode music` Stale Filter Cleanup (`pipewire_hygiene.rs`, CLI, GUI, Tray):** `apply_music_hifi_mode_{at,with}` now accepts `config_home: &Path` and removes `61-fosi-c3-comms.conf` post-switch (preventing stale Comms Clarity filter-chains when switching directly from `mode work --comms-clarity` to `mode music`), reporting `" | removed 61-fosi-c3-comms.conf"` in `outcome.message` and wrapping removal errors via `wrap_post_switch_err` to preserve `wpctl set-mute` hints.
- **Profile Rename Output Alignment (`profiles.rs`, CLI, GUI):** `rename_profile` now returns `io::Result<String>` with the exact sanitized name persisted to `profiles.toml` so CLI text/`--json` and the GUI banner always match disk state.
- **Tooling Hardening (`dev-tools/`):** Hardened `install-local.sh`, `hid-capture.py`, `hid-probe.py` (strictly read-only, `167/168` blocked), `verify-rust.sh`, `lint-universalism.sh`, and `test-verify-rust.sh` (`BP-NEON-20261223-FOSI-DEVTOOLS`).

### Audit Status
- Audited & hardened: Session 1 tooling (`BP-NEON-20261223-FOSI-DEVTOOLS`) and Session 2 polish + offline `--autoeq` (`BP-NEON-20261223-FOSI-C3-S2`).
- Pending audit: `update.rs` and remaining full `fosi-c3-gui` / `main.slint` audit.

## [0.3.0] - 2026-12-23
### Added
- **Local Profiles (`fosi-c3-core`, CLI, GUI, Tray):** Added `~/.config/fosi-c3/profiles.toml` (`schema_version = 1`, atomic `O_NOFOLLOW` `0o600`, case-insensitive duplicate rejection, `MAX_PROFILES = 64`) and `~/.local/state/fosi-c3/work_snapshot.json` (`WorkCallSnapshot` capture/load/clear). Added CLI `profile list|add|save|apply|rename|delete` (`--json` & `--dry-run`), GUI Tab 2 Profile Manager (`New`, `Save Current`, `Apply`, `Rename`, `Delete`, conditional `Restore Previous`), and Tray `Profiles` submenu (with DBusMenu `_` escaping) + `Restore Previous`.
- **Upgraded Work / Call Mode & 4-Stage Comms Clarity (`fosi-c3-core`, CLI):** Added `PwFilterKind::{HighPass, LowPass}` (12 dB/oct RBJ biquad), `biquad_response_db`, `BUILTIN_HEADPHONES` (`beyerdynamic MMX 330 PRO` -> `DT 900 PRO X`, 48 Ω, Low Gain), `build_comms_clarity_cascade` (Stage 1..4 with graceful EQ-only fallback when `lsp-plugins`/`swh-plugins` are absent), multi-distro `detect_audio_plugins_with_env` (`/usr/lib`, `/usr/lib64`, `/usr/lib/x86_64-linux-gnu`, `/usr/local/lib` + `LADSPA_PATH`/`LV2_PATH`), `MicHygieneSpec` (`channels = 1` MONO, HPF 80..100 Hz), `61-fosi-c3-comms.conf` generator, `mode work [--snapshot] [--comms-clarity] [--monitor|--no-monitor] [--drc 0..4]`, and `mode restore` (always removes `61-fosi-c3-comms.conf` **before** restoring HW EQ; preserves `Custom 1`).
- **Expanded `doctor` & PipeWire Source Hygiene:** Added `is_fosi_filter_chain_source_name` / `is_fosi_hardware_source_name` / `parse_fosi_pw_source_name` (excluding `effect_output.fosi_c3_mic_mono` and `.monitor`), `has_user_comms_conf`, `CommsHygieneAndPluginsRule` (`NO-DOUBLE-EQ` across `60`/`61` + 8/10-band EQ, `DOUBLE-NR`, `DOUBLE-AEC`, `WORK-CALL-DSP`, `pw_comms_conf`, `comms_plugins`), and non-destructive `mic_readiness` warnings.
- **GUI Tab 2 Pickers:** Replaced blind Voice Change and Blast DRC cycling buttons with `ComboBox` pickers (matching Tray `a91d63a`), guarded against poll-tick dropdown dismissal.
- **Shared Test Support:** Extracted `#[cfg(test)] pub(crate) mod test_support` with `FOSI_TEST_TRACE=1` mock diagnostics.

### Fixed & Hardened
- **`SET_FPS_EQ_BAND (185)` 15-Byte Wire Format (`hid.rs`):** Live-verified on `FW 1.6.2 (152b:21c1)` that `185` expects **15 bytes** (`[band, slot, filter_type, fc, q, gain]`, **no** `enabled` byte; `GET 186` returns 16 bytes with `enabled` at offset 2) and only commits on the active FPS slot (`fps-eq select <slot>` first). Fixed payload serialization and TX-byte assertions.
- **`SET_GAME_CONFIG (200)` Live Verification:** Confirmed full 57-byte roundtrip (incl. `d[2]`/`d[3]`, `tag`, `desc`) on scratch slot `19` (`exact_match=True` on restore; `167/168` remain excluded per `NO-OTA-COLLISION-001`).
- **Safe Post-Switch Comms Lifecycle & `hid_contention` Preservation:** `apply_profile_with` and CLI `mode work --comms-clarity` now write `61-fosi-c3-comms.conf` **after** UAC switching and disabling HW EQ (avoiding stale UAC 2.0 `target.object` and orphaned confs, and warning if `60-fosi-c3-peq.conf` coexists); GUI and Tray now thread `audio_plugins` through `resolve_*_from_probe_with_plugins` so `hid_contention` warnings are never overwritten.
- **Tray Active-Mode Feedback:** Converted `Work / Call` and `Music / Hi-Fi` menu items into `Checkmark` items driven by `is_work_call_mode_active` / `is_music_hifi_mode_active`, and added `[Work/Call]` / `[Music/Hi-Fi]` badges to the tray tooltip header.

### Audit Status
- Audited & hardened: Phase 3A (`BP-NEON-20261223-FOSI-C3-P3A`), Phase 3B (`BP-NEON-20261223-FOSI-C3-P3B`), and `hid.rs::set_fps_eq_band` live-verified fix.
- Pending audit: `update.rs`, remaining full `fosi-c3-gui` / `main.slint`, and tooling scripts.

## [0.2.0] - 2026-12-23
### Added
- **FW 1.6.2 Extended Opcodes (`fosi-c3-core`):** Added `SetInputSource (176)`, `Set/GetListenSwitch (179/180)` (Mic Monitor / Sidetone), `Set/GetFpsModuleEnable (181/182)`, `Set/GetFpsEqMode (183/184)`, `Set/GetFpsEqBand (185/186)`, `Set/GetFpsEqModeName (187/188)`, `Set/GetFpsDrcMode (189/190)`, `Set/GetNsVoiceMode (195/196)`, `Set/GetFpsPreGain (198/199)`, and `Set/GetGameConfig (200/201)` (`57 B` live-verified layout on `FW 1.6.2`; `167/168` permanently excluded per `NO-OTA-COLLISION-001`).
- **FW 1.6.2 CLI, GUI & Tray Controls:** Added `fosi-c3` `monitor`/`voice`/`drc`/`input --yes`, `fps-eq list|show|select|name|preamp|set-band` (`slot 0` = live buffer), and read-only `game-cfg list|show`; added opt-in `Mic Monitor / Sidetone`, `Voice Change`, and `Blast DRC` controls in GUI Tab 2 and Tray menu (UAC 1.0 gated, unified via `C3Client::cycle_drc`).
- **GUI Auto-Launch Tray:** `fosi-c3-gui` now auto-launches sibling `fosi-c3-tray` daemon on startup (`--no-tray` opt-out).
- **Read-Only Probing Tool:** Added `dev-tools/hid-probe.py` (`flock`-locked `HIDIOCGFEATURE_64` snapshot/diff helper, hard-blocking `167/168`).

### Fixed & Hardened
- **Hardware Mic Mute vs Output Mute (`177/178`):** Live-verified `SetMuteSwitch/GetMuteSwitch (177/178)` is hardware **mic mute** (not output mute; actual output mute is `VolumeAtten::Mute` `0xFF` on `SetVolume 147`). Relabeled CLI `status`/help, GUI (`MIC MUTE`, `"Mic: MUTED"` / `"Mic: Live"`), and Tray (`"Mic Mute"`, tooltip preserves dB and appends `[Mic Muted]`, red icon/accent reserved strictly for `VolumeAtten::Mute`).
- **Work/Call Mode Hardening:** Active `NO-DOUBLE-EQ` disable, `Custom 1` protection, explicit `--drc` (`{drc:true,fps:false,eq:false}`), best-effort `VoiceMode::Original` reset, and opt-in `--monitor`.
- **Slot Validation & Tests:** OOB-before-RO guard in `ensure_writable_fps_slot`, fail-closed `C3Client::cycle_drc` on FW `< 1.5`, and outbound `MockTransport` TX-byte assertions for `183/185/187/198/200`.

### Audit Status
- Audited & hardened: `hid.rs`, `proto.rs` (FW 1.6.2 P1 + P2), `pipewire_hygiene.rs`, `fosi-c3-tray`, `mic.rs`, and targeted hardening in `exec.rs`, `audio.rs`, `fosi-c3` CLI, and `fosi-c3-gui`.
- Pending audit: `update.rs`, remaining full `fosi-c3-gui` / `main.slint`, `doctor.rs`, `peq.rs`, and remaining CLI/parser/tooling reviews.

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
