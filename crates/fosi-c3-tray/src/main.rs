mod icon;

use fosi_c3_core::audio::{
    probe_alsa_c3, probe_alsa_hw_params, probe_pipewire, resolve_config_home, resolve_state_home,
};
use fosi_c3_core::doctor::{
    DoctorInput, DoctorReport, Severity, evaluate_doctor, udev_rule_exists,
};
use fosi_c3_core::exec::{new_self_command, new_std_command};
use fosi_c3_core::hid::{
    C3Client, DeviceStatus, HotplugTracker, LinuxHidTransport, ProbeOutcome, RuntimeLock,
    SingleInstanceLock, SingleInstanceOutcome, check_not_root, current_euid, discover_devices_at,
    probe_device_presence_at, probe_holders_and_status_checked, runtime_dir, select_single_device,
    spawn_stamp_watcher, write_stamp_atomic,
};
use fosi_c3_core::mic::{MIC_TEST_LABEL_FULL, playback_s16le_stereo_ram, record_s16le_stereo_ram};
use fosi_c3_core::peq::{AudioPluginAvailability, detect_audio_plugins};
use fosi_c3_core::pipewire_hygiene::{
    MODE_MUSIC_HIFI_LABEL, MODE_WORK_CALL_LABEL, MODE_WORK_COMMS_CLARITY_LABEL,
    SWITCH_UAC1_ONLY_LABEL, SWITCH_UAC2_ONLY_LABEL, apply_music_hifi_mode_at, apply_profile_at,
    apply_work_call_comms_clarity_at, apply_work_call_mode_with_snapshot_at,
    enable_fosi_duplex_profile, has_comms_clarity_conf_at,
    restore_work_snapshot_with_comms_cleanup_at, stage_pipewire_unity, switch_uac_mode_safe_at,
    toggle_game_mode_safe_at, tune_pw_allowed_rates,
};
use fosi_c3_core::profiles::{find_profile, load_profiles_at, load_work_snapshot_at};
use fosi_c3_core::proto::{
    FpsModuleEnable, GainMode, GameMode, VoiceMode, VolumeAtten, format_drc_label, max_drc_level,
};
use fosi_c3_core::update::{
    RELEASE_PAGE_URL, check_upstream_release_detailed, is_allowed_release_url,
    resolve_tray_app_versions_with,
};
use icon::{TrayIconState, build_icon_pixmaps};
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{Category, MenuItem, Status, ToolTip, Tray};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const LOCK_TIMEOUT: Duration = Duration::from_secs(3);
const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/65-fosi-c3-uaccess.rules";
const MAX_TRACKED_CHILDREN: usize = 32;

#[derive(Clone)]
struct TrayState {
    status: Option<DeviceStatus>,
    hw_params_label: String,
    report: DoctorReport,
    stale_busy: bool,
    app_latest_tag: Option<String>,
    app_release_url: Option<String>,
    app_update_note: Option<String>,
    profile_names: Vec<String>,
    has_work_snapshot: bool,
    comms_clarity_active: bool,
}

struct FosiTray {
    state: TrayState,
    event_tx: mpsc::Sender<TrayEvent>,
    switch_busy: Arc<AtomicBool>,
    mic_busy: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixAction {
    EnableDuplex,
    TuneRates,
    StageUnity,
    DisableEq,
}

impl FixAction {
    fn into_action(self) -> TrayAction {
        match self {
            Self::EnableDuplex => TrayAction::EnableDuplex,
            Self::TuneRates => TrayAction::TuneRates,
            Self::StageUnity => TrayAction::StageUnity,
            Self::DisableEq => TrayAction::DisableEq,
        }
    }
}

enum TrayAction {
    OpenGui,
    Refresh,
    Quit,
    Panic,
    ToggleMute,
    ToggleGain,
    ToggleLed,
    ToggleEq,
    ToggleNr,
    ToggleMonitor,
    SetVoice(VoiceMode),
    SetDrc(Option<u8>),
    DisableEq,
    SetGameMode(GameMode),
    SwitchUac(bool),
    WorkCallMode,
    WorkCallCommsClarity,
    RestoreWorkSnapshot,
    ApplyProfile(String),
    MusicHiFiMode,
    EnableDuplex,
    TuneRates,
    StageUnity,
    MicCheckHear,
    OpenReleasePage(String),
}

enum TrayEvent {
    Action(TrayAction),
    AppUpdate {
        tag: Option<String>,
        url: Option<String>,
        note: Option<String>,
    },
    StateReady(Box<TrayState>),
    BusyChanged,
}

struct BusyGuard {
    flag: Arc<AtomicBool>,
    notify: Option<mpsc::Sender<TrayEvent>>,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        if let Some(tx) = &self.notify {
            let _ = tx.send(TrayEvent::BusyChanged);
        }
    }
}

fn try_reserve_busy(
    flag: &Arc<AtomicBool>,
    notify: Option<mpsc::Sender<TrayEvent>>,
) -> Option<BusyGuard> {
    if flag
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        if let Some(tx) = &notify {
            let _ = tx.send(TrayEvent::BusyChanged);
        }
        Some(BusyGuard {
            flag: Arc::clone(flag),
            notify,
        })
    } else {
        None
    }
}

enum WorkCmd {
    Refresh,
    ToggleMute,
    ToggleGain,
    ToggleLed,
    ToggleEq,
    ToggleNr,
    ToggleMonitor,
    SetVoice(VoiceMode),
    SetDrc(Option<u8>),
    DisableEq,
    SetGameMode(GameMode),
    SwitchUac {
        target_uac1: bool,
        _guard: BusyGuard,
    },
    WorkCallMode {
        _guard: BusyGuard,
    },
    WorkCallCommsClarity {
        _guard: BusyGuard,
    },
    RestoreWorkSnapshot {
        _guard: BusyGuard,
    },
    ApplyProfile {
        name: String,
        _guard: BusyGuard,
    },
    MusicHiFiMode {
        _guard: BusyGuard,
    },
    EnableDuplex,
    TuneRates,
    StageUnity,
}

/// DBusMenu treats single `_` as a keyboard mnemonic marker; double it so labels render verbatim.
fn escape_dbus_mnemonic(text: &str) -> String {
    text.replace('_', "__")
}

/// Merges a background probe snapshot into the main-loop SSOT state without losing app update info.
fn merge_worker_state(current: &TrayState, mut next: TrayState) -> TrayState {
    next.app_latest_tag = current.app_latest_tag.clone();
    next.app_release_url = current.app_release_url.clone();
    next.app_update_note = current.app_update_note.clone();
    next
}

fn action_needs_state_refresh(action: &TrayAction) -> bool {
    !matches!(
        action,
        TrayAction::OpenGui | TrayAction::OpenReleasePage(_) | TrayAction::Quit
    )
}

fn format_action_error(op: &str, err: impl std::fmt::Display) -> String {
    format!("fosi-c3-tray: {op} failed: {err}")
}

fn check_release_url_allowed(url: &str) -> Result<(), String> {
    if is_allowed_release_url(url) {
        Ok(())
    } else {
        Err(format!("disallowed release URL: {url}"))
    }
}

fn resolve_tray_state_from_probe_with_plugins(
    prev: Option<&TrayState>,
    outcome: ProbeOutcome,
    hw_params_label: String,
    udev_ok: bool,
    alsa: Option<&fosi_c3_core::audio::AlsaStreamInfo>,
    pw: &fosi_c3_core::audio::PipeWireSnapshot,
    audio_plugins: Option<&AudioPluginAvailability>,
) -> TrayState {
    match outcome {
        ProbeOutcome::LockBusy => {
            if let Some(last) = prev {
                let mut kept = last.clone();
                kept.hw_params_label = hw_params_label;
                kept.stale_busy = true;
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
            TrayState {
                status: None,
                hw_params_label,
                report,
                stale_busy: true,
                app_latest_tag: prev.and_then(|p| p.app_latest_tag.clone()),
                app_release_url: prev.and_then(|p| p.app_release_url.clone()),
                app_update_note: prev.and_then(|p| p.app_update_note.clone()),
                profile_names: prev.map(|p| p.profile_names.clone()).unwrap_or_default(),
                has_work_snapshot: prev.is_some_and(|p| p.has_work_snapshot),
                comms_clarity_active: prev.is_some_and(|p| p.comms_clarity_active),
            }
        }
        ProbeOutcome::Error(msg) => {
            eprintln!("fosi-c3-tray: device probe error: {msg}");
            let report = evaluate_doctor(&DoctorInput {
                udev_rule_present: udev_ok,
                device_status: None,
                active_preset_bands: None,
                holders: &[],
                alsa,
                pipewire: pw,
                audio_plugins,
            });
            TrayState {
                status: None,
                hw_params_label,
                report,
                stale_busy: false,
                app_latest_tag: prev.and_then(|p| p.app_latest_tag.clone()),
                app_release_url: prev.and_then(|p| p.app_release_url.clone()),
                app_update_note: prev.and_then(|p| p.app_update_note.clone()),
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
            TrayState {
                status,
                hw_params_label,
                report,
                stale_busy: false,
                app_latest_tag: prev.and_then(|p| p.app_latest_tag.clone()),
                app_release_url: prev.and_then(|p| p.app_release_url.clone()),
                app_update_note: prev.and_then(|p| p.app_update_note.clone()),
                profile_names: prev.map(|p| p.profile_names.clone()).unwrap_or_default(),
                has_work_snapshot: prev.is_some_and(|p| p.has_work_snapshot),
                comms_clarity_active: prev.is_some_and(|p| p.comms_clarity_active),
            }
        }
    }
}

#[cfg(test)]
fn resolve_tray_state_from_probe(
    prev: Option<&TrayState>,
    outcome: ProbeOutcome,
    hw_params_label: String,
    udev_ok: bool,
    alsa: Option<&fosi_c3_core::audio::AlsaStreamInfo>,
    pw: &fosi_c3_core::audio::PipeWireSnapshot,
) -> TrayState {
    resolve_tray_state_from_probe_with_plugins(
        prev,
        outcome,
        hw_params_label,
        udev_ok,
        alsa,
        pw,
        None,
    )
}

fn collect_state(prev: Option<&TrayState>) -> TrayState {
    let udev_ok = udev_rule_exists(Path::new(UDEV_RULE_PATH));
    let alsa = probe_alsa_c3(Path::new("/proc/asound"));
    let hw_params_label = alsa
        .as_ref()
        .and_then(|a| a.hw_params.as_ref())
        .map(|hp| format!("{} {} Hz", hp.format, hp.rate_hz))
        .unwrap_or_else(|| "idle".to_string());
    let pw = probe_pipewire();

    let outcome = probe_holders_and_status_checked(
        &runtime_dir(),
        LOCK_TIMEOUT,
        Path::new("/sys/class/hidraw"),
        Path::new("/proc"),
        None,
    );

    let plugins = detect_audio_plugins();
    let mut st = resolve_tray_state_from_probe_with_plugins(
        prev,
        outcome,
        hw_params_label,
        udev_ok,
        alsa.as_ref(),
        &pw,
        Some(&plugins),
    );
    if let Some(cfg_home) = resolve_config_home() {
        st.comms_clarity_active = has_comms_clarity_conf_at(&cfg_home);
        if let Ok(file) = load_profiles_at(&cfg_home) {
            st.profile_names = file.profiles.into_iter().map(|p| p.name).collect();
        }
    }
    st.has_work_snapshot = resolve_state_home()
        .and_then(|s| load_work_snapshot_at(&s).ok().flatten())
        .is_some();
    st
}

fn open_client() -> Result<(RuntimeLock, C3Client<LinuxHidTransport>), fosi_c3_core::hid::HidError>
{
    let lock = RuntimeLock::acquire(&runtime_dir(), LOCK_TIMEOUT)?;
    let devs = discover_devices_at(Path::new("/sys/class/hidraw"));
    let chosen = select_single_device(&devs, None)?;
    let transport = LinuxHidTransport::open(chosen)?;
    Ok((lock, C3Client::new(transport)))
}

fn write_stamp_logged(op: &str) {
    if let Err(e) = write_stamp_atomic(&runtime_dir(), op) {
        eprintln!("{}", format_action_error("stamp write", e));
    }
}

fn is_comms_clarity_mode_active(st: &DeviceStatus, comms_clarity_active: bool) -> bool {
    comms_clarity_active && st.uac_mode.is_uac1()
}

fn is_work_call_mode_active(st: &DeviceStatus, has_work_snapshot: bool) -> bool {
    st.uac_mode.is_uac1()
        && st.game_mode == GameMode::Off
        && (has_work_snapshot
            || (st.eq_enabled
                && st
                    .active_preset
                    .display_name()
                    .eq_ignore_ascii_case("Voice Calls")))
}

fn is_music_hifi_mode_active(st: &DeviceStatus, has_work_snapshot: bool) -> bool {
    !st.uac_mode.is_uac1() && !has_work_snapshot && !st.eq_enabled && st.gain == GainMode::Low
}

fn format_tooltip(state: &TrayState) -> (String, String) {
    let stale_tag = if state.stale_busy {
        " [Busy/Stale]"
    } else {
        ""
    };
    let title = match &state.status {
        Some(st) => {
            let vol = st
                .volume
                .attenuation_db()
                .map(|d| format!("{d:.1} dB"))
                .unwrap_or_else(|| "OUT MUTE".into());
            let mic_tag = if st.muted { " [Mic Muted]" } else { "" };
            let mode_tag = if is_comms_clarity_mode_active(st, state.comms_clarity_active) {
                " [Work/Call+Comms]"
            } else if is_work_call_mode_active(st, state.has_work_snapshot) {
                " [Work/Call]"
            } else if is_music_hifi_mode_active(st, state.has_work_snapshot) {
                " [Music/Hi-Fi]"
            } else {
                ""
            };
            format!(
                "Fosi Audio C3 ({}) | {vol}{mic_tag}{mode_tag}{stale_tag}",
                st.uac_mode.display_name()
            )
        }
        None if state.stale_busy => "Fosi Audio C3 (Busy — retrying)".to_string(),
        None => "Fosi Audio C3 (Disconnected)".to_string(),
    };
    let (run_ver, avail_ver) =
        resolve_tray_app_versions_with(fosi_c3_core::VERSION, state.app_latest_tag.as_deref());
    let ver_note = match avail_ver {
        Some(next) => format!(" | App v{run_ver} (Update: v{next})"),
        None => format!(" | App v{run_ver}"),
    };
    let desc = format!(
        "Calls/Mic: {} | Music/Hi-Fi: {} | ALSA: {}{ver_note}",
        state.report.calls_grade, state.report.music_grade, state.hw_params_label
    );
    (title, desc)
}

impl Tray for FosiTray {
    fn id(&self) -> String {
        "fosi-c3-tray".to_string()
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn status(&self) -> Status {
        if self.state.report.calls_grade == "D" || self.state.report.music_grade == "D" {
            Status::NeedsAttention
        } else {
            Status::Active
        }
    }

    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let state = match &self.state.status {
            None => TrayIconState::Disconnected,
            Some(st) if st.volume == VolumeAtten::Mute => TrayIconState::Muted,
            Some(st) if st.uac_mode.is_uac1() => TrayIconState::Uac1Comms,
            Some(_) => TrayIconState::Uac2HiRes,
        };
        build_icon_pixmaps(state)
    }

    fn title(&self) -> String {
        format_tooltip(&self.state).0
    }

    fn tool_tip(&self) -> ToolTip {
        let (title, description) = format_tooltip(&self.state);
        ToolTip {
            title,
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.event_tx.send(TrayEvent::Action(TrayAction::OpenGui));
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        let _ = self.event_tx.send(TrayEvent::Action(TrayAction::Panic));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items = Vec::new();
        let (title, grades) = format_tooltip(&self.state);
        items.push(MenuItem::Standard(StandardItem {
            label: escape_dbus_mnemonic(&title),
            enabled: false,
            ..Default::default()
        }));
        items.push(MenuItem::Standard(StandardItem {
            label: escape_dbus_mnemonic(&grades),
            enabled: false,
            ..Default::default()
        }));
        items.push(MenuItem::Separator);

        // Advisor warnings with 1-click fixes
        for diag in &self.state.report.items {
            if matches!(diag.severity, Severity::Warn | Severity::Critical) {
                let prefix = if diag.severity == Severity::Critical {
                    "!"
                } else {
                    "*"
                };
                let diag_title = escape_dbus_mnemonic(&diag.title);
                let tx = self.event_tx.clone();
                let fix = match diag.id.as_str() {
                    "uac1_mic_hidden_by_profile" => Some(FixAction::EnableDuplex),
                    "pw_allowed_rates" => Some(FixAction::TuneRates),
                    "double_attenuation" => Some(FixAction::StageUnity),
                    "double_eq" => Some(FixAction::DisableEq),
                    _ => None,
                };
                if let Some(fix_action) = fix {
                    items.push(MenuItem::Standard(StandardItem {
                        label: format!("{prefix} Fix: {diag_title}"),
                        activate: Box::new(move |_| {
                            let _ = tx.send(TrayEvent::Action(fix_action.into_action()));
                        }),
                        ..Default::default()
                    }));
                } else {
                    items.push(MenuItem::Standard(StandardItem {
                        label: format!("{prefix} {diag_title}"),
                        enabled: false,
                        ..Default::default()
                    }));
                }
            }
        }
        items.push(MenuItem::Separator);

        if let Some(st) = &self.state.status {
            let tx_m = self.event_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "Mic Mute".into(),
                checked: st.muted,
                activate: Box::new(move |_| {
                    let _ = tx_m.send(TrayEvent::Action(TrayAction::ToggleMute));
                }),
                ..Default::default()
            }));
            if st.uac_mode.is_uac1() {
                if let Some(nr_on) = st.ns_process {
                    let tx_nr = self.event_tx.clone();
                    items.push(MenuItem::Checkmark(CheckmarkItem {
                        label: "AI NR (exp.)".into(),
                        checked: nr_on,
                        activate: Box::new(move |_| {
                            let _ = tx_nr.send(TrayEvent::Action(TrayAction::ToggleNr));
                        }),
                        ..Default::default()
                    }));
                }
                if let Some(mon_on) = st.listen_switch {
                    let tx_mon = self.event_tx.clone();
                    items.push(MenuItem::Checkmark(CheckmarkItem {
                        label: "Mic Monitor (Sidetone)".into(),
                        checked: mon_on,
                        activate: Box::new(move |_| {
                            let _ = tx_mon.send(TrayEvent::Action(TrayAction::ToggleMonitor));
                        }),
                        ..Default::default()
                    }));
                }
                if let Some(vm) = st.ns_voice_mode {
                    const VOICES: [VoiceMode; 5] = [
                        VoiceMode::Original,
                        VoiceMode::Cartoon,
                        VoiceMode::Female,
                        VoiceMode::Male,
                        VoiceMode::Monster,
                    ];
                    let selected = VOICES.iter().position(|&v| v == vm).unwrap_or(0);
                    let tx_v = self.event_tx.clone();
                    items.push(MenuItem::SubMenu(SubMenu {
                        label: format!("Voice: {}", vm.label()),
                        submenu: vec![MenuItem::RadioGroup(RadioGroup {
                            selected,
                            select: Box::new(move |_, idx| {
                                if let Some(&mode) = VOICES.get(idx) {
                                    let _ =
                                        tx_v.send(TrayEvent::Action(TrayAction::SetVoice(mode)));
                                }
                            }),
                            options: VOICES
                                .iter()
                                .map(|v| RadioItem {
                                    label: v.label().into(),
                                    ..Default::default()
                                })
                                .collect(),
                        })],
                        ..Default::default()
                    }));
                }
                if let Some(mod_en) = st.fps_module_enable {
                    let cur_lvl = st.fps_drc_mode.unwrap_or(0);
                    let max_lvl = max_drc_level(st.firmware).unwrap_or(1);
                    let lbl = format_drc_label(mod_en.drc, cur_lvl);
                    let selected = if mod_en.drc {
                        usize::from(cur_lvl.min(max_lvl)) + 1
                    } else {
                        0
                    };
                    let mut options = vec![RadioItem {
                        label: "OFF".into(),
                        ..Default::default()
                    }];
                    for lvl in 0..=max_lvl {
                        options.push(RadioItem {
                            label: format_drc_label(true, lvl).into(),
                            ..Default::default()
                        });
                    }
                    let tx_d = self.event_tx.clone();
                    items.push(MenuItem::SubMenu(SubMenu {
                        label: format!("Blast DRC: {lbl}"),
                        submenu: vec![MenuItem::RadioGroup(RadioGroup {
                            selected,
                            select: Box::new(move |_, idx| {
                                let target = if idx == 0 {
                                    None
                                } else {
                                    u8::try_from(idx - 1).ok().filter(|&l| l <= max_lvl)
                                };
                                let _ = tx_d.send(TrayEvent::Action(TrayAction::SetDrc(target)));
                            }),
                            options,
                        })],
                        ..Default::default()
                    }));
                }
            }
            let tx_g = self.event_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "High Gain".into(),
                checked: st.gain == GainMode::High,
                activate: Box::new(move |_| {
                    let _ = tx_g.send(TrayEvent::Action(TrayAction::ToggleGain));
                }),
                ..Default::default()
            }));
            let tx_eq = self.event_tx.clone();
            let preset_name = escape_dbus_mnemonic(&st.active_preset.name);
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: format!("EQ ({preset_name})"),
                checked: st.eq_enabled,
                activate: Box::new(move |_| {
                    let _ = tx_eq.send(TrayEvent::Action(TrayAction::ToggleEq));
                }),
                ..Default::default()
            }));
            let tx_fps = self.event_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "StepSense FPS".into(),
                checked: st.game_mode == GameMode::FpsStepSense,
                activate: Box::new(move |_| {
                    let _ = tx_fps.send(TrayEvent::Action(TrayAction::SetGameMode(
                        GameMode::FpsStepSense,
                    )));
                }),
                ..Default::default()
            }));
            let tx_led = self.event_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "Main LED".into(),
                checked: st.led_enabled,
                activate: Box::new(move |_| {
                    let _ = tx_led.send(TrayEvent::Action(TrayAction::ToggleLed));
                }),
                ..Default::default()
            }));
            items.push(MenuItem::Separator);
        }

        let busy = self.switch_busy.load(Ordering::Acquire);
        let comms_active =
            self.state.status.as_ref().is_some_and(|st| {
                is_comms_clarity_mode_active(st, self.state.comms_clarity_active)
            });
        let work_active = !comms_active
            && self
                .state
                .status
                .as_ref()
                .is_some_and(|st| is_work_call_mode_active(st, self.state.has_work_snapshot));
        let music_active = self
            .state
            .status
            .as_ref()
            .is_some_and(|st| is_music_hifi_mode_active(st, self.state.has_work_snapshot));
        let tx_work = self.event_tx.clone();
        items.push(MenuItem::Checkmark(CheckmarkItem {
            label: MODE_WORK_CALL_LABEL.into(),
            checked: work_active,
            enabled: !busy,
            activate: Box::new(move |_| {
                let _ = tx_work.send(TrayEvent::Action(TrayAction::WorkCallMode));
            }),
            ..Default::default()
        }));
        let tx_comms = self.event_tx.clone();
        items.push(MenuItem::Checkmark(CheckmarkItem {
            label: MODE_WORK_COMMS_CLARITY_LABEL.into(),
            checked: comms_active,
            enabled: !busy,
            activate: Box::new(move |_| {
                let _ = tx_comms.send(TrayEvent::Action(TrayAction::WorkCallCommsClarity));
            }),
            ..Default::default()
        }));
        if self.state.has_work_snapshot {
            let tx_res = self.event_tx.clone();
            items.push(MenuItem::Standard(StandardItem {
                label: "Restore Previous".into(),
                enabled: !busy,
                activate: Box::new(move |_| {
                    let _ = tx_res.send(TrayEvent::Action(TrayAction::RestoreWorkSnapshot));
                }),
                ..Default::default()
            }));
        }
        let profile_submenu: Vec<MenuItem<Self>> = if self.state.profile_names.is_empty() {
            vec![MenuItem::Standard(StandardItem {
                label: "(No profiles saved)".into(),
                enabled: false,
                ..Default::default()
            })]
        } else {
            self.state
                .profile_names
                .iter()
                .map(|name| {
                    let tx_p = self.event_tx.clone();
                    let target_name = name.clone();
                    MenuItem::Standard(StandardItem {
                        label: escape_dbus_mnemonic(name),
                        enabled: !busy,
                        activate: Box::new(move |_| {
                            let _ = tx_p.send(TrayEvent::Action(TrayAction::ApplyProfile(
                                target_name.clone(),
                            )));
                        }),
                        ..Default::default()
                    })
                })
                .collect()
        };
        items.push(MenuItem::SubMenu(SubMenu {
            label: "Profiles".into(),
            submenu: profile_submenu,
            ..Default::default()
        }));
        let tx_music = self.event_tx.clone();
        items.push(MenuItem::Checkmark(CheckmarkItem {
            label: MODE_MUSIC_HIFI_LABEL.into(),
            checked: music_active,
            enabled: !busy,
            activate: Box::new(move |_| {
                let _ = tx_music.send(TrayEvent::Action(TrayAction::MusicHiFiMode));
            }),
            ..Default::default()
        }));
        if let Some(st) = &self.state.status {
            let is_uac1 = st.uac_mode.is_uac1();
            let tx_uac = self.event_tx.clone();
            items.push(MenuItem::Standard(StandardItem {
                label: if is_uac1 {
                    SWITCH_UAC2_ONLY_LABEL
                } else {
                    SWITCH_UAC1_ONLY_LABEL
                }
                .into(),
                enabled: !busy,
                activate: Box::new(move |_| {
                    let _ = tx_uac.send(TrayEvent::Action(TrayAction::SwitchUac(!is_uac1)));
                }),
                ..Default::default()
            }));
        }
        items.push(MenuItem::Separator);

        let (run_ver, avail_ver) = resolve_tray_app_versions_with(
            fosi_c3_core::VERSION,
            self.state.app_latest_tag.as_deref(),
        );
        match avail_ver {
            Some(next) => {
                let url = self
                    .state
                    .app_release_url
                    .as_deref()
                    .filter(|u| is_allowed_release_url(u))
                    .unwrap_or(RELEASE_PAGE_URL)
                    .to_string();
                let tx_u = self.event_tx.clone();
                let label = escape_dbus_mnemonic(&format!(
                    "App Update Available: v{next} (running v{run_ver})"
                ));
                items.push(MenuItem::Standard(StandardItem {
                    label,
                    activate: Box::new(move |_| {
                        let _ =
                            tx_u.send(TrayEvent::Action(TrayAction::OpenReleasePage(url.clone())));
                    }),
                    ..Default::default()
                }));
            }
            None => {
                let label = match self.state.app_update_note.as_deref() {
                    Some(note) => format!("App v{run_ver} (update check: {note})"),
                    None => format!("App v{run_ver} (DAC FW separate)"),
                };
                items.push(MenuItem::Standard(StandardItem {
                    label: escape_dbus_mnemonic(&label),
                    enabled: false,
                    ..Default::default()
                }));
            }
        }
        items.push(MenuItem::Separator);

        let tx_gui = self.event_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Open SPIDER S Panel…".into(),
            activate: Box::new(move |_| {
                let _ = tx_gui.send(TrayEvent::Action(TrayAction::OpenGui));
            }),
            ..Default::default()
        }));
        let mic_busy = self.mic_busy.load(Ordering::Acquire);
        let tx_mic = self.event_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: MIC_TEST_LABEL_FULL.into(),
            enabled: !mic_busy,
            activate: Box::new(move |_| {
                let _ = tx_mic.send(TrayEvent::Action(TrayAction::MicCheckHear));
            }),
            ..Default::default()
        }));
        let tx_p = self.event_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Safe Drop (-50 dB)".into(),
            activate: Box::new(move |_| {
                let _ = tx_p.send(TrayEvent::Action(TrayAction::Panic));
            }),
            ..Default::default()
        }));
        let tx_r = self.event_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Refresh".into(),
            activate: Box::new(move |_| {
                let _ = tx_r.send(TrayEvent::Action(TrayAction::Refresh));
            }),
            ..Default::default()
        }));
        let tx_q = self.event_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Quit".into(),
            activate: Box::new(move |_| {
                let _ = tx_q.send(TrayEvent::Action(TrayAction::Quit));
            }),
            ..Default::default()
        }));
        items
    }
}

/// Non-blockingly reaps exited child processes so neither GUI nor `xdg-open` leaves zombies.
fn reap_exited_children(children: &mut Vec<Child>) -> usize {
    let mut reaped = 0usize;
    children.retain_mut(|child| match child.try_wait() {
        Ok(Some(_)) | Err(_) => {
            reaped += 1;
            false
        }
        Ok(None) => true,
    });
    reaped
}

fn track_child(children: &mut Vec<Child>, mut child: Child) {
    reap_exited_children(children);
    if children.len() >= MAX_TRACKED_CHILDREN {
        let mut oldest = children.remove(0);
        eprintln!(
            "fosi-c3-tray: tracked child limit ({MAX_TRACKED_CHILDREN}) reached; reaping oldest off-thread"
        );
        if let Err(e) = std::thread::Builder::new()
            .name("child-reaper".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let _ = oldest.wait();
            })
        {
            eprintln!("{}", format_action_error("spawn overflow reaper", e));
        }
    }
    if !matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
        children.push(child);
    }
}

fn launch_gui(children: &mut Vec<Child>) {
    let candidate = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("fosi-c3-gui")));
    let cmd_res = match candidate {
        Some(ref path) if path.is_file() => new_self_command(path),
        _ => new_std_command("fosi-c3-gui"),
    };
    let mut cmd = match cmd_res {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", format_action_error("launch fosi-c3-gui", e));
            return;
        }
    };
    cmd.stdin(std::process::Stdio::null());
    match cmd.spawn() {
        Ok(child) => track_child(children, child),
        Err(e) => eprintln!("{}", format_action_error("launch fosi-c3-gui", e)),
    }
}

fn open_release_page(url: &str, children: &mut Vec<Child>) {
    if let Err(e) = check_release_url_allowed(url) {
        eprintln!("{}", format_action_error("open release page", e));
        return;
    }
    let mut cmd = match new_std_command("xdg-open") {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", format_action_error("open release page", e));
            return;
        }
    };
    cmd.stdin(std::process::Stdio::null());
    match cmd.args([url]).spawn() {
        Ok(child) => track_child(children, child),
        Err(e) => eprintln!("{}", format_action_error("open release page", e)),
    }
}

fn run_panic_safe_drop() {
    match open_client() {
        Ok((_l, mut c)) => match c.panic_safe_drop(false) {
            Ok(_) => write_stamp_logged("panic"),
            Err(e) => eprintln!("{}", format_action_error("panic safe drop", e)),
        },
        Err(e) => eprintln!("{}", format_action_error("panic safe drop", e)),
    }
}

fn run_work_cmd(cmd: WorkCmd) {
    match cmd {
        WorkCmd::Refresh => {}
        WorkCmd::ToggleMute => match open_client() {
            Ok((_l, mut c)) => match c.mute().and_then(|cur| c.set_mute(!cur, false)) {
                Ok(_) => write_stamp_logged("mute"),
                Err(e) => eprintln!("{}", format_action_error("toggle mic mute", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("toggle mic mute", e)),
        },
        WorkCmd::ToggleNr => match open_client() {
            Ok((_l, mut c)) => match c.ns_process().and_then(|cur| c.set_ns_process(!cur, false)) {
                Ok(_) => write_stamp_logged("nr"),
                Err(e) => eprintln!("{}", format_action_error("toggle AI NR", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("toggle AI NR", e)),
        },
        WorkCmd::ToggleMonitor => match open_client() {
            Ok((_l, mut c)) => {
                match c
                    .listen_switch()
                    .and_then(|cur| c.set_listen_switch(!cur, false))
                {
                    Ok(_) => write_stamp_logged("monitor"),
                    Err(e) => eprintln!("{}", format_action_error("toggle monitor", e)),
                }
            }
            Err(e) => eprintln!("{}", format_action_error("toggle monitor", e)),
        },
        WorkCmd::SetVoice(mode) => match open_client() {
            Ok((_l, mut c)) => match c.set_ns_voice_mode(mode, false) {
                Ok(_) => write_stamp_logged("voice"),
                Err(e) => eprintln!("{}", format_action_error("set voice mode", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("set voice mode", e)),
        },
        WorkCmd::SetDrc(level) => match open_client() {
            Ok((_l, mut c)) => {
                let res = (|| -> Result<(), fosi_c3_core::hid::HidError> {
                    let cur_en = c.fps_module_enable()?;
                    let enable = match level {
                        Some(lvl) => {
                            let _ = c.set_fps_drc_mode(lvl, false)?;
                            true
                        }
                        None => false,
                    };
                    let _ = c.set_fps_module_enable(
                        FpsModuleEnable {
                            drc: enable,
                            ..cur_en
                        },
                        false,
                    )?;
                    Ok(())
                })();
                match res {
                    Ok(()) => write_stamp_logged("drc"),
                    Err(e) => eprintln!("{}", format_action_error("set DRC", e)),
                }
            }
            Err(e) => eprintln!("{}", format_action_error("set DRC", e)),
        },
        WorkCmd::ToggleGain => match open_client() {
            Ok((_l, mut c)) => match c.gain().and_then(|cur| {
                let next = if cur == GainMode::Low {
                    GainMode::High
                } else {
                    GainMode::Low
                };
                c.set_gain(next, false)
            }) {
                Ok(_) => write_stamp_logged("gain"),
                Err(e) => eprintln!("{}", format_action_error("toggle gain", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("toggle gain", e)),
        },
        WorkCmd::ToggleLed => match open_client() {
            Ok((_l, mut c)) => match c
                .led_enabled()
                .and_then(|cur| c.set_led_enabled(!cur, false))
            {
                Ok(_) => write_stamp_logged("led"),
                Err(e) => eprintln!("{}", format_action_error("toggle LED", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("toggle LED", e)),
        },
        WorkCmd::ToggleEq => match open_client() {
            Ok((_l, mut c)) => match c.eq_enabled().and_then(|cur| c.set_eq_enabled(!cur, false)) {
                Ok(_) => write_stamp_logged("eq"),
                Err(e) => eprintln!("{}", format_action_error("toggle EQ", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("toggle EQ", e)),
        },
        WorkCmd::DisableEq => match open_client() {
            Ok((_l, mut c)) => match c.set_eq_enabled(false, false) {
                Ok(_) => write_stamp_logged("eq"),
                Err(e) => eprintln!("{}", format_action_error("disable EQ", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("disable EQ", e)),
        },
        WorkCmd::SetGameMode(mode) => match toggle_game_mode_safe_at(
            &runtime_dir(),
            Path::new("/sys/class/hidraw"),
            mode,
            false,
        ) {
            Ok(out) => eprintln!("fosi-c3-tray: {}", out.message),
            Err(e) => eprintln!("{}", format_action_error("set game mode", e)),
        },
        WorkCmd::SwitchUac {
            target_uac1,
            _guard,
        } => {
            let res = switch_uac_mode_safe_at(
                &runtime_dir(),
                Path::new("/sys/class/hidraw"),
                target_uac1,
                false,
            );
            drop(_guard);
            match res {
                Ok(out) => eprintln!("fosi-c3-tray: {}", out.message),
                Err(e) => eprintln!("{}", format_action_error("UAC switch", e)),
            }
        }
        WorkCmd::WorkCallMode { _guard } => {
            let res = match resolve_state_home() {
                Some(state_home) => apply_work_call_mode_with_snapshot_at(
                    &runtime_dir(),
                    &state_home,
                    Path::new("/sys/class/hidraw"),
                    false,
                    Default::default(),
                ),
                None => Err(fosi_c3_core::hid::HidError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing XDG_STATE_HOME/HOME",
                ))),
            };
            drop(_guard);
            match res {
                Ok(out) => eprintln!("fosi-c3-tray: {}", out.message),
                Err(e) => eprintln!("{}", format_action_error("Work/Call mode", e)),
            }
        }
        WorkCmd::WorkCallCommsClarity { _guard } => {
            let res = match (resolve_state_home(), resolve_config_home()) {
                (Some(state_home), Some(cfg_home)) => apply_work_call_comms_clarity_at(
                    &runtime_dir(),
                    &state_home,
                    &cfg_home,
                    Path::new("/sys/class/hidraw"),
                    false,
                    Default::default(),
                ),
                _ => Err(fosi_c3_core::hid::HidError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing XDG_STATE_HOME/CONFIG_HOME",
                ))),
            };
            drop(_guard);
            match res {
                Ok(out) => eprintln!("fosi-c3-tray: {}", out.message),
                Err(e) => eprintln!("{}", format_action_error("Work/Call Comms Clarity", e)),
            }
        }
        WorkCmd::RestoreWorkSnapshot { _guard } => {
            let res = match (resolve_state_home(), resolve_config_home()) {
                (Some(state_home), Some(cfg_home)) => restore_work_snapshot_with_comms_cleanup_at(
                    &runtime_dir(),
                    &state_home,
                    &cfg_home,
                    Path::new("/sys/class/hidraw"),
                    false,
                ),
                _ => Err(fosi_c3_core::hid::HidError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing XDG_STATE_HOME/CONFIG_HOME",
                ))),
            };
            drop(_guard);
            match res {
                Ok(out) => eprintln!("fosi-c3-tray: {}", out.message),
                Err(e) => eprintln!("{}", format_action_error("Restore previous", e)),
            }
        }
        WorkCmd::ApplyProfile { name, _guard } => {
            let res = match resolve_config_home() {
                Some(cfg_home) => load_profiles_at(&cfg_home)
                    .map_err(fosi_c3_core::hid::HidError::Io)
                    .and_then(|file| match find_profile(&file, &name) {
                        Some(p) => apply_profile_at(
                            &runtime_dir(),
                            &cfg_home,
                            Path::new("/sys/class/hidraw"),
                            p,
                            false,
                        ),
                        None => Err(fosi_c3_core::hid::HidError::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("profile '{name}' not found"),
                        ))),
                    }),
                None => Err(fosi_c3_core::hid::HidError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing XDG_CONFIG_HOME/HOME",
                ))),
            };
            drop(_guard);
            match res {
                Ok(out) => eprintln!("fosi-c3-tray: {}", out.message),
                Err(e) => eprintln!("{}", format_action_error("Apply profile", e)),
            }
        }
        WorkCmd::MusicHiFiMode { _guard } => {
            let res = match resolve_config_home() {
                Some(cfg_home) => apply_music_hifi_mode_at(
                    &runtime_dir(),
                    &cfg_home,
                    Path::new("/sys/class/hidraw"),
                    false,
                ),
                None => Err(fosi_c3_core::hid::HidError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing XDG_CONFIG_HOME/HOME",
                ))),
            };
            drop(_guard);
            match res {
                Ok(out) => eprintln!("fosi-c3-tray: {}", out.message),
                Err(e) => eprintln!("{}", format_action_error("Music/Hi-Fi mode", e)),
            }
        }
        WorkCmd::EnableDuplex => {
            if let Err(e) = enable_fosi_duplex_profile() {
                eprintln!("{}", format_action_error("enable duplex profile", e));
            }
        }
        WorkCmd::TuneRates => match tune_pw_allowed_rates(false) {
            Ok((_path, live)) => {
                if !live {
                    eprintln!(
                        "fosi-c3-tray: wrote 50-fosi-c3-rates.conf; restart PipeWire to apply"
                    );
                }
            }
            Err(e) => eprintln!("{}", format_action_error("tune PipeWire rates", e)),
        },
        WorkCmd::StageUnity => match open_client() {
            Ok((_l, mut c)) => match stage_pipewire_unity(&mut c, false, false) {
                Ok(_) => write_stamp_logged("vol"),
                Err(e) => eprintln!("{}", format_action_error("stage unity", e)),
            },
            Err(e) => eprintln!("{}", format_action_error("stage unity", e)),
        },
    }
}

fn spawn_action_worker(
    initial: TrayState,
    event_tx: mpsc::Sender<TrayEvent>,
    refresh_queued: Arc<AtomicBool>,
) -> mpsc::Sender<WorkCmd> {
    let (work_tx, work_rx) = mpsc::channel::<WorkCmd>();
    if let Err(e) = std::thread::Builder::new()
        .name("tray-worker".into())
        .spawn(move || {
            let mut worker_state = initial;
            while let Ok(cmd) = work_rx.recv() {
                let is_refresh = matches!(cmd, WorkCmd::Refresh);
                if is_refresh {
                    refresh_queued.store(false, Ordering::Release);
                }
                run_work_cmd(cmd);
                let next = collect_state(Some(&worker_state));
                worker_state = next.clone();
                if event_tx
                    .send(TrayEvent::StateReady(Box::new(next)))
                    .is_err()
                {
                    break;
                }
            }
        })
    {
        eprintln!("{}", format_action_error("spawn tray-worker", e));
    }
    work_tx
}

fn enqueue_refresh(work_tx: &mpsc::Sender<WorkCmd>, refresh_queued: &Arc<AtomicBool>) {
    if refresh_queued
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
        && let Err(e) = work_tx.send(WorkCmd::Refresh)
    {
        refresh_queued.store(false, Ordering::Release);
        eprintln!("{}", format_action_error("enqueue refresh", e));
    }
}

fn main() {
    if let Err(msg) = check_not_root(current_euid()) {
        eprintln!("error: fosi-c3-tray: {msg} (root breaks user PipeWire/D-Bus/Wayland sessions)");
        std::process::exit(1);
    }
    let _tray_lock = match SingleInstanceLock::try_acquire(&runtime_dir(), "fosi-c3-tray") {
        SingleInstanceOutcome::Acquired(lock) => lock,
        SingleInstanceOutcome::Busy => {
            eprintln!("fosi-c3-tray is already running (lock busy)");
            return;
        }
        SingleInstanceOutcome::Error(e) => {
            eprintln!("error: failed to acquire tray lock: {e}");
            std::process::exit(1);
        }
    };

    let (event_tx, event_rx) = mpsc::channel::<TrayEvent>();
    let switch_busy = Arc::new(AtomicBool::new(false));
    let mic_busy = Arc::new(AtomicBool::new(false));
    let panic_busy = Arc::new(AtomicBool::new(false));
    let refresh_queued = Arc::new(AtomicBool::new(false));

    let init_presence = probe_device_presence_at(Path::new("/sys/class/hidraw"));
    let mut last_state = collect_state(None);
    let mut last_hw = last_state.hw_params_label.clone();
    let mut hotplug = HotplugTracker::from_initial(init_presence, last_state.status.is_some());
    let tray = FosiTray {
        state: last_state.clone(),
        event_tx: event_tx.clone(),
        switch_busy: Arc::clone(&switch_busy),
        mic_busy: Arc::clone(&mic_busy),
    };
    let handle = match tray.spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("error: failed to spawn tray: {e}");
            std::process::exit(1);
        }
    };

    let work_tx = spawn_action_worker(
        last_state.clone(),
        event_tx.clone(),
        Arc::clone(&refresh_queued),
    );
    let watch_tx = event_tx.clone();
    let mut stamp_watcher = spawn_stamp_watcher(runtime_dir(), move || {
        watch_tx
            .send(TrayEvent::Action(TrayAction::Refresh))
            .is_ok()
    });
    let upd_tx = event_tx.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("tray-update-check".into())
        .spawn(move || {
            let outcome = check_upstream_release_detailed(false);
            if let Some(ref w) = outcome.cache_warning {
                eprintln!("{}", format_action_error("release cache", w));
            }
            if let Some(ref err) = outcome.error {
                eprintln!("{}", format_action_error("release check", err));
            }
            let note = outcome.status_note();
            let (tag, url) = match outcome.release {
                Some(rel) => (Some(rel.tag_name), Some(rel.html_url)),
                None => (None, None),
            };
            let _ = upd_tx.send(TrayEvent::AppUpdate { tag, url, note });
        })
    {
        eprintln!("{}", format_action_error("spawn tray-update-check", e));
    }

    let mut children: Vec<Child> = Vec::new();
    loop {
        match event_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(TrayEvent::Action(action)) => {
                reap_exited_children(&mut children);
                let needs_refresh = action_needs_state_refresh(&action);
                match action {
                    TrayAction::Quit => break,
                    TrayAction::OpenGui => launch_gui(&mut children),
                    TrayAction::OpenReleasePage(url) => open_release_page(&url, &mut children),
                    TrayAction::Refresh if needs_refresh => {
                        enqueue_refresh(&work_tx, &refresh_queued);
                    }
                    TrayAction::Panic => {
                        if let Some(guard) = try_reserve_busy(&panic_busy, None) {
                            let w_tx = work_tx.clone();
                            let r_flag = Arc::clone(&refresh_queued);
                            if let Err(e) = std::thread::Builder::new()
                                .name("panic-drop".into())
                                .spawn(move || {
                                    let _guard = guard;
                                    run_panic_safe_drop();
                                    enqueue_refresh(&w_tx, &r_flag);
                                })
                            {
                                eprintln!("{}", format_action_error("spawn panic-drop", e));
                            }
                        }
                    }
                    TrayAction::MicCheckHear => {
                        if let Some(guard) = try_reserve_busy(&mic_busy, Some(event_tx.clone()))
                            && let Err(e) = std::thread::Builder::new()
                                .name("mic-check".into())
                                .spawn(move || {
                                    let _guard = guard;
                                    match record_s16le_stereo_ram(3, 48_000) {
                                        Ok(samples) => {
                                            if let Err(e) =
                                                playback_s16le_stereo_ram(&samples, 48_000)
                                            {
                                                eprintln!(
                                                    "{}",
                                                    format_action_error("mic check playback", e)
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            eprintln!(
                                                "{}",
                                                format_action_error("mic check record", e)
                                            );
                                        }
                                    }
                                })
                        {
                            eprintln!("{}", format_action_error("spawn mic-check", e));
                        }
                    }
                    TrayAction::SwitchUac(target_uac1) => {
                        if let Some(guard) = try_reserve_busy(&switch_busy, Some(event_tx.clone()))
                            && let Err(e) = work_tx.send(WorkCmd::SwitchUac {
                                target_uac1,
                                _guard: guard,
                            })
                        {
                            eprintln!("{}", format_action_error("enqueue UAC switch", e));
                        }
                    }
                    TrayAction::WorkCallMode => {
                        if let Some(guard) = try_reserve_busy(&switch_busy, Some(event_tx.clone()))
                            && let Err(e) = work_tx.send(WorkCmd::WorkCallMode { _guard: guard })
                        {
                            eprintln!("{}", format_action_error("enqueue Work/Call mode", e));
                        }
                    }
                    TrayAction::WorkCallCommsClarity => {
                        if let Some(guard) = try_reserve_busy(&switch_busy, Some(event_tx.clone()))
                            && let Err(e) =
                                work_tx.send(WorkCmd::WorkCallCommsClarity { _guard: guard })
                        {
                            eprintln!(
                                "{}",
                                format_action_error("enqueue Work/Call Comms Clarity", e)
                            );
                        }
                    }
                    TrayAction::RestoreWorkSnapshot => {
                        if let Some(guard) = try_reserve_busy(&switch_busy, Some(event_tx.clone()))
                            && let Err(e) =
                                work_tx.send(WorkCmd::RestoreWorkSnapshot { _guard: guard })
                        {
                            eprintln!("{}", format_action_error("enqueue Restore previous", e));
                        }
                    }
                    TrayAction::ApplyProfile(name) => {
                        if let Some(guard) = try_reserve_busy(&switch_busy, Some(event_tx.clone()))
                            && let Err(e) = work_tx.send(WorkCmd::ApplyProfile {
                                name,
                                _guard: guard,
                            })
                        {
                            eprintln!("{}", format_action_error("enqueue Apply profile", e));
                        }
                    }
                    TrayAction::MusicHiFiMode => {
                        if let Some(guard) = try_reserve_busy(&switch_busy, Some(event_tx.clone()))
                            && let Err(e) = work_tx.send(WorkCmd::MusicHiFiMode { _guard: guard })
                        {
                            eprintln!("{}", format_action_error("enqueue Music/Hi-Fi mode", e));
                        }
                    }
                    TrayAction::ToggleMute => {
                        let _ = work_tx.send(WorkCmd::ToggleMute);
                    }
                    TrayAction::ToggleNr => {
                        let _ = work_tx.send(WorkCmd::ToggleNr);
                    }
                    TrayAction::ToggleMonitor => {
                        let _ = work_tx.send(WorkCmd::ToggleMonitor);
                    }
                    TrayAction::SetVoice(mode) => {
                        let _ = work_tx.send(WorkCmd::SetVoice(mode));
                    }
                    TrayAction::SetDrc(level) => {
                        let _ = work_tx.send(WorkCmd::SetDrc(level));
                    }
                    TrayAction::ToggleGain => {
                        let _ = work_tx.send(WorkCmd::ToggleGain);
                    }
                    TrayAction::ToggleLed => {
                        let _ = work_tx.send(WorkCmd::ToggleLed);
                    }
                    TrayAction::ToggleEq => {
                        let _ = work_tx.send(WorkCmd::ToggleEq);
                    }
                    TrayAction::DisableEq => {
                        let _ = work_tx.send(WorkCmd::DisableEq);
                    }
                    TrayAction::SetGameMode(mode) => {
                        let _ = work_tx.send(WorkCmd::SetGameMode(mode));
                    }
                    TrayAction::EnableDuplex => {
                        let _ = work_tx.send(WorkCmd::EnableDuplex);
                    }
                    TrayAction::TuneRates => {
                        let _ = work_tx.send(WorkCmd::TuneRates);
                    }
                    TrayAction::StageUnity => {
                        let _ = work_tx.send(WorkCmd::StageUnity);
                    }
                    TrayAction::Refresh => {}
                }
            }
            Ok(TrayEvent::AppUpdate { tag, url, note }) => {
                last_state.app_latest_tag = tag.clone();
                last_state.app_release_url = url.clone();
                last_state.app_update_note = note.clone();
                handle.update(|t| {
                    t.state.app_latest_tag = tag;
                    t.state.app_release_url = url;
                    t.state.app_update_note = note;
                });
            }
            Ok(TrayEvent::StateReady(next)) => {
                let merged = merge_worker_state(&last_state, *next);
                last_hw = merged.hw_params_label.clone();
                hotplug.record_probe(
                    probe_device_presence_at(Path::new("/sys/class/hidraw")),
                    merged.status.is_some(),
                );
                last_state = merged.clone();
                handle.update(|t| {
                    t.state = merged;
                });
            }
            Ok(TrayEvent::BusyChanged) => {
                handle.update(|t| {
                    t.state = last_state.clone();
                });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                reap_exited_children(&mut children);
                if last_state.stale_busy
                    || (!switch_busy.load(Ordering::Acquire)
                        && hotplug.poll_should_refresh(
                            probe_device_presence_at(Path::new("/sys/class/hidraw")),
                            last_state.status.is_some(),
                        ))
                {
                    enqueue_refresh(&work_tx, &refresh_queued);
                } else {
                    // Pure /proc read (zero subprocesses, zero HID); updates D-Bus only on change.
                    let hp = probe_alsa_hw_params(Path::new("/proc/asound"))
                        .map(|h| format!("{} {} Hz", h.format, h.rate_hz))
                        .unwrap_or_else(|| "idle".to_string());
                    if hp != last_hw {
                        last_hw = hp.clone();
                        last_state.hw_params_label = hp.clone();
                        handle.update(|t| {
                            t.state.hw_params_label = hp;
                        });
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(work_tx);
    stamp_watcher.stop();
    reap_exited_children(&mut children);
    handle.shutdown().wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use fosi_c3_core::audio::PipeWireSnapshot;
    use fosi_c3_core::doctor::{AdviceCategory, DiagnosticItem, DoctorReport};
    use fosi_c3_core::proto::{
        EqPresetCount, EqPresetMeta, FirmwareVersion, LedInfo, LedStatus, SampleFormat, UacMode,
        VolumeAtten,
    };
    use std::path::PathBuf;

    fn sample_status(uac_raw: &str, muted: bool) -> DeviceStatus {
        sample_status_with_preset(uac_raw, muted, "CLASIC")
    }

    fn sample_status_with_preset(uac_raw: &str, muted: bool, preset_name: &str) -> DeviceStatus {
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
                index: if uac_raw.contains('1') { 1 } else { 0 },
                name: uac_raw.into(),
            },
            uac_modes_available: vec![],
            sample_format: SampleFormat {
                rate_hz: 96_000,
                format_code: 0,
            },
            volume: VolumeAtten::HalfDb(40),
            muted,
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
                name: preset_name.into(),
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
        }
    }

    fn empty_pw() -> PipeWireSnapshot {
        PipeWireSnapshot {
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
        }
    }

    fn recv_action(rx: &mpsc::Receiver<TrayEvent>) -> TrayAction {
        match rx.try_recv().expect("expected TrayEvent::Action") {
            TrayEvent::Action(a) => a,
            _ => panic!("expected TrayEvent::Action"),
        }
    }

    #[test]
    fn tooltip_formats_disconnected_with_dual_grades() {
        let st = TrayState {
            status: None,
            hw_params_label: "S32_LE 96000 Hz".into(),
            report: DoctorReport {
                schema_version: 1,
                grade: "B".into(),
                calls_grade: "D".into(),
                music_grade: "B".into(),
                items: vec![],
            },
            stale_busy: false,
            app_latest_tag: None,
            app_release_url: None,
            app_update_note: None,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        let (title, desc) = format_tooltip(&st);
        assert!(title.contains("Disconnected"));
        assert!(desc.starts_with("Calls/Mic: D | Music/Hi-Fi: B | ALSA: S32_LE 96000 Hz | App v"));
    }

    #[test]
    fn tooltip_normalizes_uac_label_and_marks_stale_busy() {
        let st = TrayState {
            status: Some(sample_status("UAC2.0", false)),
            hw_params_label: "idle".into(),
            report: DoctorReport {
                schema_version: 1,
                grade: "B".into(),
                calls_grade: "B".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            stale_busy: true,
            app_latest_tag: None,
            app_release_url: None,
            app_update_note: None,
            profile_names: vec![],
            has_work_snapshot: false,
            comms_clarity_active: false,
        };
        let (title, _) = format_tooltip(&st);
        assert!(title.contains("(UAC 2.0)"));
        assert!(!title.contains("UAC2.0"));
        assert!(title.contains("[Busy/Stale]"));
    }

    #[test]
    fn lock_busy_preserves_last_known_status_and_grades() {
        let pw = empty_pw();
        let initial = resolve_tray_state_from_probe(
            None,
            ProbeOutcome::Ok {
                status: Some(Box::new(sample_status("UAC2.0", false))),
                bands: vec![],
                holders: vec![],
            },
            "idle".into(),
            true,
            None,
            &pw,
        );
        assert!(!initial.stale_busy);
        assert!(initial.status.is_some());

        let busy = resolve_tray_state_from_probe(
            Some(&initial),
            ProbeOutcome::LockBusy,
            "S32_LE 96000 Hz".into(),
            true,
            None,
            &pw,
        );
        assert!(busy.stale_busy);
        assert_eq!(busy.status, initial.status);
        assert_eq!(busy.report.calls_grade, initial.report.calls_grade);
        assert_eq!(busy.report.music_grade, initial.report.music_grade);
        assert_eq!(busy.hw_params_label, "S32_LE 96000 Hz");

        let busy_cold = resolve_tray_state_from_probe(
            None,
            ProbeOutcome::LockBusy,
            "idle".into(),
            true,
            None,
            &pw,
        );
        assert!(busy_cold.stale_busy);
        assert!(busy_cold.status.is_none());

        let err_state = resolve_tray_state_from_probe(
            Some(&initial),
            ProbeOutcome::Error("symlink rejected".into()),
            "idle".into(),
            true,
            None,
            &pw,
        );
        assert!(!err_state.stale_busy);
        assert!(err_state.status.is_none());
        let (title, _) = format_tooltip(&busy_cold);
        assert!(title.contains("Busy"));
    }

    #[test]
    fn menu_exposes_distinct_mode_uac_and_default_mic_labels() {
        let (tx, rx) = mpsc::channel();
        let tray = FosiTray {
            state: TrayState {
                status: Some(sample_status("UAC2.0", false)),
                hw_params_label: "idle".into(),
                report: DoctorReport {
                    schema_version: 1,
                    grade: "B".into(),
                    calls_grade: "B".into(),
                    music_grade: "A".into(),
                    items: vec![],
                },
                stale_busy: false,
                app_latest_tag: Some("v0.9.9".into()),
                app_release_url: Some(RELEASE_PAGE_URL.into()),
                app_update_note: None,
                profile_names: vec![],
                has_work_snapshot: false,
                comms_clarity_active: false,
            },
            event_tx: tx,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        let mut menu_items = tray.menu();
        let labels: Vec<String> = menu_items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Standard(s) => Some(s.label.clone()),
                MenuItem::Checkmark(c) => Some(c.label.clone()),
                _ => None,
            })
            .collect();
        let upd_item = menu_items
            .iter_mut()
            .find_map(|item| match item {
                MenuItem::Standard(s) if s.label.contains("App Update Available: v0.9.9") => {
                    Some(s)
                }
                _ => None,
            })
            .expect("missing app update menu item");
        assert!(upd_item.enabled);
        let mut dummy_tray = FosiTray {
            state: tray.state.clone(),
            event_tx: tray.event_tx.clone(),
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        (upd_item.activate)(&mut dummy_tray);
        assert!(matches!(
            recv_action(&rx),
            TrayAction::OpenReleasePage(url) if url == RELEASE_PAGE_URL
        ));

        let (tx2, _rx2) = mpsc::channel();
        let tray_local = FosiTray {
            state: TrayState {
                app_latest_tag: None,
                app_release_url: None,
                app_update_note: None,
                ..tray.state.clone()
            },
            event_tx: tx2,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        let info_item = tray_local
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Standard(s) if s.label.contains("DAC FW separate") => Some(s),
                _ => None,
            })
            .expect("missing app version info menu item");
        assert!(!info_item.enabled);

        let (tx3, _rx3) = mpsc::channel();
        let tray_err = FosiTray {
            state: TrayState {
                app_latest_tag: None,
                app_release_url: None,
                app_update_note: Some("GitHub API rate limit (HTTP 429)".into()),
                ..tray.state.clone()
            },
            event_tx: tx3,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        let err_item = tray_err
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Standard(s) if s.label.contains("HTTP 429") => Some(s),
                _ => None,
            })
            .expect("missing app update error menu item");
        assert!(!err_item.enabled);
        assert!(labels.contains(&MODE_WORK_CALL_LABEL.to_string()));
        assert!(labels.contains(&MODE_WORK_COMMS_CLARITY_LABEL.to_string()));
        assert!(labels.contains(&MODE_MUSIC_HIFI_LABEL.to_string()));
        assert!(labels.contains(&SWITCH_UAC1_ONLY_LABEL.to_string()));
        assert!(labels.contains(&MIC_TEST_LABEL_FULL.to_string()));
    }

    #[test]
    fn reap_exited_children_clears_finished_process() {
        let mut children = Vec::new();
        assert_eq!(reap_exited_children(&mut children), 0);
        let child = new_self_command(&std::env::current_exe().unwrap())
            .unwrap()
            .args(["--help"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        children.push(child);
        let start = std::time::Instant::now();
        let mut total_reaped = 0;
        while !children.is_empty() && start.elapsed() < Duration::from_secs(2) {
            total_reaped += reap_exited_children(&mut children);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(children.is_empty());
        assert_eq!(total_reaped, 1);
    }

    #[test]
    fn track_child_drops_finished_and_tracks_then_reaps_live_child() {
        if std::env::var_os("FOSI_TRAY_HOLD_STDIN").is_some() {
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut std::io::stdin(), &mut buf);
            return;
        }
        let wait_until_zombie = |pid: u32| {
            let stat_path = format!("/proc/{pid}/stat");
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if let Ok(stat) = std::fs::read_to_string(&stat_path)
                    && let Some((_, rest)) = stat.rsplit_once(')')
                    && rest.trim_start().starts_with('Z')
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("child pid {pid} did not reach zombie state within timeout");
        };
        let exe = std::env::current_exe().unwrap();
        let spawn_finished = || {
            let c = new_self_command(&exe)
                .unwrap()
                .args(["--help"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            wait_until_zombie(c.id());
            c
        };

        let mut children = Vec::new();
        track_child(&mut children, spawn_finished());
        assert!(children.is_empty(), "finished child must not be retained");

        let mut live = new_self_command(&exe)
            .unwrap()
            .args([
                "--exact",
                "tests::track_child_drops_finished_and_tracks_then_reaps_live_child",
            ])
            .env("FOSI_TRAY_HOLD_STDIN", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let live_stdin = live.stdin.take().unwrap();
        let live_pid = live.id();
        track_child(&mut children, live);
        assert_eq!(children.len(), 1, "live child must be tracked");
        assert_eq!(children[0].id(), live_pid);

        drop(live_stdin);
        wait_until_zombie(live_pid);
        track_child(&mut children, spawn_finished());
        assert!(
            children.is_empty(),
            "exited tracked child must be reaped and finished child dropped"
        );
    }

    #[test]
    fn menu_busy_flags_disable_items_and_wiring_sends_actions() {
        let (tx_busy, _rx_busy) = mpsc::channel();
        let tray_busy = FosiTray {
            state: TrayState {
                status: Some(sample_status("UAC1.0", false)),
                hw_params_label: "idle".into(),
                report: DoctorReport {
                    schema_version: 1,
                    grade: "A".into(),
                    calls_grade: "A".into(),
                    music_grade: "A".into(),
                    items: vec![],
                },
                stale_busy: false,
                app_latest_tag: None,
                app_release_url: None,
                app_update_note: None,
                profile_names: vec![],
                has_work_snapshot: false,
                comms_clarity_active: false,
            },
            event_tx: tx_busy,
            switch_busy: Arc::new(AtomicBool::new(true)),
            mic_busy: Arc::new(AtomicBool::new(true)),
        };
        for target_label in [
            MODE_WORK_CALL_LABEL,
            MODE_WORK_COMMS_CLARITY_LABEL,
            MODE_MUSIC_HIFI_LABEL,
            SWITCH_UAC2_ONLY_LABEL,
            MIC_TEST_LABEL_FULL,
        ] {
            let enabled = tray_busy
                .menu()
                .into_iter()
                .find_map(|m| match m {
                    MenuItem::Standard(s) if s.label == target_label => Some(s.enabled),
                    MenuItem::Checkmark(c) if c.label == target_label => Some(c.enabled),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing menu item {target_label}"));
            assert!(!enabled, "{target_label} must be disabled when busy");
        }

        let (tx, rx) = mpsc::channel();
        let mut tray = FosiTray {
            state: tray_busy.state.clone(),
            event_tx: tx,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        if let Some(st) = tray.state.status.as_mut() {
            st.ns_process = Some(true);
            st.listen_switch = Some(true);
            st.ns_voice_mode = Some(fosi_c3_core::proto::VoiceMode::Original);
            st.fps_module_enable = Some(fosi_c3_core::proto::FpsModuleEnable::all_off());
            st.fps_drc_mode = Some(0);
        }
        let mut items = tray.menu();
        let click_std = |items: &mut [MenuItem<FosiTray>], target: &mut FosiTray, label: &str| {
            let item = items
                .iter_mut()
                .find_map(|m| match m {
                    MenuItem::Standard(s) if s.label == label => Some(s),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing standard item {label}"));
            assert!(item.enabled, "{label} should be enabled");
            (item.activate)(target);
        };
        let click_chk = |items: &mut [MenuItem<FosiTray>], target: &mut FosiTray, label: &str| {
            let item = items
                .iter_mut()
                .find_map(|m| match m {
                    MenuItem::Checkmark(c) if c.label == label => Some(c),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing checkmark item {label}"));
            (item.activate)(target);
        };

        click_chk(&mut items, &mut tray, "Mic Mute");
        assert!(matches!(recv_action(&rx), TrayAction::ToggleMute));
        assert!(items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == "AI NR (exp.)" && c.checked,
            _ => false,
        }));
        assert!(items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == "Mic Monitor (Sidetone)" && c.checked,
            _ => false,
        }));
        click_chk(&mut items, &mut tray, "AI NR (exp.)");
        assert!(matches!(recv_action(&rx), TrayAction::ToggleNr));
        click_chk(&mut items, &mut tray, "Mic Monitor (Sidetone)");
        assert!(matches!(recv_action(&rx), TrayAction::ToggleMonitor));
        let select_sub_radio = |items: &mut [MenuItem<FosiTray>],
                                target: &mut FosiTray,
                                label: &str,
                                want_selected: usize,
                                click_idx: usize| {
            let sub = items
                .iter_mut()
                .find_map(|m| match m {
                    MenuItem::SubMenu(s) if s.label == label => Some(s),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing submenu {label}"));
            let group = match sub.submenu.first_mut() {
                Some(MenuItem::RadioGroup(g)) => g,
                _ => panic!("submenu {label} missing RadioGroup"),
            };
            assert_eq!(group.selected, want_selected, "{label} selected mismatch");
            (group.select)(target, click_idx);
        };
        select_sub_radio(&mut items, &mut tray, "Voice: original", 0, 3);
        assert!(matches!(
            recv_action(&rx),
            TrayAction::SetVoice(VoiceMode::Male)
        ));
        select_sub_radio(&mut items, &mut tray, "Blast DRC: OFF", 0, 4);
        assert!(matches!(recv_action(&rx), TrayAction::SetDrc(Some(3))));
        select_sub_radio(&mut items, &mut tray, "Blast DRC: OFF", 0, 0);
        assert!(matches!(recv_action(&rx), TrayAction::SetDrc(None)));
        click_chk(&mut items, &mut tray, "High Gain");
        assert!(matches!(recv_action(&rx), TrayAction::ToggleGain));
        click_chk(&mut items, &mut tray, "EQ (CLASIC)");
        assert!(matches!(recv_action(&rx), TrayAction::ToggleEq));
        click_chk(&mut items, &mut tray, "StepSense FPS");
        assert!(matches!(
            recv_action(&rx),
            TrayAction::SetGameMode(GameMode::FpsStepSense)
        ));
        click_chk(&mut items, &mut tray, "Main LED");
        assert!(matches!(recv_action(&rx), TrayAction::ToggleLed));
        click_chk(&mut items, &mut tray, MODE_WORK_CALL_LABEL);
        assert!(matches!(recv_action(&rx), TrayAction::WorkCallMode));
        click_chk(&mut items, &mut tray, MODE_WORK_COMMS_CLARITY_LABEL);
        assert!(matches!(recv_action(&rx), TrayAction::WorkCallCommsClarity));
        click_chk(&mut items, &mut tray, MODE_MUSIC_HIFI_LABEL);
        assert!(matches!(recv_action(&rx), TrayAction::MusicHiFiMode));
        click_std(&mut items, &mut tray, SWITCH_UAC2_ONLY_LABEL);
        assert!(matches!(recv_action(&rx), TrayAction::SwitchUac(false)));
        click_std(&mut items, &mut tray, "Open SPIDER S Panel…");
        assert!(matches!(recv_action(&rx), TrayAction::OpenGui));
        click_std(&mut items, &mut tray, MIC_TEST_LABEL_FULL);
        assert!(matches!(recv_action(&rx), TrayAction::MicCheckHear));
        click_std(&mut items, &mut tray, "Safe Drop (-50 dB)");
        assert!(matches!(recv_action(&rx), TrayAction::Panic));
        click_std(&mut items, &mut tray, "Refresh");
        assert!(matches!(recv_action(&rx), TrayAction::Refresh));
        click_std(&mut items, &mut tray, "Quit");
        assert!(matches!(recv_action(&rx), TrayAction::Quit));
    }

    #[test]
    fn menu_wires_advisor_fix_items_and_escapes_all_dynamic_underscores() {
        let (tx, rx) = mpsc::channel();
        let mut tray = FosiTray {
            state: TrayState {
                status: Some(sample_status_with_preset("UAC_CUSTOM", false, "FPS_Foot")),
                hw_params_label: "S32_LE 96000 Hz".into(),
                report: DoctorReport {
                    schema_version: 1,
                    grade: "D".into(),
                    calls_grade: "D".into(),
                    music_grade: "C".into(),
                    items: vec![
                        DiagnosticItem {
                            id: "uac1_mic_hidden_by_profile".into(),
                            category: AdviceCategory::Calls,
                            severity: Severity::Warn,
                            title: "Mic_hidden".into(),
                            detail: "d".into(),
                            fix_hint: None,
                        },
                        DiagnosticItem {
                            id: "pw_allowed_rates".into(),
                            category: AdviceCategory::Music,
                            severity: Severity::Warn,
                            title: "Rates".into(),
                            detail: "d".into(),
                            fix_hint: None,
                        },
                        DiagnosticItem {
                            id: "double_attenuation".into(),
                            category: AdviceCategory::System,
                            severity: Severity::Critical,
                            title: "Unity".into(),
                            detail: "d".into(),
                            fix_hint: None,
                        },
                        DiagnosticItem {
                            id: "double_eq".into(),
                            category: AdviceCategory::Music,
                            severity: Severity::Warn,
                            title: "Double_EQ".into(),
                            detail: "d".into(),
                            fix_hint: None,
                        },
                        DiagnosticItem {
                            id: "info_only".into(),
                            category: AdviceCategory::System,
                            severity: Severity::Warn,
                            title: "Manual_check".into(),
                            detail: "d".into(),
                            fix_hint: None,
                        },
                    ],
                },
                stale_busy: false,
                app_latest_tag: None,
                app_release_url: None,
                app_update_note: None,
                profile_names: vec![],
                has_work_snapshot: false,
                comms_clarity_active: false,
            },
            event_tx: tx,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };

        if let Some(st) = tray.state.status.as_mut() {
            st.ns_process = Some(true);
            st.listen_switch = Some(true);
            st.ns_voice_mode = Some(fosi_c3_core::proto::VoiceMode::Original);
            st.fps_module_enable = Some(fosi_c3_core::proto::FpsModuleEnable::all_off());
            st.fps_drc_mode = Some(0);
        }
        let mut items = tray.menu();
        assert!(items.iter().any(|m| match m {
            MenuItem::Standard(s) => s.label.contains("UAC__CUSTOM") && !s.enabled,
            _ => false,
        }));
        assert!(items.iter().any(|m| match m {
            MenuItem::Standard(s) => s.label.contains("S32__LE 96000 Hz") && !s.enabled,
            _ => false,
        }));
        assert!(items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == "EQ (FPS__Foot)",
            _ => false,
        }));

        let expected = [
            ("* Fix: Mic__hidden", TrayAction::EnableDuplex),
            ("* Fix: Rates", TrayAction::TuneRates),
            ("! Fix: Unity", TrayAction::StageUnity),
            ("* Fix: Double__EQ", TrayAction::DisableEq),
        ];
        for (label, want) in expected {
            let item = items
                .iter_mut()
                .find_map(|m| match m {
                    MenuItem::Standard(s) if s.label == label => Some(s),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing fix item {label}"));
            assert!(item.enabled);
            (item.activate)(&mut tray);
            let got = recv_action(&rx);
            assert_eq!(std::mem::discriminant(&got), std::mem::discriminant(&want));
        }

        let manual = items
            .iter()
            .find_map(|m| match m {
                MenuItem::Standard(s) if s.label == "* Manual__check" => Some(s),
                _ => None,
            })
            .expect("missing unfixable advisor item");
        assert!(!manual.enabled);
    }

    #[test]
    fn tray_status_icon_and_activate_callbacks_match_state() {
        let (tx, rx) = mpsc::channel();
        let make_tray = |status: Option<DeviceStatus>, calls: &str, music: &str| FosiTray {
            state: TrayState {
                status,
                hw_params_label: "idle".into(),
                report: DoctorReport {
                    schema_version: 1,
                    grade: "A".into(),
                    calls_grade: calls.into(),
                    music_grade: music.into(),
                    items: vec![],
                },
                stale_busy: false,
                app_latest_tag: None,
                app_release_url: None,
                app_update_note: None,
                profile_names: vec![],
                has_work_snapshot: false,
                comms_clarity_active: false,
            },
            event_tx: tx.clone(),
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };

        let mut disconnected = make_tray(None, "D", "A");
        assert_eq!(disconnected.id(), "fosi-c3-tray");
        assert_eq!(disconnected.category(), Category::Hardware);
        assert_eq!(disconnected.status(), Status::NeedsAttention);
        assert!(disconnected.icon_name().is_empty());
        assert!(!disconnected.icon_pixmap().is_empty());
        disconnected.activate(0, 0);
        assert!(matches!(recv_action(&rx), TrayAction::OpenGui));
        disconnected.secondary_activate(0, 0);
        assert!(matches!(recv_action(&rx), TrayAction::Panic));

        let muted = make_tray(Some(sample_status("UAC2.0", true)), "A", "D");
        assert_eq!(muted.status(), Status::NeedsAttention);
        assert!(!muted.icon_pixmap().is_empty());
        let (tt_title, _) = format_tooltip(&muted.state);
        assert!(tt_title.contains("dB") && tt_title.contains("[Mic Muted]"));

        // Output mute (VolumeAtten::Mute) drives red TrayIconState::Muted, distinct from UAC2.
        let mut out_muted_st = sample_status("UAC2.0", false);
        out_muted_st.volume = VolumeAtten::Mute;
        let out_muted = make_tray(Some(out_muted_st), "A", "A");
        let (out_tt, _) = format_tooltip(&out_muted.state);
        assert!(out_tt.contains("OUT MUTE") && !out_tt.contains("[Mic Muted]"));
        let uac2 = make_tray(Some(sample_status("UAC2.0", false)), "B", "A");
        assert_eq!(uac2.status(), Status::Active);
        assert!(!uac2.icon_pixmap().is_empty());
        assert_ne!(out_muted.icon_pixmap()[0].data, uac2.icon_pixmap()[0].data);
        assert_eq!(
            out_muted.icon_pixmap()[0].data,
            build_icon_pixmaps(TrayIconState::Muted)[0].data
        );
        assert_eq!(muted.icon_pixmap()[0].data, uac2.icon_pixmap()[0].data);

        let uac1 = make_tray(Some(sample_status("UAC1.0", false)), "A", "B");
        assert_eq!(uac1.status(), Status::Active);
        assert!(!uac1.icon_pixmap().is_empty());
    }

    #[test]
    fn helpers_cover_busy_guard_update_merge_refresh_filter_and_errors() {
        let busy = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let guard = try_reserve_busy(&busy, Some(tx.clone())).expect("first reserve succeeds");
        assert!(busy.load(Ordering::Acquire));
        assert!(matches!(rx.try_recv(), Ok(TrayEvent::BusyChanged)));
        assert!(try_reserve_busy(&busy, Some(tx)).is_none());
        drop(guard);
        assert!(!busy.load(Ordering::Acquire));
        assert!(matches!(rx.try_recv(), Ok(TrayEvent::BusyChanged)));

        let cur = TrayState {
            status: None,
            hw_params_label: "idle".into(),
            report: DoctorReport {
                schema_version: 1,
                grade: "A".into(),
                calls_grade: "A".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            stale_busy: false,
            app_latest_tag: Some("v0.9.9".into()),
            app_release_url: Some(RELEASE_PAGE_URL.into()),
            app_update_note: Some("HTTP 429".into()),
            profile_names: vec!["Work_MMX".into()],
            has_work_snapshot: true,
            comms_clarity_active: false,
        };
        let worker_next = TrayState {
            hw_params_label: "S32_LE 48000 Hz".into(),
            app_latest_tag: None,
            app_release_url: None,
            app_update_note: None,
            ..cur.clone()
        };
        let merged = merge_worker_state(&cur, worker_next);
        assert_eq!(merged.hw_params_label, "S32_LE 48000 Hz");
        assert_eq!(merged.app_latest_tag.as_deref(), Some("v0.9.9"));
        assert_eq!(merged.app_release_url.as_deref(), Some(RELEASE_PAGE_URL));
        assert_eq!(merged.app_update_note.as_deref(), Some("HTTP 429"));

        assert!(!action_needs_state_refresh(&TrayAction::OpenGui));
        assert!(!action_needs_state_refresh(&TrayAction::OpenReleasePage(
            RELEASE_PAGE_URL.into()
        )));
        assert!(!action_needs_state_refresh(&TrayAction::Quit));
        assert!(action_needs_state_refresh(&TrayAction::Refresh));
        assert!(action_needs_state_refresh(&TrayAction::ToggleMute));

        assert_eq!(escape_dbus_mnemonic("a_b_c"), "a__b__c");
        assert_eq!(
            format_action_error("toggle mute", "busy"),
            "fosi-c3-tray: toggle mute failed: busy"
        );
        assert!(check_release_url_allowed(RELEASE_PAGE_URL).is_ok());
        assert!(check_release_url_allowed("https://evil.example/x").is_err());

        let (wtx, wrx) = mpsc::channel();
        let queued = Arc::new(AtomicBool::new(false));
        enqueue_refresh(&wtx, &queued);
        enqueue_refresh(&wtx, &queued);
        assert!(matches!(wrx.try_recv(), Ok(WorkCmd::Refresh)));
        assert!(wrx.try_recv().is_err());

        let err = check_not_root(0).expect_err("euid=0 must be rejected");
        assert!(err.contains("euid=0"));
        assert!(check_not_root(1000).is_ok());
    }

    #[test]
    fn menu_profiles_submenu_escapes_underscores_and_wires_restore_previous() {
        let (tx, rx) = mpsc::channel();
        let mut tray = FosiTray {
            state: TrayState {
                status: None,
                hw_params_label: "idle".into(),
                report: DoctorReport {
                    schema_version: 1,
                    grade: "A".into(),
                    calls_grade: "A".into(),
                    music_grade: "A".into(),
                    items: vec![],
                },
                stale_busy: false,
                app_latest_tag: None,
                app_release_url: None,
                app_update_note: None,
                profile_names: vec!["Work_MMX_330".into(), "Music_HiFi".into()],
                has_work_snapshot: true,
                comms_clarity_active: false,
            },
            event_tx: tx,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        let mut items = tray.menu();
        let restore = items
            .iter_mut()
            .find_map(|m| match m {
                MenuItem::Standard(s) if s.label == "Restore Previous" => Some(s),
                _ => None,
            })
            .expect("Restore Previous missing");
        assert!(restore.enabled);
        (restore.activate)(&mut tray);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayEvent::Action(TrayAction::RestoreWorkSnapshot))
        ));

        let sub = items
            .iter_mut()
            .find_map(|m| match m {
                MenuItem::SubMenu(s) if s.label == "Profiles" => Some(s),
                _ => None,
            })
            .expect("Profiles submenu missing");
        let prof_item = sub
            .submenu
            .iter_mut()
            .find_map(|m| match m {
                MenuItem::Standard(s) if s.label == "Work__MMX__330" => Some(s),
                _ => None,
            })
            .expect("escaped profile item missing");
        (prof_item.activate)(&mut tray);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayEvent::Action(TrayAction::ApplyProfile(ref name))) if name == "Work_MMX_330"
        ));
    }

    #[test]
    fn resolve_tray_state_with_plugins_preserves_hid_contention_warning() {
        let pw = empty_pw();
        let plugins = AudioPluginAvailability::default();
        let st = resolve_tray_state_from_probe_with_plugins(
            None,
            ProbeOutcome::Ok {
                status: None,
                bands: vec![],
                holders: vec![(888, "chromium".into())],
            },
            "idle".into(),
            true,
            None,
            &pw,
            Some(&plugins),
        );
        assert!(
            st.report
                .items
                .iter()
                .any(|i| i.id == "hid_contention" && i.severity == Severity::Warn)
        );
        assert!(st.report.items.iter().any(|i| i.id == "comms_plugins"));
    }

    #[test]
    fn mode_active_predicates_drive_tray_checkmarks_and_tooltip() {
        let mut st_work = sample_status("UAC1.0", false);
        st_work.game_mode = GameMode::Off;
        st_work.eq_enabled = true;
        st_work.active_preset.name = "Voice Calls".into();
        assert!(is_work_call_mode_active(&st_work, false));
        assert!(!is_music_hifi_mode_active(&st_work, false));

        // Active via saved snapshot even if EQ preset name was changed.
        st_work.eq_enabled = true;
        st_work.active_preset.name = "Flat".into();
        assert!(!is_work_call_mode_active(&st_work, false));
        st_work.eq_enabled = false;
        assert!(is_work_call_mode_active(&st_work, true));
        assert!(!is_work_call_mode_active(&st_work, false));
        st_work.game_mode = GameMode::FpsStepSense;
        assert!(!is_work_call_mode_active(&st_work, true));

        let mut st_music = sample_status("UAC2.0", false);
        st_music.gain = GainMode::Low;
        st_music.eq_enabled = false;
        assert!(!is_work_call_mode_active(&st_music, false));
        assert!(is_music_hifi_mode_active(&st_music, false));
        assert!(!is_music_hifi_mode_active(&st_music, true));
        st_music.gain = GainMode::High;
        assert!(!is_music_hifi_mode_active(&st_music, false));
        st_music.gain = GainMode::Low;
        st_music.eq_enabled = true;
        assert!(!is_music_hifi_mode_active(&st_music, false));

        let tray_work = TrayState {
            status: Some(sample_status("UAC1.0", false)),
            hw_params_label: "idle".into(),
            report: DoctorReport {
                schema_version: 1,
                grade: "A".into(),
                calls_grade: "A".into(),
                music_grade: "A".into(),
                items: vec![],
            },
            stale_busy: false,
            app_latest_tag: None,
            app_release_url: None,
            app_update_note: None,
            profile_names: vec![],
            has_work_snapshot: true,
            comms_clarity_active: false,
        };
        assert!(format_tooltip(&tray_work).0.contains("[Work/Call]"));
        let (tx_w, _rx_w) = mpsc::channel();
        let tray_work_chk = FosiTray {
            state: tray_work.clone(),
            event_tx: tx_w,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        let work_items = tray_work_chk.menu();
        assert!(work_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_CALL_LABEL && c.checked,
            _ => false,
        }));
        assert!(work_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_COMMS_CLARITY_LABEL && !c.checked,
            _ => false,
        }));
        assert!(work_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_MUSIC_HIFI_LABEL && !c.checked,
            _ => false,
        }));
        let tray_comms = TrayState {
            comms_clarity_active: true,
            ..tray_work.clone()
        };
        assert!(format_tooltip(&tray_comms).0.contains("[Work/Call+Comms]"));
        assert!(!format_tooltip(&tray_comms).0.contains("[Work/Call] "));
        let (tx_c, _rx_c) = mpsc::channel();
        let tray_chk = FosiTray {
            state: tray_comms,
            event_tx: tx_c,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        let chk_items = tray_chk.menu();
        assert!(chk_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_COMMS_CLARITY_LABEL && c.checked,
            _ => false,
        }));
        assert!(chk_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_CALL_LABEL && !c.checked,
            _ => false,
        }));
        assert!(chk_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_MUSIC_HIFI_LABEL && !c.checked,
            _ => false,
        }));
        let tray_music = TrayState {
            status: Some(sample_status("UAC2.0", false)),
            has_work_snapshot: false,
            comms_clarity_active: false,
            ..tray_work.clone()
        };
        assert!(format_tooltip(&tray_music).0.contains("[Music/Hi-Fi]"));
        let (tx_m, _rx_m) = mpsc::channel();
        let tray_music_chk = FosiTray {
            state: tray_music,
            event_tx: tx_m,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        };
        let music_items = tray_music_chk.menu();
        assert!(music_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_MUSIC_HIFI_LABEL && c.checked,
            _ => false,
        }));
        assert!(music_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_COMMS_CLARITY_LABEL && !c.checked,
            _ => false,
        }));
        assert!(music_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_CALL_LABEL && !c.checked,
            _ => false,
        }));
        // Leftover 61-fosi-c3-comms.conf in UAC 2.0 must NOT activate Comms Clarity badge/checkmark.
        let tray_uac2_stale_comms = TrayState {
            status: Some(sample_status("UAC2.0", false)),
            has_work_snapshot: false,
            comms_clarity_active: true,
            ..tray_work.clone()
        };
        assert!(
            !format_tooltip(&tray_uac2_stale_comms)
                .0
                .contains("[Work/Call+Comms]")
        );
        let (tx_s, _rx_s) = mpsc::channel();
        let stale_items = FosiTray {
            state: tray_uac2_stale_comms,
            event_tx: tx_s,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        }
        .menu();
        assert!(stale_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_COMMS_CLARITY_LABEL && !c.checked,
            _ => false,
        }));
        assert!(stale_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_MUSIC_HIFI_LABEL && c.checked,
            _ => false,
        }));
        // Disconnected with leftover 61-fosi-c3-comms.conf must NOT check Comms Clarity.
        let tray_offline_comms = TrayState {
            status: None,
            has_work_snapshot: false,
            comms_clarity_active: true,
            ..tray_work
        };
        let (tx_o, _rx_o) = mpsc::channel();
        let off_items = FosiTray {
            state: tray_offline_comms,
            event_tx: tx_o,
            switch_busy: Arc::new(AtomicBool::new(false)),
            mic_busy: Arc::new(AtomicBool::new(false)),
        }
        .menu();
        assert!(off_items.iter().any(|m| match m {
            MenuItem::Checkmark(c) => c.label == MODE_WORK_COMMS_CLARITY_LABEL && !c.checked,
            _ => false,
        }));
    }
}
