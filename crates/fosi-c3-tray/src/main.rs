mod icon;

use fosi_c3_core::audio::{probe_alsa_c3, probe_alsa_hw_params, probe_pipewire};
use fosi_c3_core::doctor::{
    DoctorInput, DoctorReport, Severity, evaluate_doctor, udev_rule_exists,
};
use fosi_c3_core::exec::{new_self_command, new_std_command};
use fosi_c3_core::hid::{
    C3Client, DeviceStatus, LinuxHidTransport, ProbeOutcome, RuntimeLock, SingleInstanceLock,
    SingleInstanceOutcome, check_not_root, current_euid, discover_devices_at,
    probe_holders_and_status_checked, runtime_dir, select_single_device, spawn_stamp_watcher,
    write_stamp_atomic,
};
use fosi_c3_core::mic::{MIC_TEST_LABEL_FULL, playback_s16le_stereo_ram, record_s16le_stereo_ram};
use fosi_c3_core::pipewire_hygiene::{
    MODE_MUSIC_HIFI_LABEL, MODE_WORK_CALL_LABEL, SWITCH_UAC1_ONLY_LABEL, SWITCH_UAC2_ONLY_LABEL,
    apply_music_hifi_mode_at, apply_work_call_mode_at, enable_fosi_duplex_profile,
    stage_pipewire_unity, switch_uac_mode_safe_at, tune_pw_allowed_rates,
};
use fosi_c3_core::proto::{GainMode, GameMode};
use fosi_c3_core::update::{
    RELEASE_PAGE_URL, check_upstream_release, is_allowed_release_url,
    resolve_tray_app_versions_with,
};
use icon::{TrayIconState, build_icon_pixmaps};
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{Category, MenuItem, Status, ToolTip, Tray};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const LOCK_TIMEOUT: Duration = Duration::from_secs(3);
const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/65-fosi-c3-uaccess.rules";

#[derive(Clone)]
struct TrayState {
    status: Option<DeviceStatus>,
    hw_params_label: String,
    report: DoctorReport,
    stale_busy: bool,
    app_latest_tag: Option<String>,
    app_release_url: Option<String>,
}

struct FosiTray {
    state: TrayState,
    action_tx: mpsc::Sender<TrayAction>,
    switch_busy: Arc<AtomicBool>,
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
    DisableEq,
    SetGameMode(GameMode),
    SwitchUac(bool),
    WorkCallMode,
    MusicHiFiMode,
    EnableDuplex,
    TuneRates,
    StageUnity,
    MicCheckHear,
    OpenReleasePage(String),
}

fn resolve_tray_state_from_probe(
    prev: Option<&TrayState>,
    outcome: ProbeOutcome,
    hw_params_label: String,
    udev_ok: bool,
    alsa: Option<&fosi_c3_core::audio::AlsaStreamInfo>,
    pw: &fosi_c3_core::audio::PipeWireSnapshot,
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
            });
            TrayState {
                status: None,
                hw_params_label,
                report,
                stale_busy: true,
                app_latest_tag: prev.and_then(|p| p.app_latest_tag.clone()),
                app_release_url: prev.and_then(|p| p.app_release_url.clone()),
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
            });
            TrayState {
                status,
                hw_params_label,
                report,
                stale_busy: false,
                app_latest_tag: prev.and_then(|p| p.app_latest_tag.clone()),
                app_release_url: prev.and_then(|p| p.app_release_url.clone()),
            }
        }
    }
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

    resolve_tray_state_from_probe(prev, outcome, hw_params_label, udev_ok, alsa.as_ref(), &pw)
}

fn open_client() -> Result<(RuntimeLock, C3Client<LinuxHidTransport>), fosi_c3_core::hid::HidError>
{
    let lock = RuntimeLock::acquire(&runtime_dir(), LOCK_TIMEOUT)?;
    let devs = discover_devices_at(Path::new("/sys/class/hidraw"));
    let chosen = select_single_device(&devs, None)?;
    let transport = LinuxHidTransport::open(chosen)?;
    Ok((lock, C3Client::new(transport)))
}

fn format_tooltip(state: &TrayState) -> (String, String) {
    let stale_tag = if state.stale_busy {
        " [Busy/Stale]"
    } else {
        ""
    };
    let title = match &state.status {
        Some(st) => format!(
            "Fosi Audio C3 ({}) | {}{stale_tag}",
            st.uac_mode.display_name(),
            if st.muted {
                "MUTED".to_string()
            } else {
                st.volume
                    .attenuation_db()
                    .map(|d| format!("{d:.1} dB"))
                    .unwrap_or_else(|| "MUTE".into())
            }
        ),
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
            Some(st) if st.muted => TrayIconState::Muted,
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
        let _ = self.action_tx.send(TrayAction::OpenGui);
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        let _ = self.action_tx.send(TrayAction::Panic);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items = Vec::new();
        let (title, grades) = format_tooltip(&self.state);
        items.push(MenuItem::Standard(StandardItem {
            label: title,
            enabled: false,
            ..Default::default()
        }));
        items.push(MenuItem::Standard(StandardItem {
            // DBusMenu treats single '_' as a keyboard mnemonic marker; double it so 'S32_LE' renders verbatim.
            label: grades.replace('_', "__"),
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
                let tx = self.action_tx.clone();
                let action = match diag.id.as_str() {
                    "uac1_mic_hidden_by_profile" => Some(TrayAction::EnableDuplex),
                    "pw_allowed_rates" => Some(TrayAction::TuneRates),
                    "double_attenuation" => Some(TrayAction::StageUnity),
                    "double_eq" => Some(TrayAction::DisableEq),
                    _ => None,
                };
                if let Some(act) = action {
                    items.push(MenuItem::Standard(StandardItem {
                        label: format!("{prefix} Fix: {}", diag.title),
                        activate: Box::new(move |_| {
                            let send = match act {
                                TrayAction::EnableDuplex => TrayAction::EnableDuplex,
                                TrayAction::TuneRates => TrayAction::TuneRates,
                                TrayAction::StageUnity => TrayAction::StageUnity,
                                TrayAction::DisableEq => TrayAction::DisableEq,
                                _ => TrayAction::Refresh,
                            };
                            let _ = tx.send(send);
                        }),
                        ..Default::default()
                    }));
                } else {
                    items.push(MenuItem::Standard(StandardItem {
                        label: format!("{prefix} {}", diag.title),
                        enabled: false,
                        ..Default::default()
                    }));
                }
            }
        }
        items.push(MenuItem::Separator);

        if let Some(st) = &self.state.status {
            let tx_m = self.action_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "Mute".into(),
                checked: st.muted,
                activate: Box::new(move |_| {
                    let _ = tx_m.send(TrayAction::ToggleMute);
                }),
                ..Default::default()
            }));
            let tx_g = self.action_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "High Gain".into(),
                checked: st.gain == GainMode::High,
                activate: Box::new(move |_| {
                    let _ = tx_g.send(TrayAction::ToggleGain);
                }),
                ..Default::default()
            }));
            let tx_eq = self.action_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: format!("EQ ({})", st.active_preset.name),
                checked: st.eq_enabled,
                activate: Box::new(move |_| {
                    let _ = tx_eq.send(TrayAction::ToggleEq);
                }),
                ..Default::default()
            }));
            let tx_fps = self.action_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "StepSense FPS".into(),
                checked: st.game_mode == GameMode::FpsStepSense,
                activate: Box::new(move |_| {
                    let _ = tx_fps.send(TrayAction::SetGameMode(GameMode::FpsStepSense));
                }),
                ..Default::default()
            }));
            let tx_led = self.action_tx.clone();
            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "Main LED".into(),
                checked: st.led_enabled,
                activate: Box::new(move |_| {
                    let _ = tx_led.send(TrayAction::ToggleLed);
                }),
                ..Default::default()
            }));
            items.push(MenuItem::Separator);
        }

        let busy = self.switch_busy.load(Ordering::Acquire);
        let tx_work = self.action_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: MODE_WORK_CALL_LABEL.into(),
            enabled: !busy,
            activate: Box::new(move |_| {
                let _ = tx_work.send(TrayAction::WorkCallMode);
            }),
            ..Default::default()
        }));
        let tx_music = self.action_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: MODE_MUSIC_HIFI_LABEL.into(),
            enabled: !busy,
            activate: Box::new(move |_| {
                let _ = tx_music.send(TrayAction::MusicHiFiMode);
            }),
            ..Default::default()
        }));
        if let Some(st) = &self.state.status {
            let is_uac1 = st.uac_mode.is_uac1();
            let tx_uac = self.action_tx.clone();
            items.push(MenuItem::Standard(StandardItem {
                label: if is_uac1 {
                    SWITCH_UAC2_ONLY_LABEL
                } else {
                    SWITCH_UAC1_ONLY_LABEL
                }
                .into(),
                enabled: !busy,
                activate: Box::new(move |_| {
                    let _ = tx_uac.send(TrayAction::SwitchUac(!is_uac1));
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
                let tx_u = self.action_tx.clone();
                items.push(MenuItem::Standard(StandardItem {
                    label: format!("App Update Available: v{next} (running v{run_ver})"),
                    activate: Box::new(move |_| {
                        let _ = tx_u.send(TrayAction::OpenReleasePage(url.clone()));
                    }),
                    ..Default::default()
                }));
            }
            None => {
                items.push(MenuItem::Standard(StandardItem {
                    label: format!("App v{run_ver} (DAC FW separate)"),
                    enabled: false,
                    ..Default::default()
                }));
            }
        }
        items.push(MenuItem::Separator);

        let tx_gui = self.action_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Open SPIDER S Panel…".into(),
            activate: Box::new(move |_| {
                let _ = tx_gui.send(TrayAction::OpenGui);
            }),
            ..Default::default()
        }));
        let tx_mic = self.action_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: MIC_TEST_LABEL_FULL.into(),
            activate: Box::new(move |_| {
                let _ = tx_mic.send(TrayAction::MicCheckHear);
            }),
            ..Default::default()
        }));
        let tx_p = self.action_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Safe Drop (-50 dB)".into(),
            activate: Box::new(move |_| {
                let _ = tx_p.send(TrayAction::Panic);
            }),
            ..Default::default()
        }));
        let tx_r = self.action_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Refresh".into(),
            activate: Box::new(move |_| {
                let _ = tx_r.send(TrayAction::Refresh);
            }),
            ..Default::default()
        }));
        let tx_q = self.action_tx.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Quit".into(),
            activate: Box::new(move |_| {
                let _ = tx_q.send(TrayAction::Quit);
            }),
            ..Default::default()
        }));
        items
    }
}

fn reap_child_slot(slot: &std::sync::Mutex<Option<std::process::Child>>) {
    let child = slot.lock().ok().and_then(|mut guard| guard.take());
    if let Some(mut child) = child {
        let _ = child.wait();
    }
}

fn launch_gui() {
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
            eprintln!("fosi-c3-tray: refusing to launch fosi-c3-gui: {e}");
            return;
        }
    };
    cmd.stdin(std::process::Stdio::null());
    match cmd.spawn() {
        Ok(child) => {
            let slot = Arc::new(std::sync::Mutex::new(Some(child)));
            let thread_slot = Arc::clone(&slot);
            if let Err(e) = std::thread::Builder::new()
                .name("gui-reaper".into())
                .stack_size(128 * 1024)
                .spawn(move || {
                    reap_child_slot(&thread_slot);
                })
            {
                eprintln!("fosi-c3-tray: failed to spawn reaper thread: {e}");
                reap_child_slot(&slot);
            }
        }
        Err(e) => eprintln!("fosi-c3-tray: failed to launch fosi-c3-gui: {e}"),
    }
}

fn handle_action(action: TrayAction, switch_busy: &Arc<AtomicBool>) -> bool {
    match action {
        TrayAction::OpenGui => launch_gui(),
        TrayAction::Quit => return false,
        TrayAction::Refresh => {}
        TrayAction::Panic => {
            if let Ok((_l, mut c)) = open_client() {
                let _ = c.panic_safe_drop(false);
                let _ = write_stamp_atomic(&runtime_dir(), "panic");
            }
        }
        TrayAction::ToggleMute => {
            if let Ok((_l, mut c)) = open_client()
                && let Ok(cur) = c.mute()
                && c.set_mute(!cur, false).is_ok()
            {
                let _ = write_stamp_atomic(&runtime_dir(), "mute");
            }
        }
        TrayAction::ToggleGain => {
            if let Ok((_l, mut c)) = open_client()
                && let Ok(cur) = c.gain()
            {
                let next = if cur == GainMode::Low {
                    GainMode::High
                } else {
                    GainMode::Low
                };
                if c.set_gain(next, false).is_ok() {
                    let _ = write_stamp_atomic(&runtime_dir(), "gain");
                }
            }
        }
        TrayAction::ToggleLed => {
            if let Ok((_l, mut c)) = open_client()
                && let Ok(cur) = c.led_enabled()
                && c.set_led_enabled(!cur, false).is_ok()
            {
                let _ = write_stamp_atomic(&runtime_dir(), "led");
            }
        }
        TrayAction::ToggleEq => {
            if let Ok((_l, mut c)) = open_client()
                && let Ok(cur) = c.eq_enabled()
                && c.set_eq_enabled(!cur, false).is_ok()
            {
                let _ = write_stamp_atomic(&runtime_dir(), "eq");
            }
        }
        TrayAction::DisableEq => {
            if let Ok((_l, mut c)) = open_client()
                && c.set_eq_enabled(false, false).is_ok()
            {
                let _ = write_stamp_atomic(&runtime_dir(), "eq");
            }
        }
        TrayAction::SetGameMode(mode) => {
            if let Ok((_l, mut c)) = open_client()
                && let Ok(cur) = c.game_mode()
            {
                let next = if cur == mode { GameMode::Off } else { mode };
                if c.set_game_mode(next, false).is_ok() {
                    let _ = write_stamp_atomic(&runtime_dir(), "game");
                }
            }
        }
        TrayAction::SwitchUac(target_uac1) => {
            if !switch_busy.swap(true, Ordering::AcqRel) {
                let res = switch_uac_mode_safe_at(
                    &runtime_dir(),
                    Path::new("/sys/class/hidraw"),
                    target_uac1,
                    false,
                );
                switch_busy.store(false, Ordering::Release);
                if let Err(e) = res {
                    eprintln!("fosi-c3-tray: UAC switch failed: {e}");
                } else if let Ok(out) = res {
                    eprintln!("fosi-c3-tray: {}", out.message);
                }
            }
        }
        TrayAction::WorkCallMode => {
            if !switch_busy.swap(true, Ordering::AcqRel) {
                let res =
                    apply_work_call_mode_at(&runtime_dir(), Path::new("/sys/class/hidraw"), false);
                switch_busy.store(false, Ordering::Release);
                if let Err(e) = res {
                    eprintln!("fosi-c3-tray: Work/Call mode failed: {e}");
                } else if let Ok(out) = res {
                    eprintln!("fosi-c3-tray: {}", out.message);
                }
            }
        }
        TrayAction::MusicHiFiMode => {
            if !switch_busy.swap(true, Ordering::AcqRel) {
                let res =
                    apply_music_hifi_mode_at(&runtime_dir(), Path::new("/sys/class/hidraw"), false);
                switch_busy.store(false, Ordering::Release);
                if let Err(e) = res {
                    eprintln!("fosi-c3-tray: Music/Hi-Fi mode failed: {e}");
                } else if let Ok(out) = res {
                    eprintln!("fosi-c3-tray: {}", out.message);
                }
            }
        }
        TrayAction::EnableDuplex => {
            let _ = enable_fosi_duplex_profile();
        }
        TrayAction::TuneRates => {
            if let Ok((_path, live)) = tune_pw_allowed_rates(false) {
                if !live {
                    eprintln!(
                        "fosi-c3-tray: wrote 50-fosi-c3-rates.conf; restart PipeWire to apply"
                    );
                }
            }
        }
        TrayAction::StageUnity => {
            if let Ok((_l, mut c)) = open_client()
                && stage_pipewire_unity(&mut c, false, false).is_ok()
            {
                let _ = write_stamp_atomic(&runtime_dir(), "vol");
            }
        }
        TrayAction::MicCheckHear => {
            if let Ok(samples) = record_s16le_stereo_ram(3, 48_000) {
                let _ = playback_s16le_stereo_ram(&samples, 48_000);
            }
        }
        TrayAction::OpenReleasePage(url) => {
            if is_allowed_release_url(&url)
                && let Ok(mut cmd) = new_std_command("xdg-open")
            {
                let _ = cmd.args([url.as_str()]).spawn();
            }
        }
    }
    true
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

    let (tx, rx) = mpsc::channel::<TrayAction>();
    let switch_busy = Arc::new(AtomicBool::new(false));
    let mut last_state = collect_state(None);
    let mut last_hw = last_state.hw_params_label.clone();
    let tray = FosiTray {
        state: last_state.clone(),
        action_tx: tx.clone(),
        switch_busy: Arc::clone(&switch_busy),
    };
    let handle = match tray.spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("error: failed to spawn tray: {e}");
            std::process::exit(1);
        }
    };
    let watch_tx = tx.clone();
    spawn_stamp_watcher(runtime_dir(), move || {
        watch_tx.send(TrayAction::Refresh).is_ok()
    });
    let upd_handle = handle.clone();
    let _ = std::thread::Builder::new()
        .name("tray-update-check".into())
        .spawn(move || {
            if let Some(rel) = check_upstream_release(false) {
                upd_handle.update(|t| {
                    t.state.app_latest_tag = Some(rel.tag_name);
                    t.state.app_release_url = Some(rel.html_url);
                });
            }
        });

    loop {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(action) => {
                if !handle_action(action, &switch_busy) {
                    break;
                }
                let next = collect_state(Some(&last_state));
                last_hw = next.hw_params_label.clone();
                last_state = next.clone();
                handle.update(|t| {
                    t.state = next;
                });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_state.stale_busy {
                    let next = collect_state(Some(&last_state));
                    last_hw = next.hw_params_label.clone();
                    last_state = next.clone();
                    handle.update(|t| {
                        t.state = next;
                    });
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
    handle.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use fosi_c3_core::audio::PipeWireSnapshot;
    use fosi_c3_core::doctor::DoctorReport;
    use fosi_c3_core::proto::{
        EqPresetCount, EqPresetMeta, FirmwareVersion, LedInfo, LedStatus, SampleFormat, UacMode,
        VolumeAtten,
    };
    use std::path::PathBuf;

    fn sample_status(uac_raw: &str, muted: bool) -> DeviceStatus {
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
            has_user_rates_conf: false,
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
                app_latest_tag: Some("v0.2.0".into()),
                app_release_url: Some(RELEASE_PAGE_URL.into()),
            },
            action_tx: tx,
            switch_busy: Arc::new(AtomicBool::new(false)),
        };
        let mut menu_items = tray.menu();
        let labels: Vec<String> = menu_items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Standard(s) => Some(s.label.clone()),
                _ => None,
            })
            .collect();
        let upd_item = menu_items
            .iter_mut()
            .find_map(|item| match item {
                MenuItem::Standard(s) if s.label.contains("App Update Available: v0.2.0") => {
                    Some(s)
                }
                _ => None,
            })
            .expect("missing app update menu item");
        assert!(upd_item.enabled);
        let mut dummy_tray = FosiTray {
            state: tray.state.clone(),
            action_tx: tray.action_tx.clone(),
            switch_busy: Arc::new(AtomicBool::new(false)),
        };
        (upd_item.activate)(&mut dummy_tray);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayAction::OpenReleasePage(url)) if url == RELEASE_PAGE_URL
        ));

        let (tx2, _rx2) = mpsc::channel();
        let tray_local = FosiTray {
            state: TrayState {
                app_latest_tag: None,
                app_release_url: None,
                ..tray.state.clone()
            },
            action_tx: tx2,
            switch_busy: Arc::new(AtomicBool::new(false)),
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
        assert!(labels.contains(&MODE_WORK_CALL_LABEL.to_string()));
        assert!(labels.contains(&MODE_MUSIC_HIFI_LABEL.to_string()));
        assert!(labels.contains(&SWITCH_UAC1_ONLY_LABEL.to_string()));
        assert!(labels.contains(&MIC_TEST_LABEL_FULL.to_string()));
    }

    #[test]
    fn reap_child_slot_reaps_once_and_handles_empty() {
        let empty = std::sync::Mutex::new(None);
        reap_child_slot(&empty);
        let child = new_self_command(&std::env::current_exe().unwrap())
            .unwrap()
            .args(["--help"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let slot = std::sync::Mutex::new(Some(child));
        reap_child_slot(&slot);
        assert!(slot.lock().unwrap().is_none());
        reap_child_slot(&slot);
    }

    #[test]
    fn menu_switch_busy_disables_mode_and_uac_items_and_wiring_sends_actions() {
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
            },
            action_tx: tx_busy,
            switch_busy: Arc::new(AtomicBool::new(true)),
        };
        for target_label in [
            MODE_WORK_CALL_LABEL,
            MODE_MUSIC_HIFI_LABEL,
            SWITCH_UAC2_ONLY_LABEL,
        ] {
            let item = tray_busy
                .menu()
                .into_iter()
                .find_map(|m| match m {
                    MenuItem::Standard(s) if s.label == target_label => Some(s),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing menu item {target_label}"));
            assert!(!item.enabled, "{target_label} must be disabled when busy");
        }

        let (tx, rx) = mpsc::channel();
        let mut tray = FosiTray {
            state: tray_busy.state.clone(),
            action_tx: tx,
            switch_busy: Arc::new(AtomicBool::new(false)),
        };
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

        click_chk(&mut items, &mut tray, "Mute");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::ToggleMute)));
        click_chk(&mut items, &mut tray, "High Gain");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::ToggleGain)));
        click_chk(&mut items, &mut tray, "EQ (CLASIC)");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::ToggleEq)));
        click_chk(&mut items, &mut tray, "StepSense FPS");
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayAction::SetGameMode(GameMode::FpsStepSense))
        ));
        click_chk(&mut items, &mut tray, "Main LED");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::ToggleLed)));
        click_std(&mut items, &mut tray, MODE_WORK_CALL_LABEL);
        assert!(matches!(rx.try_recv(), Ok(TrayAction::WorkCallMode)));
        click_std(&mut items, &mut tray, MODE_MUSIC_HIFI_LABEL);
        assert!(matches!(rx.try_recv(), Ok(TrayAction::MusicHiFiMode)));
        click_std(&mut items, &mut tray, SWITCH_UAC2_ONLY_LABEL);
        assert!(matches!(rx.try_recv(), Ok(TrayAction::SwitchUac(false))));
        click_std(&mut items, &mut tray, "Open SPIDER S Panel…");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::OpenGui)));
        click_std(&mut items, &mut tray, "Safe Drop (-50 dB)");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::Panic)));
        click_std(&mut items, &mut tray, "Refresh");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::Refresh)));
        click_std(&mut items, &mut tray, "Quit");
        assert!(matches!(rx.try_recv(), Ok(TrayAction::Quit)));
    }

    #[test]
    fn menu_wires_advisor_fix_items_and_escapes_underscores() {
        use fosi_c3_core::doctor::{AdviceCategory, DiagnosticItem};

        let (tx, rx) = mpsc::channel();
        let mut tray = FosiTray {
            state: TrayState {
                status: Some(sample_status("UAC1.0", false)),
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
                            title: "Mic hidden".into(),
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
                            title: "Double EQ".into(),
                            detail: "d".into(),
                            fix_hint: None,
                        },
                        DiagnosticItem {
                            id: "info_only".into(),
                            category: AdviceCategory::System,
                            severity: Severity::Warn,
                            title: "Manual check".into(),
                            detail: "d".into(),
                            fix_hint: None,
                        },
                    ],
                },
                stale_busy: false,
                app_latest_tag: None,
                app_release_url: None,
            },
            action_tx: tx,
            switch_busy: Arc::new(AtomicBool::new(false)),
        };

        let mut items = tray.menu();
        let header_has_escaped = items.iter().any(|m| match m {
            MenuItem::Standard(s) => s.label.contains("S32__LE 96000 Hz") && !s.enabled,
            _ => false,
        });
        assert!(
            header_has_escaped,
            "DBusMenu mnemonic underscore must be doubled"
        );

        let expected = [
            ("* Fix: Mic hidden", TrayAction::EnableDuplex),
            ("* Fix: Rates", TrayAction::TuneRates),
            ("! Fix: Unity", TrayAction::StageUnity),
            ("* Fix: Double EQ", TrayAction::DisableEq),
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
            let got = rx.try_recv().expect("expected TrayAction");
            assert_eq!(std::mem::discriminant(&got), std::mem::discriminant(&want));
        }

        let manual = items
            .iter()
            .find_map(|m| match m {
                MenuItem::Standard(s) if s.label == "* Manual check" => Some(s),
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
            },
            action_tx: tx.clone(),
            switch_busy: Arc::new(AtomicBool::new(false)),
        };

        let mut disconnected = make_tray(None, "D", "A");
        assert_eq!(disconnected.id(), "fosi-c3-tray");
        assert_eq!(disconnected.category(), Category::Hardware);
        assert_eq!(disconnected.status(), Status::NeedsAttention);
        assert!(disconnected.icon_name().is_empty());
        assert!(!disconnected.icon_pixmap().is_empty());
        disconnected.activate(0, 0);
        assert!(matches!(rx.try_recv(), Ok(TrayAction::OpenGui)));
        disconnected.secondary_activate(0, 0);
        assert!(matches!(rx.try_recv(), Ok(TrayAction::Panic)));

        let muted = make_tray(Some(sample_status("UAC2.0", true)), "A", "D");
        assert_eq!(muted.status(), Status::NeedsAttention);
        assert!(!muted.icon_pixmap().is_empty());

        let uac1 = make_tray(Some(sample_status("UAC1.0", false)), "A", "B");
        assert_eq!(uac1.status(), Status::Active);
        assert!(!uac1.icon_pixmap().is_empty());

        let uac2 = make_tray(Some(sample_status("UAC2.0", false)), "B", "A");
        assert_eq!(uac2.status(), Status::Active);
        assert!(!uac2.icon_pixmap().is_empty());
    }

    #[test]
    fn handle_action_quit_refresh_switch_busy_guard_and_root_guard() {
        let busy = Arc::new(AtomicBool::new(false));
        assert!(handle_action(TrayAction::Refresh, &busy));
        assert!(!handle_action(TrayAction::Quit, &busy));

        // When switch_busy is already set, mode/UAC switches must short-circuit without clearing it.
        busy.store(true, Ordering::Release);
        assert!(handle_action(TrayAction::SwitchUac(true), &busy));
        assert!(busy.load(Ordering::Acquire));
        assert!(handle_action(TrayAction::WorkCallMode, &busy));
        assert!(busy.load(Ordering::Acquire));
        assert!(handle_action(TrayAction::MusicHiFiMode, &busy));
        assert!(busy.load(Ordering::Acquire));

        let err = check_not_root(0).expect_err("euid=0 must be rejected");
        assert!(err.contains("euid=0"));
        assert!(check_not_root(1000).is_ok());
    }
}
