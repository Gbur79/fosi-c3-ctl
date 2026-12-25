mod peq_plot;

use fosi_c3_core::audio::{
    probe_alsa_c3, probe_alsa_hw_params, probe_pipewire, resolve_config_home, resolve_state_home,
    set_pw_source_volume,
};
use fosi_c3_core::doctor::{
    DoctorInput, DoctorReport, Severity, evaluate_doctor, udev_rule_exists,
};
use fosi_c3_core::hid::{
    C3Client, DeviceStatus, HotplugTracker, LinuxHidTransport, ProbeOutcome, RuntimeLock,
    SingleInstanceLock, SingleInstanceOutcome, check_not_root, current_euid, discover_devices_at,
    probe_device_presence_at, probe_holders_and_status_checked, runtime_dir, select_single_device,
    spawn_stamp_watcher, write_stamp_atomic,
};
use fosi_c3_core::icon::{IconState, render_icon_rgba};
use fosi_c3_core::mic::{
    MIC_TEST_LABEL_FULL, MIC_TEST_LABEL_SHORT, mic_test_hint, playback_s16le_stereo_ram,
    record_s16le_stereo_ram,
};
use fosi_c3_core::peq::{
    AudioPluginAvailability, detect_audio_plugins, safe_hardware_preamp_db,
    worst_case_peak_boost_db,
};
use fosi_c3_core::pipewire_hygiene::{
    MODE_MUSIC_HIFI_LABEL, MODE_WORK_CALL_LABEL, MODE_WORK_COMMS_CLARITY_LABEL,
    SWITCH_UAC1_ONLY_LABEL, SWITCH_UAC2_ONLY_LABEL, apply_music_hifi_mode_at, apply_profile_at,
    apply_work_call_comms_clarity_at, apply_work_call_mode_with_snapshot_at,
    enable_fosi_duplex_profile, has_comms_clarity_conf_at, remove_pw_hybrid_peq_conf,
    restore_work_snapshot_with_comms_cleanup_at, stage_pipewire_unity, switch_uac_mode_safe_at,
    toggle_game_mode_safe_at, tune_pw_allowed_rates,
};
use fosi_c3_core::profiles::{
    LocalProfile, capture_profile_from_status, delete_profile, find_profile, load_profiles_at,
    load_work_snapshot_at, mmx_330_pro_work_profile, rename_profile, sanitize_profile_name,
    save_profiles_at, upsert_profile,
};
use fosi_c3_core::proto::{
    EqBand, GainMode, GameMode, MAX_SAFE_STEP_UP_HALF_DB, VoiceMode, VolumeAtten, format_drc_label,
    max_drc_level,
};
use fosi_c3_core::update::{
    AppUpdateView, InstallOrigin, check_upstream_release_detailed, detect_install_origin,
    execute_git_update_at, format_app_update_view, format_app_update_view_with_status,
    is_allowed_release_url,
};
use peq_plot::{PLOT_HEIGHT, PLOT_WIDTH, render_peq_rgba};
use slint::{Color, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[allow(clippy::unwrap_used, clippy::todo)]
mod slint_generated {
    slint::include_modules!();
}
use slint_generated::*;

const LOCK_TIMEOUT: Duration = Duration::from_secs(3);
const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/65-fosi-c3-uaccess.rules";
const VOL_TICK_INTERVAL: Duration = Duration::from_millis(66); // ~15 Hz coalesced slider write
const VOL_UP_SLEW_HALF_DB_PER_TICK: u8 = 2; // +1.0 dB / 66 ms (max +15 dB/s, capped +5 dB/drag)
const VOL_MAX_LOCK_RETRIES: u8 = 3;
const VOL_CAP_WARNING_MSG: &str = "Safe cap: +5.0 dB / gesture — release & drag again";
const PENDING_NONE: u8 = u8::MAX;

const VOICES: [VoiceMode; 5] = [
    VoiceMode::Original,
    VoiceMode::Cartoon,
    VoiceMode::Female,
    VoiceMode::Male,
    VoiceMode::Monster,
];

fn voice_index_from_mode(mode: VoiceMode) -> i32 {
    VOICES.iter().position(|&v| v == mode).unwrap_or(0) as i32
}

fn voice_mode_from_index(idx: i32) -> Option<VoiceMode> {
    usize::try_from(idx)
        .ok()
        .and_then(|i| VOICES.get(i).copied())
}

fn drc_index_from_state(enabled: bool, level: u8, max_level: u8) -> i32 {
    if enabled {
        i32::from(level.min(max_level)) + 1
    } else {
        0
    }
}

fn drc_target_from_index(idx: i32, max_level: u8) -> Option<Option<u8>> {
    if idx == 0 {
        Some(None)
    } else {
        u8::try_from(idx.checked_sub(1)?)
            .ok()
            .filter(|&l| l <= max_level)
            .map(Some)
    }
}

#[derive(Clone)]
struct Snapshot {
    status: Option<DeviceStatus>,
    bands: Vec<EqBand>,
    hw_params_text: String,
    fosi_source_available: bool,
    fosi_source_volume: Option<f64>,
    report: DoctorReport,
    banner: String,
    vol_cap_warning: bool,
    stale_busy: bool,
    profile_names: Vec<String>,
    has_work_snapshot: bool,
    comms_clarity_active: bool,
}

enum GuiAction {
    Refresh,
    SliderTick,
    SyncVolAfterDrag,
    ToggleMute,
    ToggleGain,
    ToggleLed,
    ToggleEq,
    ToggleFps,
    ToggleSpatial71,
    ToggleNr,
    ToggleMonitor,
    SetVoice(VoiceMode),
    SetDrc(Option<u8>),
    SwitchUac(bool),
    WorkCallMode,
    WorkCallCommsClarity,
    RestoreWorkSnapshot,
    MusicHiFiMode,
    ProfileNew(String),
    ProfileSaveCurrent(String),
    ProfileApply(String),
    ProfileRename(String, String),
    ProfileDelete(String),
    Panic,
    CopySafeEq,
    DisablePwPeq,
    RunFix(String),
}

struct SharedSliderState {
    state_mu: Mutex<()>,
    vol_drag_active: AtomicBool,
    vol_flush_after_drag: AtomicBool,
    vol_in_flight: AtomicBool,
    vol_pending_raw: AtomicU8,
    vol_drag_start_raw: AtomicU8,
    vol_last_hw_raw: AtomicU8,
    vol_cap_hit: AtomicBool,
    mic_drag_active: AtomicBool,
    mic_flush_after_drag: AtomicBool,
    mic_in_flight: AtomicBool,
    mic_pending_pct: AtomicU8,
    mic_last_pct: AtomicU8,
    slider_wake_queued: AtomicBool,
    switch_busy: AtomicBool,
}

impl SharedSliderState {
    fn new() -> Self {
        Self {
            state_mu: Mutex::new(()),
            vol_drag_active: AtomicBool::new(false),
            vol_flush_after_drag: AtomicBool::new(false),
            vol_in_flight: AtomicBool::new(false),
            vol_pending_raw: AtomicU8::new(PENDING_NONE),
            vol_drag_start_raw: AtomicU8::new(PENDING_NONE),
            vol_last_hw_raw: AtomicU8::new(0xAA),
            vol_cap_hit: AtomicBool::new(false),
            mic_drag_active: AtomicBool::new(false),
            mic_flush_after_drag: AtomicBool::new(false),
            mic_in_flight: AtomicBool::new(false),
            mic_pending_pct: AtomicU8::new(PENDING_NONE),
            mic_last_pct: AtomicU8::new(PENDING_NONE),
            slider_wake_queued: AtomicBool::new(false),
            switch_busy: AtomicBool::new(false),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ()> {
        self.state_mu.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn vol_ui_locked(&self) -> bool {
        self.vol_drag_active.load(Ordering::Acquire)
            || self.vol_flush_after_drag.load(Ordering::Acquire)
    }

    fn mic_ui_locked(&self) -> bool {
        self.mic_drag_active.load(Ordering::Acquire)
            || self.mic_flush_after_drag.load(Ordering::Acquire)
    }
}

fn wake_slider(tx: &mpsc::Sender<GuiAction>, shared: &SharedSliderState) {
    if !shared.slider_wake_queued.swap(true, Ordering::AcqRel)
        && tx.send(GuiAction::SliderTick).is_err()
    {
        shared.slider_wake_queued.store(false, Ordering::Release);
    }
}

fn norm_to_mic_pct(norm: f32) -> u8 {
    if norm.is_finite() {
        (norm.clamp(0.0, 1.0) * 100.0).round() as u8
    } else {
        0
    }
}

fn format_vol_db_label(vol: VolumeAtten) -> String {
    vol.attenuation_db()
        .map(|d| format!("{d:.1} dB"))
        .unwrap_or_else(|| "MUTE".into())
}

fn record_stamp(op: &str) {
    if let Err(e) = write_stamp_atomic(&runtime_dir(), op) {
        eprintln!("fosi-c3-gui: failed to write runtime stamp '{op}': {e}");
    }
}

fn begin_vol_drag(shared: &SharedSliderState, norm: f32) {
    let _g = shared.lock_state();
    let start = shared.vol_last_hw_raw.load(Ordering::Acquire).min(0xAA);
    shared.vol_drag_start_raw.store(start, Ordering::Release);
    shared.vol_cap_hit.store(false, Ordering::Release);
    shared.vol_flush_after_drag.store(false, Ordering::Release);
    shared.vol_drag_active.store(true, Ordering::Release);
    let pending = match norm_to_vol_atten(norm) {
        VolumeAtten::HalfDb(raw) if raw != start => raw,
        _ => PENDING_NONE,
    };
    shared.vol_pending_raw.store(pending, Ordering::Release);
}

fn update_vol_drag(shared: &SharedSliderState, norm: f32) {
    let _g = shared.lock_state();
    if let VolumeAtten::HalfDb(raw) = norm_to_vol_atten(norm) {
        shared.vol_pending_raw.store(raw, Ordering::Release);
    }
}

fn end_vol_drag(shared: &SharedSliderState) -> bool {
    let _g = shared.lock_state();
    let keep_flushing = shared.vol_pending_raw.load(Ordering::Acquire) != PENDING_NONE
        || shared.vol_in_flight.load(Ordering::Acquire);
    shared
        .vol_flush_after_drag
        .store(keep_flushing, Ordering::Release);
    shared.vol_drag_active.store(false, Ordering::Release);
    if !keep_flushing {
        shared
            .vol_drag_start_raw
            .store(PENDING_NONE, Ordering::Release);
    }
    keep_flushing
}

fn cancel_vol_drag(shared: &SharedSliderState) {
    let _g = shared.lock_state();
    shared
        .vol_pending_raw
        .store(PENDING_NONE, Ordering::Release);
    shared
        .vol_drag_start_raw
        .store(PENDING_NONE, Ordering::Release);
    shared.vol_drag_active.store(false, Ordering::Release);
    shared.vol_flush_after_drag.store(false, Ordering::Release);
    shared.vol_cap_hit.store(false, Ordering::Release);
}

fn begin_mic_drag(shared: &SharedSliderState, norm: f32) {
    let _g = shared.lock_state();
    shared.mic_flush_after_drag.store(false, Ordering::Release);
    shared.mic_drag_active.store(true, Ordering::Release);
    let pct = norm_to_mic_pct(norm);
    let last = shared.mic_last_pct.load(Ordering::Acquire);
    let pending = if pct == last { PENDING_NONE } else { pct };
    shared.mic_pending_pct.store(pending, Ordering::Release);
}

fn update_mic_drag(shared: &SharedSliderState, norm: f32) {
    let _g = shared.lock_state();
    shared
        .mic_pending_pct
        .store(norm_to_mic_pct(norm), Ordering::Release);
}

fn end_mic_drag(shared: &SharedSliderState) -> bool {
    let _g = shared.lock_state();
    let keep_flushing = shared.mic_pending_pct.load(Ordering::Acquire) != PENDING_NONE
        || shared.mic_in_flight.load(Ordering::Acquire);
    shared
        .mic_flush_after_drag
        .store(keep_flushing, Ordering::Release);
    shared.mic_drag_active.store(false, Ordering::Release);
    keep_flushing
}

fn cancel_mic_drag(shared: &SharedSliderState) {
    let _g = shared.lock_state();
    shared
        .mic_pending_pct
        .store(PENDING_NONE, Ordering::Release);
    shared.mic_drag_active.store(false, Ordering::Release);
    shared.mic_flush_after_drag.store(false, Ordering::Release);
}

/// Computes a bounded relative volume nudge (`delta_half_db > 0` = louder, `< 0` = quieter),
/// clamped to `0x00..=0xAA` and capped upward to `MAX_SAFE_STEP_UP_HALF_DB` from `drag_start_raw`.
fn compute_vol_nudge_target(base_raw: u8, drag_start_raw: u8, delta_half_db: i16) -> (u8, bool) {
    let base = base_raw.min(0xAA);
    let start = drag_start_raw.min(0xAA);
    if delta_half_db <= 0 {
        let mag = u8::try_from(delta_half_db.unsigned_abs()).unwrap_or(0xAA);
        return (base.saturating_add(mag).min(0xAA), false);
    }
    let mag = u8::try_from(delta_half_db).unwrap_or(0xAA);
    let uncapped = base.saturating_sub(mag);
    let drag_floor = start.saturating_sub(MAX_SAFE_STEP_UP_HALF_DB);
    let capped = uncapped.max(drag_floor);
    (capped, uncapped < drag_floor)
}

fn queue_vol_nudge(shared: &SharedSliderState, delta_half_db: i16) -> Option<(u8, bool)> {
    let _g = shared.lock_state();
    if delta_half_db == 0 {
        return None;
    }
    let last_hw = shared.vol_last_hw_raw.load(Ordering::Acquire).min(0xAA);
    if !shared.vol_ui_locked() {
        shared.vol_drag_start_raw.store(last_hw, Ordering::Release);
        shared.vol_cap_hit.store(false, Ordering::Release);
    }
    let stored_start = shared.vol_drag_start_raw.load(Ordering::Acquire);
    let start = if stored_start == PENDING_NONE {
        last_hw
    } else {
        stored_start
    };
    let pending = shared.vol_pending_raw.load(Ordering::Acquire);
    let base = if pending == PENDING_NONE {
        last_hw
    } else {
        pending
    };
    let (target, hit_cap) = compute_vol_nudge_target(base, start, delta_half_db);
    if hit_cap {
        shared.vol_cap_hit.store(true, Ordering::Release);
    }
    shared.vol_pending_raw.store(target, Ordering::Release);
    shared.vol_flush_after_drag.store(true, Ordering::Release);
    Some((target, hit_cap))
}

fn queue_mic_nudge(shared: &SharedSliderState, delta_pct: i16) -> Option<u8> {
    let _g = shared.lock_state();
    if delta_pct == 0 {
        return None;
    }
    let pending = shared.mic_pending_pct.load(Ordering::Acquire);
    let base = if pending != PENDING_NONE {
        i16::from(pending)
    } else {
        let last = shared.mic_last_pct.load(Ordering::Acquire);
        if last == PENDING_NONE {
            return None;
        }
        i16::from(last)
    };
    let next = u8::try_from(base.saturating_add(delta_pct).clamp(0, 100)).unwrap_or(0);
    shared.mic_pending_pct.store(next, Ordering::Release);
    shared.mic_flush_after_drag.store(true, Ordering::Release);
    Some(next)
}

fn should_rearm_vol_error(err: &fosi_c3_core::hid::HidError, retries: u8) -> bool {
    matches!(err, fosi_c3_core::hid::HidError::LockBusy(_)) && retries < VOL_MAX_LOCK_RETRIES
}

fn next_slider_wait(
    shared: &SharedSliderState,
    last_vol_step_at: Option<Instant>,
    last_mic_step_at: Option<Instant>,
    now: Instant,
    vol_lock_retries: u8,
) -> Duration {
    let mut wait: Option<Duration> = None;
    let peek_vol = shared.vol_pending_raw.load(Ordering::Acquire);
    if peek_vol != PENDING_NONE {
        let last_hw = shared.vol_last_hw_raw.load(Ordering::Acquire).min(0xAA);
        let rem = if vol_lock_retries == 0 && peek_vol > last_hw {
            Duration::ZERO
        } else {
            last_vol_step_at
                .map(|t| VOL_TICK_INTERVAL.saturating_sub(now.saturating_duration_since(t)))
                .unwrap_or(Duration::ZERO)
        };
        wait = Some(wait.map_or(rem, |w| w.min(rem)));
    }
    if shared.mic_pending_pct.load(Ordering::Acquire) != PENDING_NONE {
        let rem = last_mic_step_at
            .map(|t| VOL_TICK_INTERVAL.saturating_sub(now.saturating_duration_since(t)))
            .unwrap_or(Duration::ZERO);
        wait = Some(wait.map_or(rem, |w| w.min(rem)));
    }
    wait.unwrap_or(Duration::from_secs(1))
}

fn open_client() -> Result<(RuntimeLock, C3Client<LinuxHidTransport>), fosi_c3_core::hid::HidError>
{
    let lock = RuntimeLock::acquire(&runtime_dir(), LOCK_TIMEOUT)?;
    let devs = discover_devices_at(Path::new("/sys/class/hidraw"));
    let chosen = select_single_device(&devs, None)?;
    let transport = LinuxHidTransport::open(chosen)?;
    Ok((lock, C3Client::new(transport)))
}

#[allow(clippy::too_many_arguments)]
fn resolve_snapshot_from_probe_with_plugins(
    prev: Option<&Snapshot>,
    outcome: ProbeOutcome,
    hw_params_text: String,
    udev_ok: bool,
    alsa: Option<&fosi_c3_core::audio::AlsaStreamInfo>,
    pw: &fosi_c3_core::audio::PipeWireSnapshot,
    banner: String,
    audio_plugins: Option<&AudioPluginAvailability>,
) -> Snapshot {
    match outcome {
        ProbeOutcome::LockBusy => {
            if let Some(last) = prev {
                let mut kept = last.clone();
                kept.hw_params_text = hw_params_text;
                kept.stale_busy = true;
                kept.banner = if banner.is_empty() {
                    "Device busy (lock held) — showing last known state".to_string()
                } else {
                    banner
                };
                return kept;
            }
            let report = evaluate_doctor(&DoctorInput {
                udev_rule_present: udev_ok,
                device_status: None,
                active_preset_bands: None,
                holders: &[],
                alsa,
                pipewire: pw,
                audio_plugins,
            });
            Snapshot {
                status: None,
                bands: Vec::new(),
                hw_params_text,
                fosi_source_available: pw.fosi_source_id.is_some(),
                fosi_source_volume: pw.fosi_source_volume,
                report,
                banner: if banner.is_empty() {
                    "Device busy (lock held) — retrying".to_string()
                } else {
                    banner
                },
                vol_cap_warning: false,
                stale_busy: true,
                profile_names: prev.map(|p| p.profile_names.clone()).unwrap_or_default(),
                has_work_snapshot: prev.is_some_and(|p| p.has_work_snapshot),
                comms_clarity_active: prev.is_some_and(|p| p.comms_clarity_active),
            }
        }
        ProbeOutcome::Error(msg) => {
            let report = evaluate_doctor(&DoctorInput {
                udev_rule_present: udev_ok,
                device_status: None,
                active_preset_bands: None,
                holders: &[],
                alsa,
                pipewire: pw,
                audio_plugins,
            });
            Snapshot {
                status: None,
                bands: Vec::new(),
                hw_params_text,
                fosi_source_available: pw.fosi_source_id.is_some(),
                fosi_source_volume: pw.fosi_source_volume,
                report,
                banner: if banner.is_empty() {
                    format!("Device probe error: {msg}")
                } else {
                    banner
                },
                vol_cap_warning: false,
                stale_busy: false,
                profile_names: prev.map(|p| p.profile_names.clone()).unwrap_or_default(),
                has_work_snapshot: prev.is_some_and(|p| p.has_work_snapshot),
                comms_clarity_active: prev.is_some_and(|p| p.comms_clarity_active),
            }
        }
        ProbeOutcome::Ok {
            status,
            bands,
            holders,
        } => {
            let status = status.map(|b| *b);
            let report = evaluate_doctor(&DoctorInput {
                udev_rule_present: udev_ok,
                device_status: status.as_ref(),
                active_preset_bands: if bands.is_empty() { None } else { Some(&bands) },
                holders: &holders,
                alsa,
                pipewire: pw,
                audio_plugins,
            });
            Snapshot {
                status,
                bands,
                hw_params_text,
                fosi_source_available: pw.fosi_source_id.is_some(),
                fosi_source_volume: pw.fosi_source_volume,
                report,
                banner,
                vol_cap_warning: false,
                stale_busy: false,
                profile_names: prev.map(|p| p.profile_names.clone()).unwrap_or_default(),
                has_work_snapshot: prev.is_some_and(|p| p.has_work_snapshot),
                comms_clarity_active: prev.is_some_and(|p| p.comms_clarity_active),
            }
        }
    }
}

#[cfg(test)]
fn resolve_snapshot_from_probe(
    prev: Option<&Snapshot>,
    outcome: ProbeOutcome,
    hw_params_text: String,
    udev_ok: bool,
    alsa: Option<&fosi_c3_core::audio::AlsaStreamInfo>,
    pw: &fosi_c3_core::audio::PipeWireSnapshot,
    banner: String,
) -> Snapshot {
    resolve_snapshot_from_probe_with_plugins(
        prev,
        outcome,
        hw_params_text,
        udev_ok,
        alsa,
        pw,
        banner,
        None,
    )
}

fn collect_snapshot(prev: Option<&Snapshot>, banner: String) -> Snapshot {
    let udev_ok = udev_rule_exists(Path::new(UDEV_RULE_PATH));
    let alsa = probe_alsa_c3(Path::new("/proc/asound"));
    let hw_params_text = alsa
        .as_ref()
        .and_then(|a| a.hw_params.as_ref())
        .map(|hp| format!("{} {} Hz", hp.format, hp.rate_hz))
        .unwrap_or_else(|| "stream closed".to_string());
    let pw = probe_pipewire();

    let outcome = probe_holders_and_status_checked(
        &runtime_dir(),
        LOCK_TIMEOUT,
        Path::new("/sys/class/hidraw"),
        Path::new("/proc"),
        None,
    );

    let plugins = detect_audio_plugins();
    let mut snap = resolve_snapshot_from_probe_with_plugins(
        prev,
        outcome,
        hw_params_text,
        udev_ok,
        alsa.as_ref(),
        &pw,
        banner,
        Some(&plugins),
    );
    if let Some(cfg_home) = resolve_config_home() {
        snap.comms_clarity_active = has_comms_clarity_conf_at(&cfg_home);
        if let Ok(file) = load_profiles_at(&cfg_home) {
            snap.profile_names = file.profiles.into_iter().map(|p| p.name).collect();
        }
    }
    snap.has_work_snapshot = resolve_state_home()
        .and_then(|s| load_work_snapshot_at(&s).ok().flatten())
        .is_some();
    snap
}

fn norm_to_vol_atten(norm: f32) -> VolumeAtten {
    if !norm.is_finite() {
        return VolumeAtten::HalfDb(0xAA);
    }
    let clamped = norm.clamp(0.0, 1.0);
    // 0.0 -> 0xAA (-85.0 dB), 1.0 -> 0x00 (0.0 dB)
    let raw = ((1.0 - clamped) * 170.0).round() as u8;
    VolumeAtten::HalfDb(raw.min(0xAA))
}

fn resolve_gui_accent(output_muted: bool, is_uac1: bool) -> Color {
    if output_muted {
        Color::from_rgb_u8(0xEF, 0x44, 0x44)
    } else if is_uac1 {
        Color::from_rgb_u8(0xF5, 0x9E, 0x0B)
    } else {
        Color::from_rgb_u8(0x38, 0xBD, 0xF8)
    }
}

fn vol_atten_to_norm(vol: VolumeAtten) -> f32 {
    match vol {
        VolumeAtten::Mute => 0.0,
        VolumeAtten::HalfDb(raw) => (1.0 - (f32::from(raw.min(0xAA)) / 170.0)).clamp(0.0, 1.0),
    }
}

/// Computes the next safe CS43131 attenuation step for smooth `VOL` dragging (`SAFE-SWITCH-001`):
/// - Downward (quieter) steps apply immediately with zero slew limit.
/// - Upward (louder) steps are capped to `+1.0 dB` per 66 ms tick AND `+5.0 dB` total per drag gesture.
fn compute_vol_drag_step(cur_raw: u8, target_raw: u8, drag_start_raw: u8) -> (VolumeAtten, bool) {
    let cur = cur_raw.min(0xAA);
    let target = target_raw.min(0xAA);
    let start = drag_start_raw.min(0xAA);
    if target >= cur {
        return (VolumeAtten::HalfDb(target), false);
    }
    let drag_floor = start.saturating_sub(MAX_SAFE_STEP_UP_HALF_DB);
    let tick_floor = cur.saturating_sub(VOL_UP_SLEW_HALF_DB_PER_TICK);
    let next = target.max(drag_floor).max(tick_floor);
    let hit_drag_cap = target < drag_floor;
    (VolumeAtten::HalfDb(next), hit_drag_cap)
}

fn handle_action(action: GuiAction, shared: &Arc<SharedSliderState>) -> String {
    match action {
        GuiAction::Refresh | GuiAction::SliderTick => String::new(),
        GuiAction::SyncVolAfterDrag => {
            if shared.vol_cap_hit.load(Ordering::Acquire) {
                VOL_CAP_WARNING_MSG.into()
            } else {
                String::new()
            }
        }
        GuiAction::Panic => {
            cancel_vol_drag(shared);
            match open_client() {
                Ok((_l, mut c)) => match c.panic_safe_drop(false) {
                    Ok(()) => {
                        record_stamp("panic");
                        "Dropped to -50.0 dB (Low Gain)".into()
                    }
                    Err(e) => format!("Safe Drop failed: {e}"),
                },
                Err(e) => format!("Device error: {e}"),
            }
        }
        GuiAction::ToggleMute => match open_client() {
            Ok((_l, mut c)) => match c.mute().and_then(|m| c.set_mute(!m, false).map(|_| !m)) {
                Ok(m) => {
                    record_stamp("mute");
                    if m {
                        "Mic muted (HW 177)".into()
                    } else {
                        "Mic unmuted (HW 177)".into()
                    }
                }
                Err(e) => format!("Mic mute error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::ToggleGain => match open_client() {
            Ok((_l, mut c)) => match c.gain() {
                Ok(cur) => {
                    let next = if cur == GainMode::Low {
                        GainMode::High
                    } else {
                        GainMode::Low
                    };
                    match c.set_gain(next, false) {
                        Ok(()) => {
                            record_stamp("gain");
                            format!("Gain set to {:?}", next)
                        }
                        Err(e) => format!("Gain error: {e}"),
                    }
                }
                Err(e) => format!("Gain read error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::ToggleLed => match open_client() {
            Ok((_l, mut c)) => match c.led_enabled().and_then(|on| c.set_led_enabled(!on, false)) {
                Ok(()) => {
                    record_stamp("led");
                    "Main LED toggled".into()
                }
                Err(e) => format!("LED error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::ToggleEq => match open_client() {
            Ok((_l, mut c)) => match c.eq_enabled().and_then(|on| c.set_eq_enabled(!on, false)) {
                Ok(()) => {
                    record_stamp("eq");
                    "HW EQ toggled".into()
                }
                Err(e) => format!("EQ error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::ToggleFps => {
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "Mode switch already in progress...".into();
            }
            let msg = match toggle_game_mode_safe_at(
                &runtime_dir(),
                Path::new("/sys/class/hidraw"),
                GameMode::FpsStepSense,
                false,
            ) {
                Ok(out) => out.message,
                Err(e) => format!("Game mode error: {e}"),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::ToggleSpatial71 => {
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "Mode switch already in progress...".into();
            }
            let msg = match toggle_game_mode_safe_at(
                &runtime_dir(),
                Path::new("/sys/class/hidraw"),
                GameMode::Spatial71,
                false,
            ) {
                Ok(out) => out.message,
                Err(e) => format!("Spatial 7.1 error: {e}"),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::ToggleNr => match open_client() {
            Ok((_l, mut c)) => match c.ns_process().and_then(|on| c.set_ns_process(!on, false)) {
                Ok(on) => {
                    record_stamp("nr");
                    format!("AI NR (FW 193 exp.): {}", if on { "ON" } else { "OFF" })
                }
                Err(e) => format!("AI NR error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::ToggleMonitor => match open_client() {
            Ok((_l, mut c)) => {
                match c
                    .listen_switch()
                    .and_then(|on| c.set_listen_switch(!on, false))
                {
                    Ok(on) => {
                        record_stamp("monitor");
                        format!("Mic Monitor (Sidetone): {}", if on { "ON" } else { "OFF" })
                    }
                    Err(e) => format!("Monitor error: {e}"),
                }
            }
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::SetVoice(mode) => match open_client() {
            Ok((_l, mut c)) => match c.set_ns_voice_mode(mode, false) {
                Ok(vm) => {
                    record_stamp("voice");
                    format!("Voice Change: {}", vm.label())
                }
                Err(e) => format!("Voice error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::SetDrc(target_lvl) => match open_client() {
            Ok((_l, mut c)) => match c.fps_module_enable() {
                Ok(cur) => match target_lvl {
                    None => {
                        let next = fosi_c3_core::proto::FpsModuleEnable { drc: false, ..cur };
                        match c.set_fps_module_enable(next, false) {
                            Ok(_) => {
                                record_stamp("drc");
                                "Blast DRC: OFF".into()
                            }
                            Err(e) => format!("Blast DRC error: {e}"),
                        }
                    }
                    Some(lvl) => match c.set_fps_drc_mode(lvl, false) {
                        Ok(applied_lvl) => {
                            let next = fosi_c3_core::proto::FpsModuleEnable { drc: true, ..cur };
                            match c.set_fps_module_enable(next, false) {
                                Ok(_) => {
                                    record_stamp("drc");
                                    format!("Blast DRC: {}", format_drc_label(true, applied_lvl))
                                }
                                Err(e) => format!("Blast DRC error: {e}"),
                            }
                        }
                        Err(e) => format!("Blast DRC error: {e}"),
                    },
                },
                Err(e) => format!("Blast DRC error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::SwitchUac(target_uac1) => {
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "UAC switch already in progress...".into();
            }
            let msg = match switch_uac_mode_safe_at(
                &runtime_dir(),
                Path::new("/sys/class/hidraw"),
                target_uac1,
                false,
            ) {
                Ok(out) => out.message,
                Err(e) => format!("UAC switch failed: {e}"),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::WorkCallMode => {
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "Mode switch already in progress...".into();
            }
            let msg = match resolve_state_home() {
                Some(state_home) => match apply_work_call_mode_with_snapshot_at(
                    &runtime_dir(),
                    &state_home,
                    Path::new("/sys/class/hidraw"),
                    false,
                    Default::default(),
                ) {
                    Ok(out) => out.message,
                    Err(e) => format!("Work/Call mode failed: {e}"),
                },
                None => "Work/Call mode failed: no absolute XDG_STATE_HOME/HOME".into(),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::WorkCallCommsClarity => {
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "Mode switch already in progress...".into();
            }
            let msg = match (resolve_state_home(), resolve_config_home()) {
                (Some(state_home), Some(cfg_home)) => match apply_work_call_comms_clarity_at(
                    &runtime_dir(),
                    &state_home,
                    &cfg_home,
                    Path::new("/sys/class/hidraw"),
                    false,
                    Default::default(),
                ) {
                    Ok(out) => out.message,
                    Err(e) => format!("Work/Call Comms Clarity failed: {e}"),
                },
                _ => "Work/Call Comms Clarity failed: missing XDG_STATE_HOME/CONFIG_HOME".into(),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::RestoreWorkSnapshot => {
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "Mode switch already in progress...".into();
            }
            let msg = match (resolve_state_home(), resolve_config_home()) {
                (Some(state_home), Some(cfg_home)) => {
                    match restore_work_snapshot_with_comms_cleanup_at(
                        &runtime_dir(),
                        &state_home,
                        &cfg_home,
                        Path::new("/sys/class/hidraw"),
                        false,
                    ) {
                        Ok(out) => out.message,
                        Err(e) => format!("Restore previous failed: {e}"),
                    }
                }
                _ => "Restore previous failed: missing XDG_STATE_HOME/CONFIG_HOME".into(),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::ProfileNew(raw_name) => {
            let Some(cfg_home) = resolve_config_home() else {
                return "Profile error: missing XDG_CONFIG_HOME/HOME".into();
            };
            let clean = match sanitize_profile_name(&raw_name) {
                Ok(n) => n,
                Err(e) => return format!("Invalid profile name: {e}"),
            };
            let mut profile: LocalProfile = mmx_330_pro_work_profile();
            profile.name = clean.clone();
            profile.headphone_model = None;
            match load_profiles_at(&cfg_home).and_then(|mut f| {
                upsert_profile(&mut f, profile)?;
                save_profiles_at(&cfg_home, &f)
            }) {
                Ok(_) => format!("Created profile '{clean}' (Work/Call defaults)"),
                Err(e) => format!("Profile create error: {e}"),
            }
        }
        GuiAction::ProfileSaveCurrent(raw_name) => {
            let Some(cfg_home) = resolve_config_home() else {
                return "Profile error: missing XDG_CONFIG_HOME/HOME".into();
            };
            match open_client() {
                Ok((_l, mut c)) => match c.status() {
                    Ok(st) => match capture_profile_from_status(&raw_name, &st) {
                        Ok(profile) => {
                            let name = profile.name.clone();
                            match load_profiles_at(&cfg_home).and_then(|mut f| {
                                upsert_profile(&mut f, profile)?;
                                save_profiles_at(&cfg_home, &f)
                            }) {
                                Ok(_) => format!("Saved current state as '{name}'"),
                                Err(e) => format!("Profile save error: {e}"),
                            }
                        }
                        Err(e) => format!("Invalid profile: {e}"),
                    },
                    Err(e) => format!("Status error: {e}"),
                },
                Err(e) => format!("Device error: {e}"),
            }
        }
        GuiAction::ProfileApply(name) => {
            let Some(cfg_home) = resolve_config_home() else {
                return "Profile error: missing XDG_CONFIG_HOME/HOME".into();
            };
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "Profile switch already in progress...".into();
            }
            let msg = match load_profiles_at(&cfg_home) {
                Ok(file) => match find_profile(&file, &name) {
                    Some(p) => match apply_profile_at(
                        &runtime_dir(),
                        &cfg_home,
                        Path::new("/sys/class/hidraw"),
                        p,
                        false,
                    ) {
                        Ok(out) => out.message,
                        Err(e) => format!("Apply profile failed: {e}"),
                    },
                    None => format!("Profile '{name}' not found"),
                },
                Err(e) => format!("Load profiles error: {e}"),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::ProfileRename(old_name, new_name) => {
            let Some(cfg_home) = resolve_config_home() else {
                return "Profile error: missing XDG_CONFIG_HOME/HOME".into();
            };
            match load_profiles_at(&cfg_home).and_then(|mut f| {
                let clean_new = rename_profile(&mut f, &old_name, &new_name)?;
                save_profiles_at(&cfg_home, &f)?;
                Ok(clean_new)
            }) {
                Ok(clean_new) => format!("Renamed '{old_name}' -> '{clean_new}'"),
                Err(e) => format!("Profile rename error: {e}"),
            }
        }
        GuiAction::ProfileDelete(name) => {
            let Some(cfg_home) = resolve_config_home() else {
                return "Profile error: missing XDG_CONFIG_HOME/HOME".into();
            };
            match load_profiles_at(&cfg_home).and_then(|mut f| {
                if !delete_profile(&mut f, &name) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("profile '{name}' not found"),
                    ));
                }
                save_profiles_at(&cfg_home, &f)
            }) {
                Ok(_) => format!("Deleted profile '{name}'"),
                Err(e) => format!("Profile delete error: {e}"),
            }
        }
        GuiAction::MusicHiFiMode => {
            let Some(cfg_home) = resolve_config_home() else {
                return "Music/Hi-Fi mode error: missing XDG_CONFIG_HOME/HOME".into();
            };
            if shared.switch_busy.swap(true, Ordering::AcqRel) {
                return "Mode switch already in progress...".into();
            }
            let msg = match apply_music_hifi_mode_at(
                &runtime_dir(),
                &cfg_home,
                Path::new("/sys/class/hidraw"),
                false,
            ) {
                Ok(out) => out.message,
                Err(e) => format!("Music/Hi-Fi mode failed: {e}"),
            };
            shared.switch_busy.store(false, Ordering::Release);
            msg
        }
        GuiAction::CopySafeEq => match open_client() {
            Ok((_l, mut c)) => match c.status() {
                Ok(st) => match c.eq_bands(st.active_preset.index) {
                    Ok(bands) => {
                        let peak =
                            worst_case_peak_boost_db(&bands, &[44_100.0, 48_000.0, 96_000.0]);
                        let safe_preamp = safe_hardware_preamp_db(peak);
                        let target_slot = st.eq_count.predefined;
                        let safe_name = format!("Safe {}", st.active_preset.display_name());
                        match c.write_custom_eq(
                            target_slot,
                            &safe_name,
                            safe_preamp,
                            &bands,
                            false,
                            false,
                        ) {
                            Ok(()) => {
                                record_stamp("eq-copy-safe");
                                format!(
                                    "Copied safe EQ to slot {target_slot} (preamp {safe_preamp} dB)"
                                )
                            }
                            Err(e) => format!("Copy safe error: {e}"),
                        }
                    }
                    Err(e) => format!("Read EQ bands error: {e}"),
                },
                Err(e) => format!("Status error: {e}"),
            },
            Err(e) => format!("Device error: {e}"),
        },
        GuiAction::DisablePwPeq => match remove_pw_hybrid_peq_conf(false) {
            Ok(Some(_)) => "Removed PipeWire 60-fosi-c3-peq.conf".into(),
            Ok(None) => "PipeWire PEQ conf not present".into(),
            Err(e) => format!("Remove PW PEQ error: {e}"),
        },
        GuiAction::RunFix(id) => match id.as_str() {
            "uac1_mic_hidden_by_profile" => match enable_fosi_duplex_profile() {
                Ok(()) => "Switched PipeWire profile to Duplex".into(),
                Err(e) => format!("Duplex fix failed: {e}"),
            },
            "pw_allowed_rates" => match tune_pw_allowed_rates(false) {
                Ok((_, true)) => "Allowed rates written & applied live (no restart needed)".into(),
                Ok((_, false)) => "Wrote 50-fosi-c3-rates.conf — restart PipeWire to apply".into(),
                Err(e) => format!("Rates fix failed: {e}"),
            },
            "double_attenuation" => match open_client() {
                Ok((_l, mut c)) => match stage_pipewire_unity(&mut c, false, false) {
                    Ok((vol, _)) => {
                        record_stamp("vol");
                        format!("Staged PipeWire Unity (C3 at {vol})")
                    }
                    Err(e) => format!("Unity fix failed: {e}"),
                },
                Err(e) => format!("Device error: {e}"),
            },
            "double_eq" => match open_client() {
                Ok((_l, mut c)) => match c.set_eq_enabled(false, false) {
                    Ok(()) => {
                        record_stamp("eq");
                        "HW EQ disabled".into()
                    }
                    Err(e) => format!("Disable HW EQ error: {e}"),
                },
                Err(e) => format!("Device error: {e}"),
            },
            other => format!("No automatic fix for '{other}'"),
        },
    }
}

fn apply_snapshot(ui: &MainWindow, snap: Snapshot, shared: &SharedSliderState) {
    ui.set_hw_params_label(snap.hw_params_text.into());
    ui.set_calls_grade(snap.report.calls_grade.clone().into());
    ui.set_music_grade(snap.report.music_grade.clone().into());
    ui.set_status_banner(snap.banner.into());
    ui.set_switch_busy(shared.switch_busy.load(Ordering::Acquire));
    ui.set_vol_cap_warning(snap.vol_cap_warning);

    let mut warn_count = 0_i32;
    let diag_rows: Vec<DiagnosticRow> = snap
        .report
        .items
        .iter()
        .map(|d| {
            let sev = match d.severity {
                Severity::Ok => "Ok",
                Severity::Notice => "Notice",
                Severity::Warn => {
                    warn_count += 1;
                    "Warn"
                }
                Severity::Critical => {
                    warn_count += 1;
                    "Critical"
                }
            };
            let fix_label = match d.id.as_str() {
                "uac1_mic_hidden_by_profile" => Some("Fix Duplex"),
                "pw_allowed_rates" => Some("Tune Rates"),
                "double_attenuation" => Some("Stage Unity"),
                "double_eq" => Some("Disable HW EQ"),
                _ => None,
            };
            DiagnosticRow {
                id: d.id.clone().into(),
                severity: sev.into(),
                title: d.title.clone().into(),
                detail: d.detail.clone().into(),
                fixable: fix_label.is_some(),
                fix_label: fix_label.unwrap_or("").into(),
            }
        })
        .collect();
    ui.set_warn_count(warn_count);
    ui.set_diagnostics(ModelRc::from(Rc::new(VecModel::from(diag_rows))));

    let preamp_db = snap
        .status
        .as_ref()
        .map(|s| s.active_preset.preamp_db)
        .unwrap_or(0);
    let fs_hz = snap
        .status
        .as_ref()
        .map(|s| {
            if s.uac_mode.is_uac1() {
                48_000.0
            } else {
                96_000.0
            }
        })
        .unwrap_or(48_000.0);

    if let Some(st) = &snap.status {
        let is_uac1 = st.uac_mode.is_uac1();
        let output_muted = st.volume == VolumeAtten::Mute;
        let accent = resolve_gui_accent(output_muted, is_uac1);
        ui.set_connected(true);
        ui.set_is_uac1(is_uac1);
        ui.set_write_certified(st.write_certified);
        ui.set_uac_label(st.uac_mode.display_name().into());
        ui.set_mic_test_hint(mic_test_hint(is_uac1, snap.fosi_source_available).into());
        ui.set_fw_label(format!("FW {}", st.firmware).into());
        ui.set_preset_label(
            format!(
                "Preset [{}]: {} ({})",
                st.active_preset.index,
                st.active_preset.display_name(),
                if st.active_preset.index >= st.eq_count.predefined {
                    "RW"
                } else {
                    "RO"
                }
            )
            .into(),
        );
        ui.set_accent_color(accent);
        match st.volume {
            VolumeAtten::HalfDb(raw) => shared.vol_last_hw_raw.store(raw, Ordering::Release),
            VolumeAtten::Mute => shared.vol_last_hw_raw.store(0xAA, Ordering::Release),
        }
        if !shared.vol_ui_locked() {
            ui.set_vol_norm(vol_atten_to_norm(st.volume));
            ui.set_vol_db_label(format_vol_db_label(st.volume).into());
        }
        ui.set_fosi_source_available(is_uac1 && snap.fosi_source_available);
        if is_uac1 && snap.fosi_source_available {
            let vol = snap.fosi_source_volume.unwrap_or(1.0).clamp(0.0, 1.0);
            shared
                .mic_last_pct
                .store(norm_to_mic_pct(vol as f32), Ordering::Release);
        } else {
            shared.mic_last_pct.store(PENDING_NONE, Ordering::Release);
        }
        if !shared.mic_ui_locked() {
            if is_uac1 && snap.fosi_source_available {
                let vol = snap.fosi_source_volume.unwrap_or(1.0).clamp(0.0, 1.0);
                ui.set_mic_norm(vol as f32);
                ui.set_mic_label(format!("{:.0}% PW", vol * 100.0).into());
            } else if is_uac1 {
                ui.set_mic_norm(0.0);
                ui.set_mic_label("No PW mic".into());
            } else {
                ui.set_mic_norm(0.0);
                ui.set_mic_label("No mic (UAC 2.0)".into());
            }
        }
        ui.set_nr_available(is_uac1 && st.ns_process.is_some());
        ui.set_nr_enabled(st.ns_process.unwrap_or(false));
        ui.set_monitor_available(is_uac1 && st.listen_switch.is_some());
        ui.set_monitor_enabled(st.listen_switch.unwrap_or(false));
        ui.set_voice_available(is_uac1 && st.ns_voice_mode.is_some());
        let vm = st.ns_voice_mode.unwrap_or(VoiceMode::Original);
        ui.set_voice_label(vm.label().into());
        ui.set_voice_index(voice_index_from_mode(vm));
        ui.set_drc_available(is_uac1 && st.fps_module_enable.is_some());
        let drc_on = st.fps_module_enable.is_some_and(|m| m.drc);
        let max_lvl = max_drc_level(st.firmware).unwrap_or(1);
        let mut drc_opts: Vec<SharedString> = vec!["OFF".into()];
        for lvl in 0..=max_lvl {
            drc_opts.push(format_drc_label(true, lvl).into());
        }
        if ui.get_drc_options().row_count() != drc_opts.len() {
            ui.set_drc_options(ModelRc::from(Rc::new(VecModel::from(drc_opts))));
        }
        ui.set_drc_enabled(drc_on);
        ui.set_drc_label(format_drc_label(drc_on, st.fps_drc_mode.unwrap_or(0)).into());
        ui.set_drc_index(drc_index_from_state(
            drc_on,
            st.fps_drc_mode.unwrap_or(0),
            max_lvl,
        ));
        ui.set_muted(st.muted);
        ui.set_output_muted(output_muted);
        ui.set_high_gain(st.gain == GainMode::High);
        ui.set_eq_enabled(st.eq_enabled);
        ui.set_led_enabled(st.led_enabled);
        ui.set_fps_active(st.game_mode == GameMode::FpsStepSense);
        ui.set_spatial71_active(st.game_mode == GameMode::Spatial71);
        ui.set_uac_pcm_active(true);
        ui.set_peq_slot_index(i32::from(st.active_preset.index));
        ui.set_peq_preamp_db(preamp_db);
    } else {
        ui.set_connected(false);
        ui.set_is_uac1(false);
        ui.set_write_certified(false);
        ui.set_uac_label(if snap.stale_busy { "BUSY" } else { "OFFLINE" }.into());
        ui.set_mic_test_hint(mic_test_hint(false, false).into());
        ui.set_fw_label("FW —".into());
        ui.set_preset_label("Preset: —".into());
        ui.set_accent_color(Color::from_rgb_u8(0x64, 0x74, 0x8B));
        if !shared.vol_ui_locked() {
            ui.set_vol_db_label("—".into());
        }
        ui.set_fosi_source_available(false);
        shared.mic_last_pct.store(PENDING_NONE, Ordering::Release);
        if !shared.mic_ui_locked() {
            ui.set_mic_label("Offline".into());
        }
        ui.set_nr_available(false);
        ui.set_nr_enabled(false);
        ui.set_monitor_available(false);
        ui.set_monitor_enabled(false);
        ui.set_voice_available(false);
        ui.set_voice_label("original".into());
        ui.set_voice_index(0);
        ui.set_drc_available(false);
        ui.set_drc_enabled(false);
        ui.set_drc_label("OFF".into());
        ui.set_drc_index(0);
        ui.set_output_muted(false);
        ui.set_uac_pcm_active(false);
    }

    let prof_items: Vec<SharedString> = snap
        .profile_names
        .iter()
        .map(|s| SharedString::from(s.as_str()))
        .collect();
    let prev_idx = ui.get_selected_profile_index();
    let next_idx = if prof_items.is_empty() {
        -1
    } else if prev_idx >= 0 && (prev_idx as usize) < prof_items.len() {
        prev_idx
    } else {
        0
    };
    if ui.get_profile_names().iter().collect::<Vec<_>>() != prof_items {
        ui.set_profile_names(ModelRc::from(Rc::new(VecModel::from(prof_items))));
    }
    ui.set_selected_profile_index(next_idx);
    ui.set_has_work_snapshot(snap.has_work_snapshot);
    ui.set_comms_clarity_active(snap.comms_clarity_active);

    let peak = worst_case_peak_boost_db(&snap.bands, &[44_100.0, 48_000.0, 96_000.0]);
    let net = f64::from(preamp_db) + peak;
    ui.set_peq_peak_label(SharedString::from(format!("Peak: {net:+.2} dB")));
    ui.set_peq_clipping(net > 0.05);

    let band_rows: Vec<EqBandRow> = snap
        .bands
        .iter()
        .enumerate()
        .map(|(i, b)| EqBandRow {
            index: i as i32,
            freq: format!("{:.0} Hz", b.freq_hz).into(),
            gain: format!("{:+.1} dB", b.gain_db).into(),
            q: format!("Q {:.2}", b.q).into(),
            active: b.is_active(),
        })
        .collect();
    ui.set_peq_bands(ModelRc::from(Rc::new(VecModel::from(band_rows))));

    let rgba = render_peq_rgba(&snap.bands, preamp_db, fs_hz);
    let mut pixel_buf = SharedPixelBuffer::<Rgba8Pixel>::new(PLOT_WIDTH as u32, PLOT_HEIGHT as u32);
    pixel_buf.make_mut_bytes().copy_from_slice(&rgba);
    ui.set_peq_image(Image::from_rgba8(pixel_buf));
}

#[derive(Clone, Default)]
struct AppUpdateContext {
    origin: InstallOrigin,
    repo_root: Option<PathBuf>,
    latest_version: Option<String>,
    release_url: String,
    clickable: bool,
}

fn should_trigger_app_update(busy: bool, ctx: &AppUpdateContext) -> bool {
    !busy && ctx.clickable && ctx.latest_version.is_some()
}

fn run_app_update_action(ctx: &AppUpdateContext) -> Result<(String, bool), String> {
    match ctx.origin {
        InstallOrigin::GitHubClone => {
            let root = ctx
                .repo_root
                .as_deref()
                .ok_or_else(|| "missing repository root for git update".to_string())?;
            let ver = ctx
                .latest_version
                .as_deref()
                .ok_or_else(|| "missing target release version".to_string())?;
            execute_git_update_at(root, ver).map(|msg| (msg, true))
        }
        InstallOrigin::Standalone => {
            if !is_allowed_release_url(&ctx.release_url) {
                return Err("refusing non-allowlisted release URL".into());
            }
            let status = fosi_c3_core::exec::new_std_command("xdg-open")
                .map_err(|e| format!("failed to resolve xdg-open: {e}"))?
                .args([ctx.release_url.as_str()])
                .status()
                .map_err(|e| format!("failed to launch xdg-open: {e}"))?;
            if !status.success() {
                return Err(format!("xdg-open exited with {status}"));
            }
            Ok((
                "Opened GitHub Releases — verify SHA256SUMS before installing".into(),
                false,
            ))
        }
        InstallOrigin::Local => {
            Err("local build without allowlisted origin — inspect GitHub Releases manually".into())
        }
    }
}

fn parse_proc_status_uid(status_text: &str) -> Option<u32> {
    status_text
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|tok| tok.parse::<u32>().ok())
}

fn find_own_uid_pids_at(proc_root: &Path, comm_name: &str, uid: u32, exclude_pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == exclude_pid {
            continue;
        }
        let comm_ok =
            std::fs::read_to_string(entry.path().join("comm")).is_ok_and(|s| s.trim() == comm_name);
        if !comm_ok {
            continue;
        }
        let uid_ok = std::fs::read_to_string(entry.path().join("status"))
            .is_ok_and(|s| parse_proc_status_uid(&s) == Some(uid));
        if uid_ok {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

fn send_sigterm_if_valid(pid: u32) -> bool {
    let Ok(pid_i32) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid_i32 <= 0 {
        return false;
    }
    // SAFETY: `pid_i32` is strictly positive (> 0), avoiding process-group/broadcast semantics of 0 or -1.
    unsafe { libc::kill(pid_i32, libc::SIGTERM) == 0 }
}

fn spawn_restart_after_update(repo_root: &Path) {
    let tray_bin = repo_root.join("target/release/fosi-c3-tray");
    let gui_bin = repo_root.join("target/release/fosi-c3-gui");
    let uid = current_euid();
    let self_pid = std::process::id();
    let proc_root = Path::new("/proc");
    for pid in find_own_uid_pids_at(proc_root, "fosi-c3-tray", uid, self_pid) {
        let _ = send_sigterm_if_valid(pid);
    }
    for _ in 0..20 {
        if find_own_uid_pids_at(proc_root, "fosi-c3-tray", uid, self_pid).is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if tray_bin.is_file() {
        match fosi_c3_core::exec::new_self_command(&tray_bin) {
            Ok(mut cmd) => {
                use std::os::unix::process::CommandExt;
                use std::process::Stdio;
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0);
                if let Err(e) = cmd.spawn() {
                    eprintln!("fosi-c3-gui: failed to restart fosi-c3-tray: {e}");
                }
            }
            Err(e) => eprintln!("fosi-c3-gui: refusing tray restart: {e}"),
        }
    }
    if gui_bin.is_file() {
        match fosi_c3_core::exec::new_self_command(&gui_bin) {
            Ok(mut cmd) => {
                use std::os::unix::process::CommandExt;
                use std::process::Stdio;
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0);
                if let Err(e) = cmd.spawn() {
                    eprintln!("fosi-c3-gui: failed to restart fosi-c3-gui: {e}");
                }
            }
            Err(e) => eprintln!("fosi-c3-gui: refusing gui restart: {e}"),
        }
    }
}

fn apply_app_update_view(ui: &MainWindow, view: &AppUpdateView) {
    ui.set_app_version_label(view.chip_label.clone().into());
    ui.set_app_update_clickable(view.clickable);
    ui.set_app_update_tooltip(view.tooltip.clone().into());
}

fn sibling_tray_path(self_exe: &Path) -> Option<PathBuf> {
    Some(self_exe.parent()?.join("fosi-c3-tray"))
}

fn should_spawn_tray(no_tray_flag: bool, tray_pids: &[u32], tray_exists: bool) -> bool {
    !no_tray_flag && tray_pids.is_empty() && tray_exists
}

fn ensure_tray_running(no_tray_flag: bool) {
    if no_tray_flag {
        return;
    }
    let Ok(self_exe) = std::env::current_exe() else {
        return;
    };
    let Some(tray_bin) = sibling_tray_path(&self_exe) else {
        return;
    };
    let tray_pids = find_own_uid_pids_at(
        Path::new("/proc"),
        "fosi-c3-tray",
        current_euid(),
        std::process::id(),
    );
    if !should_spawn_tray(no_tray_flag, &tray_pids, tray_bin.is_file()) {
        return;
    }
    match fosi_c3_core::exec::new_self_command(&tray_bin) {
        Ok(mut cmd) => {
            use std::os::unix::process::CommandExt;
            use std::process::Stdio;
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            if let Err(e) = cmd.spawn() {
                eprintln!("fosi-c3-gui: failed to start fosi-c3-tray: {e}");
            }
        }
        Err(e) => eprintln!("fosi-c3-gui: refusing fosi-c3-tray auto-launch: {e}"),
    }
}

fn main() {
    if let Err(msg) = check_not_root(current_euid()) {
        eprintln!("error: fosi-c3-gui: {msg} (root breaks user PipeWire/D-Bus/Wayland sessions)");
        std::process::exit(1);
    }
    let _gui_lock = match SingleInstanceLock::try_acquire(&runtime_dir(), "fosi-c3-gui") {
        SingleInstanceOutcome::Acquired(lock) => lock,
        SingleInstanceOutcome::Busy => {
            eprintln!("fosi-c3-gui is already running (lock busy)");
            return;
        }
        SingleInstanceOutcome::Error(e) => {
            eprintln!("error: failed to acquire GUI lock: {e}");
            std::process::exit(1);
        }
    };
    let no_tray = std::env::args().skip(1).any(|a| a == "--no-tray");
    ensure_tray_running(no_tray);

    let ui = match MainWindow::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: failed to initialize Slint UI: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = slint::set_xdg_app_id("fosi-c3-gui") {
        eprintln!("fosi-c3-gui: failed to set XDG app id: {e}");
    }
    let icon_rgba = render_icon_rgba(IconState::Uac2HiRes, 64);
    let mut icon_buf = SharedPixelBuffer::<Rgba8Pixel>::new(64, 64);
    icon_buf.make_mut_bytes().copy_from_slice(&icon_rgba);
    ui.set_app_icon(Image::from_rgba8(icon_buf));
    ui.set_mic_test_short_label(MIC_TEST_LABEL_SHORT.into());
    ui.set_mic_test_full_label(MIC_TEST_LABEL_FULL.into());
    ui.set_mic_test_hint(mic_test_hint(false, false).into());
    ui.set_mode_work_label(MODE_WORK_CALL_LABEL.into());
    ui.set_mode_work_comms_label(MODE_WORK_COMMS_CLARITY_LABEL.into());
    ui.set_mode_music_label(MODE_MUSIC_HIFI_LABEL.into());
    ui.set_switch_uac1_label(SWITCH_UAC1_ONLY_LABEL.into());
    ui.set_switch_uac2_label(SWITCH_UAC2_ONLY_LABEL.into());

    let initial_update_view =
        format_app_update_view(fosi_c3_core::VERSION, None, None, InstallOrigin::Local);
    apply_app_update_view(&ui, &initial_update_view);
    let update_ctx = Arc::new(Mutex::new(AppUpdateContext::default()));
    let update_busy = Arc::new(AtomicBool::new(false));
    let pending_restart_root: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    {
        let w = ui.as_weak();
        let ctx_bg = Arc::clone(&update_ctx);
        if let Err(e) = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let (origin, repo_root) = detect_install_origin();
                let outcome = check_upstream_release_detailed(false);
                if let Some(ref w) = outcome.cache_warning {
                    eprintln!("fosi-c3-gui: release cache warning: {w}");
                }
                if let Some(ref err) = outcome.error {
                    eprintln!("fosi-c3-gui: release check failed: {err}");
                }
                let status_note = outcome.status_note();
                let rel = outcome.release.as_ref();
                let view = format_app_update_view_with_status(
                    fosi_c3_core::VERSION,
                    rel.map(|r| r.tag_name.as_str()),
                    rel.map(|r| r.html_url.as_str()),
                    origin,
                    status_note.as_deref(),
                );
                match ctx_bg.lock() {
                    Ok(mut guard) => {
                        *guard = AppUpdateContext {
                            origin,
                            repo_root,
                            latest_version: view.latest_version.clone(),
                            release_url: view.release_url.clone(),
                            clickable: view.clickable,
                        };
                    }
                    Err(e) => eprintln!("fosi-c3-gui: update_ctx lock poisoned: {e}"),
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = w.upgrade() {
                        apply_app_update_view(&app, &view);
                    }
                });
            })
        {
            eprintln!("fosi-c3-gui: failed to spawn update-check thread: {e}");
        }
    }
    {
        let w = ui.as_weak();
        let ctx_click = Arc::clone(&update_ctx);
        let busy = Arc::clone(&update_busy);
        let restart_click = Arc::clone(&pending_restart_root);
        ui.on_app_update_clicked(move || {
            let snap_ctx = match ctx_click.lock() {
                Ok(g) => g.clone(),
                Err(e) => {
                    eprintln!("fosi-c3-gui: update_ctx lock poisoned: {e}");
                    return;
                }
            };
            if !should_trigger_app_update(busy.load(Ordering::Acquire), &snap_ctx) {
                return;
            }
            if busy.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_app_update_busy(true);
                app.set_status_banner("Checking & applying app update...".into());
            }
            let busy_bg = Arc::clone(&busy);
            let w_bg = w.clone();
            let restart_bg = Arc::clone(&restart_click);
            if let Err(e) = std::thread::Builder::new()
                .name("app-update".into())
                .spawn(move || {
                    let res = run_app_update_action(&snap_ctx);
                    busy_bg.store(false, Ordering::Release);
                    match res {
                        Ok((msg, should_restart)) => {
                            let restart_queued =
                                if should_restart && let Some(root) = snap_ctx.repo_root.clone() {
                                    match restart_bg.lock() {
                                        Ok(mut guard) => {
                                            *guard = Some(root);
                                            true
                                        }
                                        Err(e) => {
                                            eprintln!("fosi-c3-gui: restart lock poisoned: {e}");
                                            false
                                        }
                                    }
                                } else {
                                    false
                                };
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(app) = w_bg.upgrade() {
                                    app.set_app_update_busy(false);
                                    app.set_status_banner(msg.into());
                                    if restart_queued {
                                        let _ = slint::quit_event_loop();
                                    }
                                }
                            });
                        }
                        Err(err) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(app) = w_bg.upgrade() {
                                    app.set_app_update_busy(false);
                                    app.set_status_banner(
                                        format!("App update failed: {err}").into(),
                                    );
                                }
                            });
                        }
                    }
                })
            {
                busy.store(false, Ordering::Release);
                if let Some(app) = w.upgrade() {
                    app.set_app_update_busy(false);
                    app.set_status_banner(format!("App update spawn error: {e}").into());
                }
            }
        });
    }

    let (tx, rx) = mpsc::channel::<GuiAction>();
    let watch_tx = tx.clone();
    let _stamp_watcher = spawn_stamp_watcher(runtime_dir(), move || {
        watch_tx.send(GuiAction::Refresh).is_ok()
    });
    let shared = Arc::new(SharedSliderState::new());
    let shared_worker = Arc::clone(&shared);
    let ui_weak = ui.as_weak();

    let process_pending_sliders =
        |shared_worker: &Arc<SharedSliderState>,
         ui_weak: &slint::Weak<MainWindow>,
         vol_lock_retries: &mut u8,
         last_vol_step_at: &mut Option<Instant>,
         last_mic_step_at: &mut Option<Instant>| {
            // VOL Phase 1: claim pending target + in-flight marker under lock_state().
            let claimed_vol = {
                let _g = shared_worker.lock_state();
                let now = Instant::now();
                let vol_due = last_vol_step_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= VOL_TICK_INTERVAL);
                let peek_vol = shared_worker.vol_pending_raw.load(Ordering::Acquire);
                let last_hw = shared_worker
                    .vol_last_hw_raw
                    .load(Ordering::Acquire)
                    .min(0xAA);
                let vol_is_downward =
                    *vol_lock_retries == 0 && peek_vol != PENDING_NONE && peek_vol > last_hw;
                if peek_vol != PENDING_NONE
                    && (vol_due || vol_is_downward)
                    && shared_worker.vol_ui_locked()
                {
                    shared_worker
                        .vol_pending_raw
                        .store(PENDING_NONE, Ordering::Release);
                    shared_worker.vol_in_flight.store(true, Ordering::Release);
                    let drag_start = shared_worker.vol_drag_start_raw.load(Ordering::Acquire);
                    Some((peek_vol, drag_start))
                } else {
                    None
                }
            };

            // VOL Phase 2 & 3: perform HID I/O outside lock_state(), then commit atomically.
            if let Some((pending_vol, drag_start)) = claimed_vol {
                let io_res = open_client().and_then(|(_l, mut c)| {
                    let cur = c.volume()?;
                    let cur_raw = match cur {
                        VolumeAtten::HalfDb(r) => r,
                        VolumeAtten::Mute => 0xAA,
                    };
                    let start_raw = if drag_start == PENDING_NONE {
                        cur_raw
                    } else {
                        drag_start
                    };
                    let (step_target, hit_cap) =
                        compute_vol_drag_step(cur_raw, pending_vol, start_raw);
                    let applied = c.set_volume_checked(step_target, false, false)?;
                    Ok((applied, hit_cap))
                });

                let mut ui_vol_update: Option<(VolumeAtten, bool, bool, Option<String>, bool)> =
                    None;
                {
                    let _g = shared_worker.lock_state();
                    shared_worker.vol_in_flight.store(false, Ordering::Release);
                    match io_res {
                        Ok((applied, hit_cap)) => {
                            *vol_lock_retries = 0;
                            *last_vol_step_at = Some(Instant::now());
                            match applied {
                                VolumeAtten::HalfDb(r) => {
                                    shared_worker.vol_last_hw_raw.store(r, Ordering::Release);
                                }
                                VolumeAtten::Mute => {
                                    shared_worker.vol_last_hw_raw.store(0xAA, Ordering::Release);
                                }
                            }
                            if shared_worker.vol_ui_locked() {
                                shared_worker.vol_cap_hit.store(hit_cap, Ordering::Release);
                            }
                            let should_rearm = matches!(applied, VolumeAtten::HalfDb(r) if r != pending_vol)
                                && !hit_cap
                                && shared_worker.vol_ui_locked();
                            let done = if should_rearm {
                                if shared_worker.vol_pending_raw.load(Ordering::Acquire)
                                    == PENDING_NONE
                                {
                                    shared_worker
                                        .vol_pending_raw
                                        .store(pending_vol, Ordering::Release);
                                }
                                false
                            } else {
                                true
                            };
                            let finish_flush = done
                                && shared_worker.vol_pending_raw.load(Ordering::Acquire)
                                    == PENDING_NONE
                                && !shared_worker.vol_drag_active.load(Ordering::Acquire);
                            if finish_flush {
                                shared_worker
                                    .vol_flush_after_drag
                                    .store(false, Ordering::Release);
                                shared_worker
                                    .vol_drag_start_raw
                                    .store(PENDING_NONE, Ordering::Release);
                            }
                            let sync_norm = hit_cap || finish_flush;
                            let banner = hit_cap.then(|| VOL_CAP_WARNING_MSG.to_string());
                            ui_vol_update = Some((applied, hit_cap, sync_norm, banner, true));
                        }
                        Err(e) => {
                            if should_rearm_vol_error(&e, *vol_lock_retries)
                                && shared_worker.vol_ui_locked()
                            {
                                *vol_lock_retries += 1;
                                *last_vol_step_at = Some(Instant::now());
                                if shared_worker.vol_pending_raw.load(Ordering::Acquire)
                                    == PENDING_NONE
                                {
                                    shared_worker
                                        .vol_pending_raw
                                        .store(pending_vol, Ordering::Release);
                                }
                            } else {
                                *vol_lock_retries = 0;
                                if !shared_worker.vol_drag_active.load(Ordering::Acquire)
                                    && shared_worker.vol_pending_raw.load(Ordering::Acquire)
                                        == PENDING_NONE
                                {
                                    shared_worker
                                        .vol_flush_after_drag
                                        .store(false, Ordering::Release);
                                    shared_worker
                                        .vol_drag_start_raw
                                        .store(PENDING_NONE, Ordering::Release);
                                }
                                let msg = format!("Volume guard: {e}");
                                eprintln!("fosi-c3-gui: {msg}");
                                let revert = VolumeAtten::HalfDb(
                                    shared_worker
                                        .vol_last_hw_raw
                                        .load(Ordering::Acquire)
                                        .min(0xAA),
                                );
                                let cap_warn = shared_worker.vol_cap_hit.load(Ordering::Acquire);
                                ui_vol_update = Some((revert, cap_warn, true, Some(msg), false));
                            }
                        }
                    }
                }
                if let Some((vol_val, cap_warn, sync_norm, banner, wrote_hw)) = ui_vol_update {
                    if wrote_hw {
                        record_stamp("vol");
                    }
                    let w = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = w.upgrade() {
                            app.set_vol_cap_warning(cap_warn);
                            app.set_vol_db_label(format_vol_db_label(vol_val).into());
                            if sync_norm {
                                app.set_vol_norm(vol_atten_to_norm(vol_val));
                            }
                            if let Some(msg) = banner {
                                app.set_status_banner(msg.into());
                            }
                        }
                    });
                }
            }

            // MIC Phase 1: claim pending percentage + in-flight marker under lock_state().
            let claimed_mic = {
                let _g = shared_worker.lock_state();
                let mic_due = last_mic_step_at.is_none_or(|t| {
                    Instant::now().saturating_duration_since(t) >= VOL_TICK_INTERVAL
                });
                let peek_mic = shared_worker.mic_pending_pct.load(Ordering::Acquire);
                if peek_mic != PENDING_NONE && mic_due {
                    shared_worker
                        .mic_pending_pct
                        .store(PENDING_NONE, Ordering::Release);
                    shared_worker.mic_in_flight.store(true, Ordering::Release);
                    Some(peek_mic)
                } else {
                    None
                }
            };

            // MIC Phase 2 & 3: invoke PipeWire outside lock_state(), then commit atomically.
            if let Some(pending_mic) = claimed_mic {
                *last_mic_step_at = Some(Instant::now());
                let pw = probe_pipewire();
                let res = match pw.fosi_source_id {
                    Some(src_id) => set_pw_source_volume(src_id, f64::from(pending_mic) / 100.0)
                        .map_err(|e| format!("Mic volume error: {e}")),
                    None => Err("PipeWire mic source unavailable".to_string()),
                };
                enum MicUiUpdate {
                    Ok { pct: u8, sync_norm: bool },
                    Err { msg: String, revert_pct: u8 },
                }
                let ui_mic = {
                    let _g = shared_worker.lock_state();
                    shared_worker.mic_in_flight.store(false, Ordering::Release);
                    match res {
                        Ok(()) => {
                            shared_worker
                                .mic_last_pct
                                .store(pending_mic, Ordering::Release);
                            let done = shared_worker.mic_pending_pct.load(Ordering::Acquire)
                                == PENDING_NONE
                                && !shared_worker.mic_drag_active.load(Ordering::Acquire);
                            if done {
                                shared_worker
                                    .mic_flush_after_drag
                                    .store(false, Ordering::Release);
                            }
                            MicUiUpdate::Ok {
                                pct: pending_mic,
                                sync_norm: done,
                            }
                        }
                        Err(msg) => {
                            eprintln!("fosi-c3-gui: {msg}");
                            if !shared_worker.mic_drag_active.load(Ordering::Acquire)
                                && shared_worker.mic_pending_pct.load(Ordering::Acquire)
                                    == PENDING_NONE
                            {
                                shared_worker
                                    .mic_flush_after_drag
                                    .store(false, Ordering::Release);
                            }
                            let revert_pct = shared_worker.mic_last_pct.load(Ordering::Acquire);
                            MicUiUpdate::Err { msg, revert_pct }
                        }
                    }
                };
                let w = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = w.upgrade() {
                        match ui_mic {
                            MicUiUpdate::Ok { pct, sync_norm } => {
                                app.set_mic_label(format!("{pct}% PW").into());
                                if sync_norm {
                                    app.set_mic_norm(f32::from(pct) / 100.0);
                                }
                            }
                            MicUiUpdate::Err { msg, revert_pct } => {
                                if revert_pct != PENDING_NONE {
                                    app.set_mic_norm(f32::from(revert_pct) / 100.0);
                                    app.set_mic_label(format!("{revert_pct}% PW").into());
                                } else {
                                    app.set_mic_label("N/A".into());
                                }
                                app.set_status_banner(msg.into());
                            }
                        }
                    }
                });
            }
        };

    if let Err(e) = std::thread::Builder::new()
        .name("hid-worker".into())
        .spawn(move || {
            // Initial fetch
            let init_presence = probe_device_presence_at(Path::new("/sys/class/hidraw"));
            let init = collect_snapshot(None, String::new());
            let mut last_snap = init.clone();
            let mut last_hw = init.hw_params_text.clone();
            let mut hotplug = HotplugTracker::from_initial(init_presence, init.status.is_some());
            let mut vol_lock_retries: u8 = 0;
            let mut last_vol_step_at: Option<Instant> = None;
            let mut last_mic_step_at: Option<Instant> = None;
            let w = ui_weak.clone();
            let sh = Arc::clone(&shared_worker);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = w.upgrade() {
                    apply_snapshot(&app, init, &sh);
                }
            });
            loop {
                let has_pending = shared_worker.vol_pending_raw.load(Ordering::Acquire)
                    != PENDING_NONE
                    || shared_worker.mic_pending_pct.load(Ordering::Acquire) != PENDING_NONE;
                let wait = next_slider_wait(
                    &shared_worker,
                    last_vol_step_at,
                    last_mic_step_at,
                    Instant::now(),
                    vol_lock_retries,
                );
                match rx.recv_timeout(wait) {
                    Ok(GuiAction::SliderTick) => {
                        shared_worker
                            .slider_wake_queued
                            .store(false, Ordering::Release);
                        process_pending_sliders(
                            &shared_worker,
                            &ui_weak,
                            &mut vol_lock_retries,
                            &mut last_vol_step_at,
                            &mut last_mic_step_at,
                        );
                    }
                    Ok(action) => {
                        let banner = handle_action(action, &shared_worker);
                        let probed_presence =
                            probe_device_presence_at(Path::new("/sys/class/hidraw"));
                        let mut snap = collect_snapshot(Some(&last_snap), banner);
                        snap.vol_cap_warning = shared_worker.vol_cap_hit.load(Ordering::Acquire);
                        last_hw = snap.hw_params_text.clone();
                        hotplug.record_probe(probed_presence, snap.status.is_some());
                        last_snap = snap.clone();
                        let w = ui_weak.clone();
                        let sh = Arc::clone(&shared_worker);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = w.upgrade() {
                                apply_snapshot(&app, snap, &sh);
                            }
                        });
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        process_pending_sliders(
                            &shared_worker,
                            &ui_weak,
                            &mut vol_lock_retries,
                            &mut last_vol_step_at,
                            &mut last_mic_step_at,
                        );

                        if !has_pending {
                            if last_snap.stale_busy
                                || hotplug.poll_should_refresh(
                                    probe_device_presence_at(Path::new("/sys/class/hidraw")),
                                    last_snap.status.is_some(),
                                )
                            {
                                let probed_presence =
                                    probe_device_presence_at(Path::new("/sys/class/hidraw"));
                                let mut snap = collect_snapshot(Some(&last_snap), String::new());
                                snap.vol_cap_warning =
                                    shared_worker.vol_cap_hit.load(Ordering::Acquire);
                                last_hw = snap.hw_params_text.clone();
                                hotplug.record_probe(probed_presence, snap.status.is_some());
                                last_snap = snap.clone();
                                let w = ui_weak.clone();
                                let sh = Arc::clone(&shared_worker);
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(app) = w.upgrade() {
                                        apply_snapshot(&app, snap, &sh);
                                    }
                                });
                            } else {
                                // Diff-gated 1 Hz hw_params polling (pure /proc read, zero subprocesses/HID)
                                let hp = probe_alsa_hw_params(Path::new("/proc/asound"))
                                    .map(|h| format!("{} {} Hz", h.format, h.rate_hz))
                                    .unwrap_or_else(|| "stream closed".to_string());
                                if hp != last_hw {
                                    last_hw = hp.clone();
                                    last_snap.hw_params_text = hp.clone();
                                    let w = ui_weak.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(app) = w.upgrade() {
                                            app.set_hw_params_label(hp.into());
                                        }
                                    });
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
    {
        eprintln!("error: failed to spawn hid-worker thread: {e}");
        std::process::exit(1);
    }

    macro_rules! wire_action {
        ($method:ident, $action:expr) => {{
            let tx = tx.clone();
            ui.$method(move || {
                let _ = tx.send($action);
            });
        }};
    }

    wire_action!(on_refresh_now, GuiAction::Refresh);
    wire_action!(on_toggle_mute, GuiAction::ToggleMute);
    wire_action!(on_toggle_gain, GuiAction::ToggleGain);
    wire_action!(on_toggle_led, GuiAction::ToggleLed);
    wire_action!(on_toggle_eq, GuiAction::ToggleEq);
    wire_action!(on_toggle_fps, GuiAction::ToggleFps);
    wire_action!(on_toggle_nr, GuiAction::ToggleNr);
    wire_action!(on_toggle_monitor, GuiAction::ToggleMonitor);
    {
        let tx = tx.clone();
        ui.on_set_voice(move |idx| {
            if let Some(mode) = voice_mode_from_index(idx) {
                let _ = tx.send(GuiAction::SetVoice(mode));
            }
        });
    }
    {
        let tx = tx.clone();
        let w = ui.as_weak();
        ui.on_set_drc(move |idx| {
            let max_lvl = w
                .upgrade()
                .map(|app| {
                    u8::try_from(app.get_drc_options().row_count().saturating_sub(2)).unwrap_or(4)
                })
                .unwrap_or(4);
            if let Some(target) = drc_target_from_index(idx, max_lvl) {
                let _ = tx.send(GuiAction::SetDrc(target));
            }
        });
    }
    {
        let tx = tx.clone();
        let sh = Arc::clone(&shared);
        let w = ui.as_weak();
        ui.on_restore_previous(move || {
            if sh.switch_busy.load(Ordering::Acquire) {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_switch_busy(true);
                app.set_status_banner(
                    "Restoring previous state (removing 61-fosi-c3-comms.conf)...".into(),
                );
            }
            let _ = tx.send(GuiAction::RestoreWorkSnapshot);
        });
    }
    {
        let tx = tx.clone();
        ui.on_profile_new(move |name| {
            let _ = tx.send(GuiAction::ProfileNew(name.to_string()));
        });
    }
    {
        let tx = tx.clone();
        ui.on_profile_save_current(move |name| {
            let _ = tx.send(GuiAction::ProfileSaveCurrent(name.to_string()));
        });
    }
    {
        let tx = tx.clone();
        let sh = Arc::clone(&shared);
        let w = ui.as_weak();
        ui.on_profile_apply(move |idx| {
            if sh.switch_busy.load(Ordering::Acquire) || idx < 0 {
                return;
            }
            if let Some(app) = w.upgrade()
                && let Some(name) = app.get_profile_names().row_data(idx as usize)
            {
                app.set_switch_busy(true);
                app.set_status_banner(format!("Applying profile '{name}'...").into());
                let _ = tx.send(GuiAction::ProfileApply(name.to_string()));
            }
        });
    }
    {
        let tx = tx.clone();
        let w = ui.as_weak();
        ui.on_profile_rename(move |idx, new_name| {
            if idx < 0 {
                return;
            }
            if let Some(app) = w.upgrade()
                && let Some(old_name) = app.get_profile_names().row_data(idx as usize)
            {
                let _ = tx.send(GuiAction::ProfileRename(
                    old_name.to_string(),
                    new_name.to_string(),
                ));
            }
        });
    }
    {
        let tx = tx.clone();
        let w = ui.as_weak();
        ui.on_profile_delete(move |idx| {
            if idx < 0 {
                return;
            }
            if let Some(app) = w.upgrade()
                && let Some(name) = app.get_profile_names().row_data(idx as usize)
            {
                let _ = tx.send(GuiAction::ProfileDelete(name.to_string()));
            }
        });
    }
    {
        let tx = tx.clone();
        let sh = Arc::clone(&shared);
        let w = ui.as_weak();
        ui.on_toggle_spatial71(move || {
            if sh.switch_busy.load(Ordering::Acquire) {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_switch_busy(true);
                app.set_status_banner("Toggling Spatial 7.1 (muting fallback sinks)...".into());
            }
            let _ = tx.send(GuiAction::ToggleSpatial71);
        });
    }
    wire_action!(on_panic_drop, GuiAction::Panic);
    wire_action!(on_copy_safe_eq, GuiAction::CopySafeEq);
    wire_action!(on_disable_pw_peq, GuiAction::DisablePwPeq);
    {
        let tx = tx.clone();
        let sh = Arc::clone(&shared);
        let w = ui.as_weak();
        ui.on_switch_uac(move |to_uac1| {
            if sh.switch_busy.load(Ordering::Acquire) {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_switch_busy(true);
                app.set_status_banner(
                    format!(
                        "Switching to UAC {} (muting fallback sinks)...",
                        if to_uac1 { "1.0" } else { "2.0" }
                    )
                    .into(),
                );
            }
            let _ = tx.send(GuiAction::SwitchUac(to_uac1));
        });
    }
    {
        let tx = tx.clone();
        let sh = Arc::clone(&shared);
        let w = ui.as_weak();
        ui.on_work_call_mode(move || {
            if sh.switch_busy.load(Ordering::Acquire) {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_switch_busy(true);
                app.set_status_banner("Applying Work / Call Mode (Custom 1 EQ)...".into());
            }
            let _ = tx.send(GuiAction::WorkCallMode);
        });
    }
    {
        let tx = tx.clone();
        let sh = Arc::clone(&shared);
        let w = ui.as_weak();
        ui.on_work_call_comms_clarity(move || {
            if sh.switch_busy.load(Ordering::Acquire) {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_switch_busy(true);
                app.set_status_banner(
                    "Applying Work / Call + Comms Clarity (61-fosi-c3-comms.conf)...".into(),
                );
            }
            let _ = tx.send(GuiAction::WorkCallCommsClarity);
        });
    }
    {
        let tx = tx.clone();
        let sh = Arc::clone(&shared);
        let w = ui.as_weak();
        ui.on_music_hifi_mode(move || {
            if sh.switch_busy.load(Ordering::Acquire) {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_switch_busy(true);
                app.set_status_banner("Applying Music / Hi-Fi Mode (UAC 2.0)...".into());
            }
            let _ = tx.send(GuiAction::MusicHiFiMode);
        });
    }
    {
        let mic_busy = Arc::new(AtomicBool::new(false));
        let ui_weak = ui.as_weak();
        ui.on_mic_check_hear(move || {
            if mic_busy.swap(true, Ordering::AcqRel) {
                if let Some(app) = ui_weak.upgrade() {
                    app.set_status_banner("Mic check already in progress...".into());
                }
                return;
            }
            if let Some(app) = ui_weak.upgrade() {
                app.set_status_banner("Recording 3s mic check...".into());
            }
            let busy = Arc::clone(&mic_busy);
            let w = ui_weak.clone();
            if let Err(e) = std::thread::Builder::new()
                .name("mic-check".into())
                .spawn(move || {
                    let msg = match record_s16le_stereo_ram(3, 48_000) {
                        Ok(samples) => match playback_s16le_stereo_ram(&samples, 48_000) {
                            Ok(()) => "Mic check (3s) complete".to_string(),
                            Err(e) => {
                                let m = format!("Playback error: {e}");
                                eprintln!("fosi-c3-gui: {m}");
                                m
                            }
                        },
                        Err(e) => {
                            let m = format!("Mic record error: {e}");
                            eprintln!("fosi-c3-gui: {m}");
                            m
                        }
                    };
                    busy.store(false, Ordering::Release);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = w.upgrade() {
                            app.set_status_banner(msg.into());
                        }
                    });
                })
            {
                mic_busy.store(false, Ordering::Release);
                if let Some(app) = ui_weak.upgrade() {
                    app.set_status_banner(format!("Mic check spawn error: {e}").into());
                }
            }
        });
    }

    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_vol_drag_start(move |v| {
            begin_vol_drag(&sh, v);
            if sh.vol_pending_raw.load(Ordering::Acquire) != PENDING_NONE {
                wake_slider(&tx, &sh);
            }
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_vol_drag_move(move |v| {
            update_vol_drag(&sh, v);
            wake_slider(&tx, &sh);
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_vol_drag_end(move || {
            if end_vol_drag(&sh) {
                wake_slider(&tx, &sh);
            } else {
                let _ = tx.send(GuiAction::SyncVolAfterDrag);
            }
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_vol_drag_cancel(move || {
            cancel_vol_drag(&sh);
            let _ = tx.send(GuiAction::SyncVolAfterDrag);
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        let w = ui.as_weak();
        ui.on_vol_step(move |delta| {
            let Ok(delta_i16) = i16::try_from(delta) else {
                return;
            };
            if let Some((target_raw, hit_cap)) = queue_vol_nudge(&sh, delta_i16) {
                let target = VolumeAtten::HalfDb(target_raw);
                if let Some(app) = w.upgrade() {
                    app.set_vol_cap_warning(hit_cap);
                    app.set_vol_norm(vol_atten_to_norm(target));
                    app.set_vol_db_label(format_vol_db_label(target).into());
                    if hit_cap {
                        app.set_status_banner(VOL_CAP_WARNING_MSG.into());
                    }
                }
                wake_slider(&tx, &sh);
            }
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_mic_drag_start(move |v| {
            begin_mic_drag(&sh, v);
            if sh.mic_pending_pct.load(Ordering::Acquire) != PENDING_NONE {
                wake_slider(&tx, &sh);
            }
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_mic_drag_move(move |v| {
            update_mic_drag(&sh, v);
            wake_slider(&tx, &sh);
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_mic_drag_end(move || {
            if end_mic_drag(&sh) {
                wake_slider(&tx, &sh);
            }
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        ui.on_mic_drag_cancel(move || {
            cancel_mic_drag(&sh);
            let _ = tx.send(GuiAction::Refresh);
        });
    }
    {
        let sh = Arc::clone(&shared);
        let tx = tx.clone();
        let w = ui.as_weak();
        ui.on_mic_step(move |delta| {
            let Ok(delta_i16) = i16::try_from(delta) else {
                return;
            };
            if let Some(pct) = queue_mic_nudge(&sh, delta_i16) {
                if let Some(app) = w.upgrade() {
                    app.set_mic_norm(f32::from(pct) / 100.0);
                    app.set_mic_label(format!("{pct}% PW").into());
                }
                wake_slider(&tx, &sh);
            }
        });
    }
    {
        let tx = tx.clone();
        ui.on_run_fix(move |id| {
            let _ = tx.send(GuiAction::RunFix(id.to_string()));
        });
    }

    if let Err(e) = ui.run() {
        eprintln!("error: UI event loop failed: {e}");
        std::process::exit(1);
    }
    drop(_gui_lock);
    if let Ok(mut guard) = pending_restart_root.lock()
        && let Some(root) = guard.take()
    {
        spawn_restart_after_update(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_norm_roundtrip_matches_half_db_grid() {
        assert_eq!(norm_to_vol_atten(1.0), VolumeAtten::HalfDb(0));
        assert_eq!(norm_to_vol_atten(0.0), VolumeAtten::HalfDb(0xAA));
        assert!((vol_atten_to_norm(VolumeAtten::HalfDb(0)) - 1.0).abs() < 1e-6);
        assert!((vol_atten_to_norm(VolumeAtten::HalfDb(0xAA)) - 0.0).abs() < 1e-6);
        assert_eq!(vol_atten_to_norm(VolumeAtten::Mute), 0.0);
        assert_eq!(norm_to_vol_atten(f32::NAN), VolumeAtten::HalfDb(0xAA));
        assert_eq!(norm_to_vol_atten(f32::INFINITY), VolumeAtten::HalfDb(0xAA));
    }

    #[test]
    fn vol_drag_step_enforces_instant_drop_slew_and_per_drag_cap() {
        // Downward (quieter): instant drop with zero cap warning.
        assert_eq!(
            compute_vol_drag_step(0x30, 0x80, 0x30),
            (VolumeAtten::HalfDb(0x80), false)
        );
        // Upward within +5 dB drag cap: slewed to +1.0 dB (2 half-dB steps) per tick.
        assert_eq!(
            compute_vol_drag_step(0x40, 0x38, 0x40),
            (VolumeAtten::HalfDb(0x3E), false)
        );
        // Upward beyond +5 dB drag cap (0x40 - 10 = 0x36 floor): warns and caps at 0x36!
        assert_eq!(
            compute_vol_drag_step(0x38, 0x20, 0x40),
            (VolumeAtten::HalfDb(0x36), true)
        );
        // Already at drag cap: refuses to rise any further even if user drags to 0x00.
        assert_eq!(
            compute_vol_drag_step(0x36, 0x00, 0x40),
            (VolumeAtten::HalfDb(0x36), true)
        );
    }

    #[test]
    fn vol_drag_lifecycle_preserves_pending_on_end_and_discards_on_cancel() {
        let sh = SharedSliderState::new();
        sh.vol_last_hw_raw.store(0x58, Ordering::Release); // -44.0 dB

        // Grabbing the cap at the current hardware value must NOT queue a redundant HID write.
        begin_vol_drag(&sh, vol_atten_to_norm(VolumeAtten::HalfDb(0x58)));
        assert!(sh.vol_drag_active.load(Ordering::Acquire));
        assert!(!sh.vol_flush_after_drag.load(Ordering::Acquire));
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), 0x58);
        assert_eq!(sh.vol_pending_raw.load(Ordering::Acquire), PENDING_NONE);
        assert!(sh.vol_ui_locked());

        // Starting a drag at a different normalized value queues that target immediately.
        begin_vol_drag(&sh, vol_atten_to_norm(VolumeAtten::HalfDb(0x54)));
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), 0x58);
        assert_eq!(sh.vol_pending_raw.load(Ordering::Acquire), 0x54);

        update_vol_drag(&sh, vol_atten_to_norm(VolumeAtten::HalfDb(0x50)));
        assert_eq!(sh.vol_pending_raw.load(Ordering::Acquire), 0x50);

        // Release preserves pending target and start anchor for safe slew flush.
        assert!(end_vol_drag(&sh));
        assert!(!sh.vol_drag_active.load(Ordering::Acquire));
        assert!(sh.vol_flush_after_drag.load(Ordering::Acquire));
        assert!(sh.vol_ui_locked());
        assert_eq!(sh.vol_pending_raw.load(Ordering::Acquire), 0x50);
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), 0x58);

        // In-flight worker step keeps flush active and preserves cap anchor even if pending is empty.
        sh.vol_pending_raw.store(PENDING_NONE, Ordering::Release);
        sh.vol_in_flight.store(true, Ordering::Release);
        assert!(end_vol_drag(&sh));
        assert!(sh.vol_flush_after_drag.load(Ordering::Acquire));
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), 0x58);

        // End with neither pending nor in-flight clears flush and drag start.
        sh.vol_in_flight.store(false, Ordering::Release);
        assert!(!end_vol_drag(&sh));
        assert!(!sh.vol_flush_after_drag.load(Ordering::Acquire));
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), PENDING_NONE);
        assert!(!sh.vol_ui_locked());

        // Cancel clears every drag flag and pending target.
        begin_vol_drag(&sh, vol_atten_to_norm(VolumeAtten::HalfDb(0x40)));
        sh.vol_cap_hit.store(true, Ordering::Release);
        cancel_vol_drag(&sh);
        assert!(!sh.vol_drag_active.load(Ordering::Acquire));
        assert!(!sh.vol_flush_after_drag.load(Ordering::Acquire));
        assert_eq!(sh.vol_pending_raw.load(Ordering::Acquire), PENDING_NONE);
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), PENDING_NONE);
        assert!(!sh.vol_cap_hit.load(Ordering::Acquire));
    }

    #[test]
    fn mic_drag_lifecycle_and_nudge_clamp_and_respect_unknown_last() {
        assert_eq!(norm_to_mic_pct(f32::NAN), 0);
        assert_eq!(norm_to_mic_pct(-0.5), 0);
        assert_eq!(norm_to_mic_pct(1.5), 100);
        assert_eq!(norm_to_mic_pct(0.754), 75);

        let sh = SharedSliderState::new();
        assert_eq!(queue_mic_nudge(&sh, 0), None);
        // No known last pct and no pending target -> refuse blind nudge.
        assert_eq!(queue_mic_nudge(&sh, 5), None);

        sh.mic_last_pct.store(98, Ordering::Release);
        assert_eq!(queue_mic_nudge(&sh, 5), Some(100));
        assert!(sh.mic_flush_after_drag.load(Ordering::Acquire));
        assert_eq!(queue_mic_nudge(&sh, -120), Some(0));

        // Grabbing the mic cap at the current level does not queue a redundant wpctl write.
        sh.mic_last_pct.store(50, Ordering::Release);
        begin_mic_drag(&sh, 0.5);
        assert!(sh.mic_drag_active.load(Ordering::Acquire));
        assert!(!sh.mic_flush_after_drag.load(Ordering::Acquire));
        assert_eq!(sh.mic_pending_pct.load(Ordering::Acquire), PENDING_NONE);

        update_mic_drag(&sh, 0.65);
        assert_eq!(sh.mic_pending_pct.load(Ordering::Acquire), 65);

        assert!(end_mic_drag(&sh));
        assert!(!sh.mic_drag_active.load(Ordering::Acquire));
        assert!(sh.mic_flush_after_drag.load(Ordering::Acquire));
        assert!(sh.mic_ui_locked());

        // In-flight mic write keeps flush active until worker commits.
        sh.mic_pending_pct.store(PENDING_NONE, Ordering::Release);
        sh.mic_in_flight.store(true, Ordering::Release);
        assert!(end_mic_drag(&sh));
        sh.mic_in_flight.store(false, Ordering::Release);
        assert!(!end_mic_drag(&sh));

        cancel_mic_drag(&sh);
        assert_eq!(sh.mic_pending_pct.load(Ordering::Acquire), PENDING_NONE);
        assert!(!sh.mic_flush_after_drag.load(Ordering::Acquire));
        assert!(!sh.mic_ui_locked());
    }

    #[test]
    fn wake_slider_coalesces_duplicate_ticks_and_recovers_after_disconnect() {
        let (tx, rx) = mpsc::channel::<GuiAction>();
        let sh = SharedSliderState::new();
        wake_slider(&tx, &sh);
        wake_slider(&tx, &sh);
        assert!(matches!(rx.try_recv(), Ok(GuiAction::SliderTick)));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        drop(rx);
        sh.slider_wake_queued.store(false, Ordering::Release);
        wake_slider(&tx, &sh);
        assert!(!sh.slider_wake_queued.load(Ordering::Acquire));
    }

    #[test]
    fn vol_nudge_enforces_bounds_direction_and_per_gesture_cap() {
        // Zero delta is a no-op.
        assert_eq!(compute_vol_nudge_target(0x58, 0x58, 0), (0x58, false));
        // Quieter (-1.0 dB = -2 half-dB) increases attenuation safely up to 0xAA.
        assert_eq!(compute_vol_nudge_target(0x58, 0x58, -2), (0x5A, false));
        assert_eq!(compute_vol_nudge_target(0xA9, 0xA9, -10), (0xAA, false));
        assert_eq!(
            compute_vol_nudge_target(0x50, 0x50, i16::MIN),
            (0xAA, false)
        );
        // Louder (+1.0 dB = +2 half-dB) decreases attenuation up to +5 dB cap.
        assert_eq!(compute_vol_nudge_target(0x58, 0x58, 2), (0x56, false));
        assert_eq!(compute_vol_nudge_target(0x50, 0x58, 4), (0x4E, true));
        assert_eq!(compute_vol_nudge_target(0x02, 0x04, 10), (0x00, false));
        assert_eq!(compute_vol_nudge_target(0x58, 0x58, i16::MAX), (0x4E, true));

        let sh = SharedSliderState::new();
        sh.vol_last_hw_raw.store(0x58, Ordering::Release);
        assert_eq!(queue_vol_nudge(&sh, 0), None);
        assert_eq!(queue_vol_nudge(&sh, 6), Some((0x52, false)));
        assert!(sh.vol_flush_after_drag.load(Ordering::Acquire));
        assert!(!sh.vol_cap_hit.load(Ordering::Acquire));
        // Second rapid nudge hits the +5 dB cap (0x58 - 10 = 0x4E).
        assert_eq!(queue_vol_nudge(&sh, 6), Some((0x4E, true)));
        assert!(sh.vol_cap_hit.load(Ordering::Acquire));
        assert_eq!(sh.vol_pending_raw.load(Ordering::Acquire), 0x4E);
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), 0x58);

        // Unlocked nudge resets drag_start to current vol_last_hw_raw and clears vol_cap_hit.
        sh.vol_flush_after_drag.store(false, Ordering::Release);
        sh.vol_drag_active.store(false, Ordering::Release);
        sh.vol_pending_raw.store(PENDING_NONE, Ordering::Release);
        sh.vol_last_hw_raw.store(0x4E, Ordering::Release);
        assert_eq!(queue_vol_nudge(&sh, 2), Some((0x4C, false)));
        assert_eq!(sh.vol_drag_start_raw.load(Ordering::Acquire), 0x4E);
        assert!(!sh.vol_cap_hit.load(Ordering::Acquire));

        // Locked nudge with PENDING_NONE start anchor falls back to last_hw cleanly.
        sh.vol_drag_start_raw.store(PENDING_NONE, Ordering::Release);
        sh.vol_pending_raw.store(PENDING_NONE, Ordering::Release);
        assert_eq!(queue_vol_nudge(&sh, 2), Some((0x4C, false)));
        assert_eq!(sh.vol_pending_raw.load(Ordering::Acquire), 0x4C);
        // Locked nudge with explicit start anchor preserves anchor (0x58 cap -> 0x4E).
        sh.vol_drag_start_raw.store(0x58, Ordering::Release);
        sh.vol_last_hw_raw.store(0x52, Ordering::Release);
        sh.vol_pending_raw.store(0x52, Ordering::Release);
        assert_eq!(queue_vol_nudge(&sh, 6), Some((0x4E, true)));
    }

    #[test]
    fn should_rearm_vol_error_only_retries_lock_busy_below_cap() {
        let busy = fosi_c3_core::hid::HidError::LockBusy(PathBuf::from("/run/lock"));
        assert!(should_rearm_vol_error(&busy, 0));
        assert!(should_rearm_vol_error(&busy, VOL_MAX_LOCK_RETRIES - 1));
        assert!(!should_rearm_vol_error(&busy, VOL_MAX_LOCK_RETRIES));
        assert!(!should_rearm_vol_error(
            &fosi_c3_core::hid::HidError::Disconnected,
            0
        ));
    }

    #[test]
    fn next_slider_wait_wakes_immediately_then_paces_to_tick_interval() {
        let sh = SharedSliderState::new();
        sh.vol_last_hw_raw.store(0x58, Ordering::Release);
        let now = Instant::now();
        assert_eq!(
            next_slider_wait(&sh, None, None, now, 0),
            Duration::from_secs(1)
        );
        // Upward step fires immediately when idle, then paces to tick interval.
        sh.vol_pending_raw.store(0x50, Ordering::Release);
        assert_eq!(next_slider_wait(&sh, None, None, now, 0), Duration::ZERO);
        let recent = now - Duration::from_millis(20);
        assert_eq!(
            next_slider_wait(&sh, Some(recent), None, now, 0),
            Duration::from_millis(46)
        );
        // Downward step bypasses pacing when retries == 0, backs off when LockBusy retrying.
        sh.vol_pending_raw.store(0x60, Ordering::Release);
        assert_eq!(
            next_slider_wait(&sh, Some(recent), None, now, 0),
            Duration::ZERO
        );
        assert_eq!(
            next_slider_wait(&sh, Some(recent), None, now, 1),
            Duration::from_millis(46)
        );
        // Equal-to-hw value does NOT bypass pacing.
        sh.vol_pending_raw.store(0x58, Ordering::Release);
        assert_eq!(
            next_slider_wait(&sh, Some(recent), None, now, 0),
            Duration::from_millis(46)
        );

        sh.vol_pending_raw.store(PENDING_NONE, Ordering::Release);
        sh.mic_pending_pct.store(50, Ordering::Release);
        assert_eq!(next_slider_wait(&sh, None, None, now, 0), Duration::ZERO);
        let mic_paced = next_slider_wait(&sh, None, Some(recent), now, 0);
        assert_eq!(mic_paced, Duration::from_millis(46));
    }

    #[test]
    fn format_vol_db_label_formats_mute_and_half_db() {
        assert_eq!(format_vol_db_label(VolumeAtten::Mute), "MUTE");
        assert_eq!(format_vol_db_label(VolumeAtten::HalfDb(0x58)), "-44.0 dB");
        assert_eq!(format_vol_db_label(VolumeAtten::HalfDb(0x01)), "-0.5 dB");
    }

    #[test]
    fn lock_busy_preserves_last_known_gui_snapshot_and_sets_banner() {
        use fosi_c3_core::audio::PipeWireSnapshot;
        use fosi_c3_core::proto::{
            EqPresetCount, EqPresetMeta, FirmwareVersion, LedInfo, LedStatus, SampleFormat, UacMode,
        };
        use std::path::PathBuf;

        let pw = PipeWireSnapshot {
            clock_rate: Some(48_000),
            allowed_rates: vec![48_000],
            quantum: Some(1024),
            sinks: vec![],
            fosi_sink_id: None,
            default_sink_is_fosi: false,
            default_source_present: false,
            fosi_source_present: false,
            fosi_source_id: None,
            fosi_source_volume: None,
            fosi_source_muted: false,
            has_user_peq_conf: false,
            has_user_comms_conf: false,
            has_user_rates_conf: false,
        };
        let status = DeviceStatus {
            device_path: PathBuf::from("/dev/hidraw0"),
            vendor_id: 0x152A,
            product_id: 0x8977,
            firmware: FirmwareVersion {
                major: 1,
                minor: 6,
                patch: 1,
            },
            write_certified: true,
            uac_mode: UacMode {
                index: 0,
                name: "UAC2.0".into(),
            },
            uac_modes_available: vec![],
            sample_format: SampleFormat {
                rate_hz: 96_000,
                format_code: 0,
            },
            volume: VolumeAtten::HalfDb(40),
            muted: false,
            gain: GainMode::Low,
            game_mode: GameMode::Off,
            eq_enabled: false,
            eq_count: EqPresetCount {
                total: 15,
                predefined: 13,
            },
            active_preset: EqPresetMeta {
                index: 0,
                preamp_db: 0,
                name: "CLASIC".into(),
                readonly: true,
            },
            led_info: LedInfo {
                index: 0,
                name: "Main".into(),
            },
            led_enabled: true,
            led_status: LedStatus {
                index: 0,
                mode: 0,
                raw_rgb: [0, 0, 0],
            },
            ns_process: None,
            listen_switch: None,
            ns_voice_mode: None,
            fps_module_enable: None,
            fps_drc_mode: None,
        };
        let init = resolve_snapshot_from_probe(
            None,
            ProbeOutcome::Ok {
                status: Some(Box::new(status)),
                bands: vec![],
                holders: vec![],
            },
            "stream closed".into(),
            true,
            None,
            &pw,
            String::new(),
        );
        let busy = resolve_snapshot_from_probe(
            Some(&init),
            ProbeOutcome::LockBusy,
            "S32_LE 96000 Hz".into(),
            true,
            None,
            &pw,
            String::new(),
        );
        assert!(!init.stale_busy);
        assert!(busy.stale_busy);
        assert_eq!(busy.status, init.status);
        assert_eq!(busy.report.calls_grade, init.report.calls_grade);
        assert_eq!(busy.report.music_grade, init.report.music_grade);
        assert!(busy.banner.contains("busy"));
        assert!(busy.banner.contains("last known state"));
        assert_eq!(busy.hw_params_text, "S32_LE 96000 Hz");

        let busy_cold = resolve_snapshot_from_probe(
            None,
            ProbeOutcome::LockBusy,
            "stream closed".into(),
            true,
            None,
            &pw,
            String::new(),
        );
        assert!(busy_cold.stale_busy);
        assert!(busy_cold.status.is_none());
        assert!(busy_cold.banner.contains("retrying"));

        let err_snap = resolve_snapshot_from_probe(
            Some(&init),
            ProbeOutcome::Error("permission denied".into()),
            "stream closed".into(),
            true,
            None,
            &pw,
            String::new(),
        );
        assert!(!err_snap.stale_busy);
        assert!(err_snap.status.is_none());
        assert!(err_snap.banner.contains("permission denied"));
    }

    #[test]
    fn app_update_trigger_guard_fails_closed() {
        let mut ctx = AppUpdateContext::default();
        assert!(!should_trigger_app_update(false, &ctx));
        ctx.clickable = true;
        assert!(!should_trigger_app_update(false, &ctx));
        ctx.latest_version = Some("0.2.0".into());
        assert!(should_trigger_app_update(false, &ctx));
        assert!(!should_trigger_app_update(true, &ctx));
    }

    #[test]
    fn find_own_uid_pids_filters_by_uid_comm_and_exclude() {
        struct TmpDir(PathBuf);
        impl Drop for TmpDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TmpDir(std::env::temp_dir().join(format!(
            "fosi-gui-pid-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
        let mk = |pid: &str, comm: &str, euid: u32| {
            let d = dir.0.join(pid);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(
                d.join("status"),
                format!("Name:\t{comm}\nUid:\t{euid}\t{euid}\t{euid}\t{euid}\n"),
            )
            .unwrap();
        };
        mk("0", "fosi-c3-tray", 1000);
        mk("101", "fosi-c3-tray", 1000);
        mk("102", "fosi-c3-tray", 1000);
        mk("103", "fosi-c3-tray", 1001);
        mk("104", "other-app", 1000);
        mk("notpid", "fosi-c3-tray", 1000);
        assert_eq!(
            parse_proc_status_uid("Uid:\t1000\t1001\t1000\t1000\n"),
            Some(1001)
        );
        assert_eq!(parse_proc_status_uid("Name:\tfoo\n"), None);
        assert_eq!(
            find_own_uid_pids_at(&dir.0, "fosi-c3-tray", 1000, 102),
            vec![101]
        );
        assert!(!send_sigterm_if_valid(0));
        assert!(!send_sigterm_if_valid(u32::MAX));
    }

    fn gui_test_pw(
        source_available: bool,
        source_volume: Option<f64>,
    ) -> fosi_c3_core::audio::PipeWireSnapshot {
        fosi_c3_core::audio::PipeWireSnapshot {
            clock_rate: Some(48_000),
            allowed_rates: vec![48_000],
            quantum: Some(1024),
            sinks: vec![],
            fosi_sink_id: None,
            default_sink_is_fosi: false,
            default_source_present: source_available,
            fosi_source_present: source_available,
            fosi_source_id: source_available.then_some(42),
            fosi_source_volume: source_volume,
            fosi_source_muted: false,
            has_user_peq_conf: false,
            has_user_comms_conf: false,
            has_user_rates_conf: false,
        }
    }

    fn gui_test_status(uac_name: &str, muted: bool, vol: VolumeAtten) -> DeviceStatus {
        use fosi_c3_core::proto::{
            EqPresetCount, EqPresetMeta, FirmwareVersion, LedInfo, LedStatus, SampleFormat, UacMode,
        };
        DeviceStatus {
            device_path: PathBuf::from("/dev/hidraw0"),
            vendor_id: 0x152A,
            product_id: 0x8977,
            firmware: FirmwareVersion {
                major: 1,
                minor: 6,
                patch: 1,
            },
            write_certified: true,
            uac_mode: UacMode {
                index: if uac_name.contains('1') { 1 } else { 0 },
                name: uac_name.into(),
            },
            uac_modes_available: vec![],
            sample_format: SampleFormat {
                rate_hz: 48_000,
                format_code: 0,
            },
            volume: vol,
            muted,
            gain: GainMode::High,
            game_mode: GameMode::FpsStepSense,
            eq_enabled: true,
            eq_count: EqPresetCount {
                total: 15,
                predefined: 13,
            },
            active_preset: EqPresetMeta {
                index: 13,
                preamp_db: 0,
                name: "user 1".into(),
                readonly: false,
            },
            led_info: LedInfo {
                index: 0,
                name: "Main".into(),
            },
            led_enabled: true,
            led_status: LedStatus {
                index: 0,
                mode: 0,
                raw_rgb: [0, 0, 0],
            },
            ns_process: Some(true),
            listen_switch: None,
            ns_voice_mode: None,
            fps_module_enable: None,
            fps_drc_mode: None,
        }
    }

    fn ensure_headless_platform() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{Platform, PlatformError, WindowAdapter};

        struct HeadlessPlatform;
        impl Platform for HeadlessPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
                window.set_size(slint::PhysicalSize::new(880, 584));
                Ok(window)
            }
        }

        // `GLOBAL_CONTEXT` is thread_local! in Slint 1.19+; never guard with process-wide Once.
        let _ = slint::platform::set_platform(Box::new(HeadlessPlatform));
    }

    #[test]
    fn headless_slint_apply_snapshot_and_update_view_bind_state() {
        use fosi_c3_core::doctor::{AdviceCategory, DiagnosticItem};
        use fosi_c3_core::proto::FilterType;
        use slint::Model;

        ensure_headless_platform();
        let ui = MainWindow::new().expect("headless MainWindow creation");

        assert!(!ui.get_connected());
        assert_eq!(ui.get_uac_label().as_str(), "OFFLINE");
        assert!(!ui.get_app_update_clickable());

        let shared = SharedSliderState::new();
        let band = EqBand {
            index: 0,
            filter_type: FilterType::Peak,
            freq_hz: 1000.0,
            q: 1.0,
            bandwidth: 1.0,
            gain_db: 6.0,
        };
        let connected = Snapshot {
            status: Some(gui_test_status("UAC1.0", false, VolumeAtten::HalfDb(20))),
            bands: vec![band],
            hw_params_text: "S24_LE 48000 Hz".into(),
            fosi_source_available: true,
            fosi_source_volume: Some(0.75),
            report: DoctorReport {
                schema_version: 1,
                grade: "B".into(),
                calls_grade: "A".into(),
                music_grade: "B".into(),
                items: vec![DiagnosticItem {
                    id: "double_attenuation".into(),
                    category: AdviceCategory::System,
                    severity: Severity::Warn,
                    title: "Double attenuation".into(),
                    detail: "Lower HW volume first".into(),
                    fix_hint: Some("Stage unity".into()),
                }],
            },
            banner: "Connected".into(),
            vol_cap_warning: true,
            stale_busy: false,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        apply_snapshot(&ui, connected, &shared);

        assert!(ui.get_connected());
        assert!(ui.get_is_uac1());
        assert_eq!(ui.get_uac_label().as_str(), "UAC 1.0");
        assert_eq!(ui.get_hw_params_label().as_str(), "S24_LE 48000 Hz");
        assert_eq!(ui.get_calls_grade().as_str(), "A");
        assert_eq!(ui.get_music_grade().as_str(), "B");
        assert_eq!(ui.get_status_banner().as_str(), "Connected");
        assert!(ui.get_vol_cap_warning());
        assert_eq!(ui.get_vol_db_label().as_str(), "-10.0 dB");
        assert!(ui.get_fosi_source_available());
        assert_eq!(ui.get_mic_label().as_str(), "75% PW");
        assert!(ui.get_nr_available());
        assert!(ui.get_nr_enabled());
        assert!(ui.get_high_gain());
        assert!(ui.get_eq_enabled());
        assert!(ui.get_fps_active());
        assert!(ui.get_peq_clipping());
        assert_eq!(ui.get_warn_count(), 1);
        assert_eq!(ui.get_diagnostics().row_count(), 1);
        let row = ui.get_diagnostics().row_data(0).expect("diag row 0");
        assert!(row.fixable);
        assert_eq!(row.fix_label.as_str(), "Stage Unity");
        assert_eq!(ui.get_peq_bands().row_count(), 1);
        assert_eq!(ui.get_peq_image().size().width, PLOT_WIDTH as u32);
        assert_eq!(ui.get_peq_image().size().height, PLOT_HEIGHT as u32);

        let update_view = format_app_update_view(
            "0.1.0",
            Some("v0.2.0"),
            Some("https://github.com/example/fosi-c3-ctl/releases/tag/v0.2.0"),
            InstallOrigin::Standalone,
        );
        apply_app_update_view(&ui, &update_view);
        assert_eq!(ui.get_app_version_label(), update_view.chip_label.as_str());
        assert_eq!(ui.get_app_update_clickable(), update_view.clickable);
        assert_eq!(ui.get_app_update_tooltip(), update_view.tooltip.as_str());

        let offline = resolve_snapshot_from_probe(
            None,
            ProbeOutcome::Ok {
                status: None,
                bands: vec![],
                holders: vec![],
            },
            "stream closed".into(),
            true,
            None,
            &gui_test_pw(false, None),
            String::new(),
        );
        apply_snapshot(&ui, offline, &shared);
        assert!(!ui.get_connected());
        assert_eq!(ui.get_uac_label().as_str(), "OFFLINE");
        assert!(!ui.get_fosi_source_available());
    }

    #[test]
    fn headless_slint_respects_drag_locks_muted_accent_and_switch_busy() {
        ensure_headless_platform();
        let ui = MainWindow::new().expect("headless MainWindow creation");
        let shared = SharedSliderState::new();
        shared.vol_drag_active.store(true, Ordering::Release);
        shared.mic_drag_active.store(true, Ordering::Release);
        shared.switch_busy.store(true, Ordering::Release);
        ui.set_vol_db_label("-33.0 dB".into());
        ui.set_mic_label("55% PW".into());

        let snap = Snapshot {
            status: Some(gui_test_status("UAC2.0", true, VolumeAtten::Mute)),
            bands: vec![],
            hw_params_text: "S32_LE 96000 Hz".into(),
            fosi_source_available: false,
            fosi_source_volume: None,
            report: DoctorReport {
                schema_version: 1,
                grade: "A".into(),
                calls_grade: "A".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            banner: String::new(),
            vol_cap_warning: false,
            stale_busy: false,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        apply_snapshot(&ui, snap, &shared);

        assert!(ui.get_switch_busy());
        assert!(ui.get_muted());
        assert!(ui.get_output_muted());
        assert_eq!(ui.get_accent_color(), Color::from_rgb_u8(0xEF, 0x44, 0x44));
        assert_eq!(ui.get_vol_db_label().as_str(), "-33.0 dB");
        assert_eq!(ui.get_mic_label().as_str(), "55% PW");
        assert_eq!(shared.vol_last_hw_raw.load(Ordering::Acquire), 0xAA);
        assert_eq!(shared.mic_last_pct.load(Ordering::Acquire), PENDING_NONE);
        assert!(!ui.get_peq_clipping());

        // Flush locks also guard labels after finger release until worker finishes.
        shared.vol_drag_active.store(false, Ordering::Release);
        shared.mic_drag_active.store(false, Ordering::Release);
        shared.vol_flush_after_drag.store(true, Ordering::Release);
        shared.mic_flush_after_drag.store(true, Ordering::Release);

        // Mic mute alone must NOT turn output accent red when playback volume is active.
        assert_eq!(
            resolve_gui_accent(false, false),
            Color::from_rgb_u8(0x38, 0xBD, 0xF8)
        );
        assert_eq!(
            resolve_gui_accent(false, true),
            Color::from_rgb_u8(0xF5, 0x9E, 0x0B)
        );
        let mic_only_muted = Snapshot {
            status: Some(gui_test_status("UAC2.0", true, VolumeAtten::HalfDb(40))),
            bands: vec![],
            hw_params_text: "S32_LE 96000 Hz".into(),
            fosi_source_available: false,
            fosi_source_volume: None,
            report: DoctorReport {
                schema_version: 1,
                grade: "A".into(),
                calls_grade: "A".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            banner: String::new(),
            vol_cap_warning: false,
            stale_busy: false,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        apply_snapshot(&ui, mic_only_muted, &shared);
        assert!(ui.get_muted());
        assert!(!ui.get_output_muted());
        assert_eq!(ui.get_accent_color(), Color::from_rgb_u8(0x38, 0xBD, 0xF8));
        assert!(!ui.get_monitor_available());
        assert!(!ui.get_voice_available());
        assert!(!ui.get_drc_available());

        // UAC 1.0 with populated FW 1.6.2 fields enables all 3 new controls.
        let mut st_u1 = gui_test_status("UAC1.0", false, VolumeAtten::HalfDb(40));
        st_u1.listen_switch = Some(true);
        st_u1.ns_voice_mode = Some(fosi_c3_core::proto::VoiceMode::Male);
        st_u1.fps_module_enable = Some(fosi_c3_core::proto::FpsModuleEnable {
            drc: true,
            fps: false,
            eq: false,
        });
        st_u1.fps_drc_mode = Some(3);
        let u1_snap = Snapshot {
            status: Some(st_u1),
            bands: vec![],
            hw_params_text: "S24_3LE 48000 Hz".into(),
            fosi_source_available: true,
            fosi_source_volume: Some(0.8),
            report: DoctorReport {
                schema_version: 1,
                grade: "A".into(),
                calls_grade: "A".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            banner: String::new(),
            vol_cap_warning: false,
            stale_busy: false,
            profile_names: vec!["Work MMX".into()],
            has_work_snapshot: true,
            comms_clarity_active: true,
        };
        apply_snapshot(&ui, u1_snap, &shared);
        assert!(ui.get_monitor_available());
        assert!(ui.get_monitor_enabled());
        assert!(ui.get_voice_available());
        assert_eq!(ui.get_voice_label().as_str(), "male");
        assert_eq!(ui.get_voice_index(), 3);
        assert!(ui.get_drc_available());
        assert!(ui.get_drc_enabled());
        assert_eq!(ui.get_drc_label().as_str(), "80% (3)");
        assert_eq!(ui.get_drc_index(), 4);
        assert!(ui.get_has_work_snapshot());
        assert!(ui.get_comms_clarity_active());
        assert_eq!(ui.get_profile_names().row_count(), 1);
        assert_eq!(ui.get_selected_profile_index(), 0);
        assert_eq!(shared.mic_last_pct.load(Ordering::Acquire), 80);
        // Labels stay locked while flush_after_drag is active.
        assert_eq!(ui.get_vol_db_label().as_str(), "-33.0 dB");
        assert_eq!(ui.get_mic_label().as_str(), "55% PW");

        // UAC 1.0 with None FW 1.6.2 fields (e.g. FW 1.4) keeps controls disabled.
        let u1_none_snap = Snapshot {
            status: Some(gui_test_status("UAC1.0", false, VolumeAtten::HalfDb(40))),
            bands: vec![],
            hw_params_text: "S24_3LE 48000 Hz".into(),
            fosi_source_available: true,
            fosi_source_volume: Some(0.8),
            report: DoctorReport {
                schema_version: 1,
                grade: "A".into(),
                calls_grade: "A".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            banner: String::new(),
            vol_cap_warning: false,
            stale_busy: false,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        apply_snapshot(&ui, u1_none_snap, &shared);
        assert!(!ui.get_monitor_available());
        assert!(!ui.get_voice_available());
        assert!(!ui.get_drc_available());
        assert!(!ui.get_has_work_snapshot());
        assert!(!ui.get_comms_clarity_active());
        assert_eq!(ui.get_selected_profile_index(), -1);

        // UAC 2.0 with fosi_source_available=true must NOT expose mic or store mic_last_pct.
        let mut u2_with_src = Snapshot {
            status: Some(gui_test_status("UAC2.0", false, VolumeAtten::HalfDb(40))),
            bands: vec![],
            hw_params_text: "S32_LE 96000 Hz".into(),
            fosi_source_available: true,
            fosi_source_volume: Some(0.6),
            report: DoctorReport {
                schema_version: 1,
                grade: "A".into(),
                calls_grade: "A".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            banner: String::new(),
            vol_cap_warning: false,
            stale_busy: false,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        apply_snapshot(&ui, u2_with_src.clone(), &shared);
        assert!(!ui.get_fosi_source_available());
        assert_eq!(shared.mic_last_pct.load(Ordering::Acquire), PENDING_NONE);

        // UAC 1.0 without fosi_source_available must also clear mic_last_pct.
        u2_with_src.status = Some(gui_test_status("UAC1.0", false, VolumeAtten::HalfDb(40)));
        u2_with_src.fosi_source_available = false;
        apply_snapshot(&ui, u2_with_src, &shared);
        assert!(!ui.get_fosi_source_available());
        assert_eq!(shared.mic_last_pct.load(Ordering::Acquire), PENDING_NONE);

        // Offline snapshot must preserve labels while locked, and overwrite when unlocked.
        let offline = Snapshot {
            status: None,
            bands: vec![],
            hw_params_text: "stream closed".into(),
            fosi_source_available: false,
            fosi_source_volume: None,
            report: DoctorReport {
                schema_version: 1,
                grade: "D".into(),
                calls_grade: "D".into(),
                music_grade: "D".into(),
                items: vec![],
            },
            banner: String::new(),
            vol_cap_warning: false,
            stale_busy: false,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        ui.set_vol_db_label("-20.0 dB".into());
        ui.set_mic_label("40% PW".into());
        apply_snapshot(&ui, offline.clone(), &shared);
        assert_eq!(ui.get_vol_db_label().as_str(), "-20.0 dB");
        assert_eq!(ui.get_mic_label().as_str(), "40% PW");

        shared.vol_flush_after_drag.store(false, Ordering::Release);
        shared.mic_flush_after_drag.store(false, Ordering::Release);
        apply_snapshot(&ui, offline, &shared);
        assert_eq!(ui.get_vol_db_label().as_str(), "—");
        assert_eq!(ui.get_mic_label().as_str(), "Offline");
        assert_eq!(voice_mode_from_index(3), Some(VoiceMode::Male));
        assert_eq!(voice_mode_from_index(99), None);
        assert_eq!(drc_target_from_index(0, 4), Some(None));
        assert_eq!(drc_target_from_index(-1, 4), None);
        assert_eq!(drc_target_from_index(4, 4), Some(Some(3)));
        assert_eq!(drc_target_from_index(6, 4), None);
        assert_eq!(drc_index_from_state(false, 3, 4), 0);
        assert_eq!(drc_index_from_state(true, 3, 4), 4);
    }

    #[test]
    fn tray_auto_launch_helpers_respect_flag_running_pids_and_sibling_path() {
        assert_eq!(
            sibling_tray_path(Path::new("/home/u/.local/bin/fosi-c3-gui")),
            Some(PathBuf::from("/home/u/.local/bin/fosi-c3-tray"))
        );
        assert_eq!(sibling_tray_path(Path::new("/")), None);
        assert!(should_spawn_tray(false, &[], true));
        assert!(!should_spawn_tray(true, &[], true));
        assert!(!should_spawn_tray(false, &[4242], true));
        assert!(!should_spawn_tray(false, &[], false));
    }

    #[test]
    fn resolve_snapshot_with_plugins_preserves_hid_contention_warning() {
        let pw = gui_test_pw(false, None);
        let plugins = AudioPluginAvailability::default();
        let snap = resolve_snapshot_from_probe_with_plugins(
            None,
            ProbeOutcome::Ok {
                status: Some(Box::new(gui_test_status(
                    "UAC2.0",
                    false,
                    VolumeAtten::HalfDb(40),
                ))),
                bands: vec![],
                holders: vec![(999, "chromium".into())],
            },
            "stream closed".into(),
            true,
            None,
            &pw,
            String::new(),
            Some(&plugins),
        );
        assert!(
            snap.report
                .items
                .iter()
                .any(|i| i.id == "hid_contention" && i.severity == Severity::Warn)
        );
        assert!(snap.report.items.iter().any(|i| i.id == "comms_plugins"));
    }
}
