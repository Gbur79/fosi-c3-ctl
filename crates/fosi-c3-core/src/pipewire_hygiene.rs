use crate::audio::{
    PipeWireSnapshot, is_fosi_hardware_sink_name, is_safe_pw_object_name,
    non_fosi_unmuted_sink_ids, parse_fosi_pw_card_name, parse_fosi_pw_sink_name,
    parse_fosi_pw_source_name, probe_pipewire_checked, resolve_config_home, set_pw_default,
    set_pw_sink_mute,
};
use crate::exec::{PW_CMD_TIMEOUT_SECS, run_capture_timeout};
use crate::hid::{
    C3Client, DeviceStatus, HidError, LinuxHidTransport, RuntimeLock, Transport, UacSwitchAck,
    current_euid, discover_devices_at, format_unmute_hint, select_single_device,
    write_stamp_atomic,
};
use crate::mic::{
    MicHygieneSpec, check_nr_aec_conflicts, mmx_330_pro_mic_hygiene, validate_mic_hygiene,
};
use crate::peq::{
    ApoFullProfile, CommsCascadePlan, CommsCascadeRequest, CompressorConfig, CompressorPlugin,
    build_comms_clarity_cascade, detect_audio_plugins, validate_comms_compressor,
    validate_pw_filter,
};
use crate::profiles::{
    LocalProfile, ProfileEqMode, WorkCallSnapshot, capture_work_snapshot, clear_work_snapshot_at,
    load_work_snapshot_at, mmx_330_pro_work_profile, save_work_snapshot_at, validate_profile,
};
use crate::proto::{
    EqBand, FilterType, FpsModuleEnable, GainMode, GameMode, STAGE_UNITY_MAX_HIGH_GAIN_ATTEN,
    STAGE_UNITY_MAX_LOW_GAIN_ATTEN, VoiceMode, VolumeAtten,
};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const FOSI_PW_CARD_NAME_LEGACY: &str = "alsa_card.usb-Fosi_Fosi_Audio_C3-00";
pub const FOSI_DUPLEX_PROFILE: &str = "output:analog-stereo+input:analog-stereo";
pub const ALLOWED_RATES_PW_VALUE: &str =
    "[ 44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000 ]";
pub const VOICE_CALLS_PREAMP_DB: i32 = -4;
pub const MODE_WORK_CALL_LABEL: &str = "Work / Call: UAC 1.0 + Low Gain + Voice EQ";
pub const MODE_WORK_COMMS_CLARITY_LABEL: &str = "Work / Call + Comms Clarity (HPF 95 Hz + Mono)";
pub const MODE_MUSIC_HIFI_LABEL: &str = "Music / Hi-Fi: UAC 2.0 + Low Gain + EQ Off";
pub const SWITCH_UAC1_ONLY_LABEL: &str = "UAC 1.0 Only (Keep Gain/EQ)";
pub const SWITCH_UAC2_ONLY_LABEL: &str = "UAC 2.0 Only (Keep Gain/EQ)";
const UAC_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const UAC_REENUM_MAX_WAIT: Duration = Duration::from_secs(6);
const PW_SETTLE_MAX_WAIT: Duration = Duration::from_secs(4);
const PW_POLL_INTERVAL: Duration = Duration::from_millis(200);
const PW_STREAM_SETTLE: Duration = Duration::from_millis(180);
const MAX_PW_TITLE_CHARS: usize = 80;

static CONF_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn pw_conf_dir_at(config_home: &Path) -> PathBuf {
    config_home.join("pipewire/pipewire.conf.d")
}

fn require_config_home() -> io::Result<PathBuf> {
    resolve_config_home()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no absolute XDG_CONFIG_HOME/HOME"))
}

pub fn rates_conf_path_at(config_home: &Path) -> PathBuf {
    pw_conf_dir_at(config_home).join("50-fosi-c3-rates.conf")
}

pub fn rates_conf_path() -> Option<PathBuf> {
    Some(rates_conf_path_at(&resolve_config_home()?))
}

pub fn hybrid_peq_conf_path_at(config_home: &Path) -> PathBuf {
    pw_conf_dir_at(config_home).join("60-fosi-c3-peq.conf")
}

pub fn hybrid_peq_conf_path() -> Option<PathBuf> {
    Some(hybrid_peq_conf_path_at(&resolve_config_home()?))
}

pub fn comms_clarity_conf_path_at(config_home: &Path) -> PathBuf {
    pw_conf_dir_at(config_home).join("61-fosi-c3-comms.conf")
}

pub fn comms_clarity_conf_path() -> Option<PathBuf> {
    Some(comms_clarity_conf_path_at(&resolve_config_home()?))
}

/// Returns `true` if `61-fosi-c3-comms.conf` exists.
pub fn has_comms_clarity_conf_at(config_home: &Path) -> bool {
    comms_clarity_conf_path_at(config_home).exists()
}

/// Returns `true` if either `60-fosi-c3-peq.conf` or `61-fosi-c3-comms.conf` exists.
pub fn has_active_pw_eq_conf_at(config_home: &Path) -> bool {
    hybrid_peq_conf_path_at(config_home).exists() || has_comms_clarity_conf_at(config_home)
}

pub(crate) fn write_file_atomic_nofollow_mode(
    path: &Path,
    content: &str,
    mode: u32,
) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("config path has no parent: {}", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing to overwrite symlink at {}", path.display()),
            ));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to overwrite non-regular file at {}",
                    path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("fosi-c3.conf");
    let pid = std::process::id();
    let uid = current_euid();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut last_err = None;
    for _ in 0..4 {
        let seq = CONF_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{pid}.{nanos}.{seq}.tmp"));
        let mut f = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        let meta = match f.metadata() {
            Ok(m) => m,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        if !meta.is_file() || meta.uid() != uid {
            let _ = fs::remove_file(&tmp);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("unsafe temp file at {}", tmp.display()),
            ));
        }
        let res = (|| -> io::Result<()> {
            f.write_all(content.as_bytes())?;
            f.sync_data()?;
            drop(f);
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        return Ok(());
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("could not allocate temp config file")))
}

fn write_file_atomic_nofollow(path: &Path, content: &str) -> io::Result<()> {
    write_file_atomic_nofollow_mode(path, content, 0o644)
}

pub fn render_allowed_rates_conf() -> String {
    "# Generated by fosi-c3 pipewire tune-rates\n\
     context.properties = {\n\
     \x20   default.clock.allowed-rates = [ 44100 48000 88200 96000 176400 192000 352800 384000 ]\n\
     }\n"
    .to_string()
}

pub fn write_allowed_rates_conf_at(config_home: &Path, dry_run: bool) -> io::Result<PathBuf> {
    let path = rates_conf_path_at(config_home);
    if !dry_run {
        write_file_atomic_nofollow(&path, &render_allowed_rates_conf())?;
    }
    Ok(path)
}

pub fn write_allowed_rates_conf(dry_run: bool) -> io::Result<PathBuf> {
    write_allowed_rates_conf_at(&require_config_home()?, dry_run)
}

/// Pushes native C3 sample rates into running PipeWire via `pw-metadata` (zero restart, zero audio drop).
pub fn apply_pw_allowed_rates_live() -> io::Result<()> {
    let _ = run_capture_timeout(
        "pw-metadata",
        &[
            "-n",
            "settings",
            "0",
            "clock.allowed-rates",
            ALLOWED_RATES_PW_VALUE,
        ],
        PW_CMD_TIMEOUT_SECS,
    )?;
    Ok(())
}

/// Writes persistent `50-fosi-c3-rates.conf` and applies it immediately via `pw-metadata`.
/// Returns `(config_path, applied_live)`.
pub fn tune_pw_allowed_rates(dry_run: bool) -> io::Result<(PathBuf, bool)> {
    let path = write_allowed_rates_conf(dry_run)?;
    if dry_run {
        return Ok((path, false));
    }
    let applied_live = apply_pw_allowed_rates_live().is_ok();
    Ok((path, applied_live))
}

/// Strips control chars and SPA-JSON/comment delimiters from profile titles to block injection.
fn sanitize_pw_title(title: &str) -> String {
    let mut out = String::new();
    for ch in title.chars() {
        if ch.is_control() || matches!(ch, '"' | '\\' | '{' | '}' | '[' | ']' | '#') {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= MAX_PW_TITLE_CHARS {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "Custom".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Generates a sample-rate-agile PipeWire `filter-chain` config using parameterized
/// `bq_lowshelf`, `bq_peaking`, and `bq_highshelf` nodes (never pre-baked `bq_raw`).
///
/// Validates finite preamp/filter coefficients, sanitizes `title`, and only emits
/// `target.object` when explicitly supplied (never hardcoding UAC 2.0).
pub fn render_pw_hybrid_peq_conf_for_target(
    profile: &ApoFullProfile,
    title: &str,
    target_object: Option<&str>,
) -> io::Result<String> {
    let raw_preamp = profile.preamp_db.unwrap_or(0.0);
    if !raw_preamp.is_finite() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("non-finite preamp value: {raw_preamp}"),
        ));
    }
    let preamp = raw_preamp.min(0.0);
    let safe_title = sanitize_pw_title(title);

    let target_line = match target_object {
        Some(obj) => {
            if !is_safe_pw_object_name(obj) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe PipeWire target.object name: {obj}"),
                ));
            }
            format!("\x20           target.object = \"{obj}\"\n")
        }
        None => String::new(),
    };

    let mut nodes = String::new();
    let mut names = Vec::new();

    if preamp < 0.0 {
        let _ = writeln!(
            nodes,
            "                    {{ type = builtin name = eq_preamp label = bq_highshelf control = {{ \"Freq\" = 0.0 \"Q\" = 1.0 \"Gain\" = {preamp:.2} }} }}"
        );
        names.push("eq_preamp".to_string());
    }
    for (i, f) in profile.filters.iter().enumerate() {
        if !f.freq_hz.is_finite()
            || !f.q.is_finite()
            || (f.kind.uses_gain() && !f.gain_db.is_finite())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("non-finite filter parameter at band {}", i + 1),
            ));
        }
        let name = format!("eq_band_{}", i + 1);
        if f.kind.uses_gain() {
            let _ = writeln!(
                nodes,
                "                    {{ type = builtin name = {name} label = {} control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} \"Gain\" = {:.2} }} }}",
                f.kind.pw_label(),
                f.freq_hz,
                f.q,
                f.gain_db
            );
        } else {
            // RBJ bq_highpass / bq_lowpass are 2nd-order filters (12 dB/oct; Butterworth at Q=0.71) without Gain.
            let _ = writeln!(
                nodes,
                "                    {{ type = builtin name = {name} label = {} control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} }} }}",
                f.kind.pw_label(),
                f.freq_hz,
                f.q
            );
        }
        names.push(name);
    }

    let mut links = String::new();
    for pair in names.windows(2) {
        let _ = writeln!(
            links,
            "                    {{ output = \"{}:Out\" input = \"{}:In\" }}",
            pair[0], pair[1]
        );
    }

    Ok(format!(
        "# Generated by fosi-c3 eq import --target pw-hybrid ({safe_title})\n\
         # Parameterized bq_* nodes recompute automatically across 44.1..384 kHz.\n\
         # Disable C3 hardware EQ (NO-DOUBLE-EQ-001) while this filter is active.\n\
         context.modules = [\n\
         \x20   {{ name = libpipewire-module-filter-chain\n\
         \x20     args = {{\n\
         \x20       node.description = \"Fosi C3 Hybrid PEQ ({safe_title})\"\n\
         \x20       media.name       = \"Fosi C3 Hybrid PEQ ({safe_title})\"\n\
         \x20       filter.graph = {{\n\
         \x20           nodes = [\n\
         {nodes}\
         \x20           ]\n\
         \x20           links = [\n\
         {links}\
         \x20           ]\n\
         \x20       }}\n\
         \x20       audio.channels = 2\n\
         \x20       audio.position = [ FL FR ]\n\
         \x20       capture.props = {{\n\
         \x20           node.name   = \"effect_input.fosi_c3_peq\"\n\
         \x20           media.class = Audio/Sink\n\
         \x20       }}\n\
         \x20       playback.props = {{\n\
         \x20           node.name    = \"effect_output.fosi_c3_peq\"\n\
         \x20           node.passive = true\n\
         {target_line}\
         \x20       }}\n\
         \x20     }}\n\
         \x20   }}\n\
         ]\n"
    ))
}

pub fn render_pw_hybrid_peq_conf(profile: &ApoFullProfile, title: &str) -> io::Result<String> {
    render_pw_hybrid_peq_conf_for_target(profile, title, None)
}

pub fn write_pw_hybrid_peq_conf_at_for_target(
    config_home: &Path,
    profile: &ApoFullProfile,
    title: &str,
    target_object: Option<&str>,
    dry_run: bool,
) -> io::Result<PathBuf> {
    let path = hybrid_peq_conf_path_at(config_home);
    let rendered = render_pw_hybrid_peq_conf_for_target(profile, title, target_object)?;
    if !dry_run {
        write_file_atomic_nofollow(&path, &rendered)?;
    }
    Ok(path)
}

pub fn write_pw_hybrid_peq_conf_at(
    config_home: &Path,
    profile: &ApoFullProfile,
    title: &str,
    dry_run: bool,
) -> io::Result<PathBuf> {
    write_pw_hybrid_peq_conf_at_for_target(config_home, profile, title, None, dry_run)
}

pub fn write_pw_hybrid_peq_conf(
    profile: &ApoFullProfile,
    title: &str,
    dry_run: bool,
) -> io::Result<PathBuf> {
    let target = discover_fosi_pw_sink().ok().flatten();
    write_pw_hybrid_peq_conf_at_for_target(
        &require_config_home()?,
        profile,
        title,
        target.as_deref(),
        dry_run,
    )
}

/// Removes `60-fosi-c3-peq.conf` without following symlinks (safe for dangling symlinks).
pub fn remove_pw_hybrid_peq_conf_at(
    config_home: &Path,
    dry_run: bool,
) -> io::Result<Option<PathBuf>> {
    let path = hybrid_peq_conf_path_at(config_home);
    if dry_run {
        return match fs::symlink_metadata(&path) {
            Ok(_) => Ok(Some(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(Some(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn remove_pw_hybrid_peq_conf(dry_run: bool) -> io::Result<Option<PathBuf>> {
    remove_pw_hybrid_peq_conf_at(&require_config_home()?, dry_run)
}

/// Removes `61-fosi-c3-comms.conf` without following symlinks (safe for dangling symlinks).
pub fn remove_pw_comms_clarity_conf_at(
    config_home: &Path,
    dry_run: bool,
) -> io::Result<Option<PathBuf>> {
    let path = comms_clarity_conf_path_at(config_home);
    if dry_run {
        return match fs::symlink_metadata(&path) {
            Ok(_) => Ok(Some(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(Some(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn remove_pw_comms_clarity_conf(dry_run: bool) -> io::Result<Option<PathBuf>> {
    remove_pw_comms_clarity_conf_at(&require_config_home()?, dry_run)
}

/// Mutual-exclusion inputs checked before activating Work / Call Comms Clarity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommsHygieneCheck {
    pub hw_eq_enabled: bool,
    pub hw_fps_eq_enabled: bool,
    pub pw_hybrid_peq_active: bool,
    pub pw_comms_clarity_active: bool,
    pub hw_ai_nr: bool,
    pub pw_rnnoise: bool,
    pub app_nr: bool,
    pub pw_aec: bool,
    pub app_aec: bool,
    pub game_mode: Option<GameMode>,
}

/// Evaluates all Work / Call double-processing & spatial-DSP conflicts:
/// `NO-DOUBLE-EQ`, `DOUBLE-NR`, `DOUBLE-AEC`, and Spatial 7.1 / StepSense OFF.
pub fn check_comms_hygiene_conflicts(check: &CommsHygieneCheck) -> Vec<String> {
    let mut warnings = Vec::new();
    let pw_eq = check.pw_hybrid_peq_active || check.pw_comms_clarity_active;
    let hw_eq = check.hw_eq_enabled || check.hw_fps_eq_enabled;
    if pw_eq && hw_eq {
        warnings.push(
            "NO-DOUBLE-EQ: disable C3 hardware EQ (8-band & 10-band FPS PEQ) while PipeWire filter-chain is active"
                .to_string(),
        );
    }
    if check.pw_hybrid_peq_active && check.pw_comms_clarity_active {
        warnings.push(
            "NO-DOUBLE-EQ: both 60-fosi-c3-peq.conf and 61-fosi-c3-comms.conf exist — keep only one active"
                .to_string(),
        );
    }
    for msg in check_nr_aec_conflicts(
        check.hw_ai_nr,
        check.pw_rnnoise,
        check.app_nr,
        check.pw_aec,
        check.app_aec,
    ) {
        warnings.push(msg.to_string());
    }
    if let Some(gm) = check.game_mode
        && gm != GameMode::Off
    {
        warnings.push(format!(
            "WORK-CALL-DSP: {} must be OFF in Work/Call Comms Clarity mode",
            gm.label()
        ));
    }
    warnings
}

/// Generates a Work / Call PipeWire `filter-chain` config (`61-fosi-c3-comms.conf`):
/// - Output sink (`bq_*` parameterized nodes; `bq_highpass`/`bq_lowpass` = 12 dB/oct RBJ biquad without `Gain`)
/// - Optional Stage 4 compressor module (ONLY when plugin is detected; graceful fallback comment otherwise)
/// - Optional mono microphone hygiene source (`audio.channels = 1`, `MONO`, HPF 80..100 Hz + optional notch).
pub fn render_pw_comms_clarity_conf_for_target(
    plan: &CommsCascadePlan,
    target_sink: Option<&str>,
    target_source: Option<&str>,
    mic_hygiene: Option<&MicHygieneSpec>,
) -> io::Result<String> {
    if !plan.preamp_db.is_finite() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("non-finite cascade preamp: {}", plan.preamp_db),
        ));
    }
    let preamp = plan.preamp_db.min(0.0);
    let safe_title = sanitize_pw_title(&plan.title);

    let sink_target_line = match target_sink {
        Some(obj) => {
            if !is_safe_pw_object_name(obj) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe PipeWire target sink name: {obj}"),
                ));
            }
            format!("\x20           target.object = \"{obj}\"\n")
        }
        None => String::new(),
    };

    let source_target_line = match target_source {
        Some(obj) => {
            if !is_safe_pw_object_name(obj) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe PipeWire target source name: {obj}"),
                ));
            }
            format!("\x20           target.object = \"{obj}\"\n")
        }
        None => String::new(),
    };

    let mut eq_nodes = String::new();
    let mut eq_names = Vec::new();
    if preamp < 0.0 {
        let _ = writeln!(
            eq_nodes,
            "                    {{ type = builtin name = eq_preamp label = bq_highshelf control = {{ \"Freq\" = 0.0 \"Q\" = 1.0 \"Gain\" = {preamp:.2} }} }}"
        );
        eq_names.push("eq_preamp".to_string());
    }
    for (i, f) in plan.filters.iter().enumerate() {
        validate_pw_filter(i + 1, f)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let name = format!("eq_band_{}", i + 1);
        if f.kind.uses_gain() {
            let _ = writeln!(
                eq_nodes,
                "                    {{ type = builtin name = {name} label = {} control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} \"Gain\" = {:.2} }} }}",
                f.kind.pw_label(),
                f.freq_hz,
                f.q,
                f.gain_db
            );
        } else {
            let _ = writeln!(
                eq_nodes,
                "                    {{ type = builtin name = {name} label = {} control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} }} }}",
                f.kind.pw_label(),
                f.freq_hz,
                f.q
            );
        }
        eq_names.push(name);
    }
    if eq_names.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Comms Clarity filter-chain requires at least one filter or preamp node",
        ));
    }
    let mut eq_links = String::new();
    for pair in eq_names.windows(2) {
        let _ = writeln!(
            eq_links,
            "                    {{ output = \"{}:Out\" input = \"{}:In\" }}",
            pair[0], pair[1]
        );
    }

    let has_comp = plan.compressor.is_some() && plan.compressor_plugin.is_some();
    let eq_target_line = if has_comp {
        "\x20           target.object = \"effect_input.fosi_c3_comms_comp\"\n".to_string()
    } else {
        sink_target_line.clone()
    };

    let comp_section = match (plan.compressor, plan.compressor_plugin) {
        (Some(cfg), Some(CompressorPlugin::LspLv2Stereo)) => {
            validate_comms_compressor(&cfg)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            let thresh_lin = 10.0_f64.powf(cfg.threshold_db / 20.0);
            let makeup_lin = 10.0_f64.powf(cfg.makeup_db / 20.0);
            format!(
                "    # Stage 4 optional compressor (lsp-plugins LV2 stereo; downstream of Comms Clarity EQ -> physical C3 sink)\n\
                 \x20   {{ name = libpipewire-module-filter-chain\n\
                 \x20     args = {{\n\
                 \x20       node.description = \"Fosi C3 Comms Compressor ({safe_title})\"\n\
                 \x20       media.name       = \"Fosi C3 Comms Compressor ({safe_title})\"\n\
                 \x20       filter.graph = {{\n\
                 \x20           nodes = [\n\
                 \x20               {{ type = lv2 name = comp plugin = \"http://lsp-plug.in/plugins/lv2/compressor_stereo\" control = {{ \"at\" = {:.1} \"rt\" = {:.1} \"cr\" = {:.2} \"al\" = {:.4} \"mk\" = {:.4} }} }}\n\
                 \x20           ]\n\
                 \x20       }}\n\
                 \x20       audio.channels = 2\n\
                 \x20       audio.position = [ FL FR ]\n\
                 \x20       capture.props = {{\n\
                 \x20           node.name        = \"effect_input.fosi_c3_comms_comp\"\n\
                 \x20           media.class      = Audio/Sink\n\
                 \x20           priority.session = 0\n\
                 \x20       }}\n\
                 \x20       playback.props = {{\n\
                 \x20           node.name    = \"effect_output.fosi_c3_comms_comp\"\n\
                 \x20           node.passive = true\n\
                 {sink_target_line}\
                 \x20       }}\n\
                 \x20     }}\n\
                 \x20   }}\n",
                cfg.attack_ms, cfg.release_ms, cfg.ratio, thresh_lin, makeup_lin
            )
        }
        (Some(cfg), Some(CompressorPlugin::SwhLadspaSc4)) => {
            validate_comms_compressor(&cfg)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            format!(
                "    # Stage 4 optional compressor (swh-plugins LADSPA sc4_1882; downstream of Comms Clarity EQ -> physical C3 sink)\n\
                 \x20   {{ name = libpipewire-module-filter-chain\n\
                 \x20     args = {{\n\
                 \x20       node.description = \"Fosi C3 Comms Compressor ({safe_title})\"\n\
                 \x20       media.name       = \"Fosi C3 Comms Compressor ({safe_title})\"\n\
                 \x20       filter.graph = {{\n\
                 \x20           nodes = [\n\
                 \x20               {{ type = ladspa name = comp plugin = sc4_1882 label = sc4 control = {{ \"RMS/peak\" = 0.0 \"Attack time (ms)\" = {:.1} \"Release time (ms)\" = {:.1} \"Threshold level (dB)\" = {:.1} \"Ratio (1:n)\" = {:.2} \"Knee radius (dB)\" = 2.0 \"Makeup gain (dB)\" = {:.1} }} }}\n\
                 \x20           ]\n\
                 \x20       }}\n\
                 \x20       audio.channels = 2\n\
                 \x20       audio.position = [ FL FR ]\n\
                 \x20       capture.props = {{\n\
                 \x20           node.name        = \"effect_input.fosi_c3_comms_comp\"\n\
                 \x20           media.class      = Audio/Sink\n\
                 \x20           priority.session = 0\n\
                 \x20       }}\n\
                 \x20       playback.props = {{\n\
                 \x20           node.name    = \"effect_output.fosi_c3_comms_comp\"\n\
                 \x20           node.passive = true\n\
                 {sink_target_line}\
                 \x20       }}\n\
                 \x20     }}\n\
                 \x20   }}\n",
                cfg.attack_ms, cfg.release_ms, cfg.threshold_db, cfg.ratio, cfg.makeup_db
            )
        }
        (Some(_), None) => {
            "    # Stage 4 compressor skipped: no lsp-plugins/swh-plugins detected on host (graceful fallback)\n"
                .to_string()
        }
        (None, _) => String::new(),
    };

    let mic_section = match mic_hygiene {
        Some(spec) => {
            validate_mic_hygiene(spec)
                .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
            let mut m_nodes = format!(
                "                    {{ type = builtin name = mic_hpf label = bq_highpass control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} }} }}\n",
                spec.hpf_hz, spec.hpf_q
            );
            let mut m_links = String::new();
            if let Some(notch_hz) = spec.notch_hz {
                let _ = writeln!(
                    m_nodes,
                    "                    {{ type = builtin name = mic_notch label = bq_peaking control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} \"Gain\" = {:.2} }} }}",
                    notch_hz, spec.notch_q, spec.notch_gain_db
                );
                m_links.push_str(
                    "                    { output = \"mic_hpf:Out\" input = \"mic_notch:In\" }\n",
                );
            }
            format!(
                "    # Mono microphone hygiene (prevents stereo dead-channel capture; bq_highpass = 12 dB/oct RBJ)\n\
                 \x20   {{ name = libpipewire-module-filter-chain\n\
                 \x20     args = {{\n\
                 \x20       node.description = \"Fosi C3 Mic Mono ({safe_title})\"\n\
                 \x20       media.name       = \"Fosi C3 Mic Mono ({safe_title})\"\n\
                 \x20       filter.graph = {{\n\
                 \x20           nodes = [\n\
                 {m_nodes}\
                 \x20           ]\n\
                 \x20           links = [\n\
                 {m_links}\
                 \x20           ]\n\
                 \x20       }}\n\
                 \x20       audio.channels = 1\n\
                 \x20       audio.position = [ MONO ]\n\
                 \x20       capture.props = {{\n\
                 \x20           node.name    = \"effect_input.fosi_c3_mic_mono\"\n\
                 \x20           node.passive = true\n\
                 {source_target_line}\
                 \x20       }}\n\
                 \x20       playback.props = {{\n\
                 \x20           node.name   = \"effect_output.fosi_c3_mic_mono\"\n\
                 \x20           media.class = Audio/Source\n\
                 \x20       }}\n\
                 \x20     }}\n\
                 \x20   }}\n"
            )
        }
        None => String::new(),
    };

    Ok(format!(
        "# Generated by fosi-c3 Comms Clarity ({safe_title})\n\
         # PipeWire bq_highpass / bq_lowpass = 2nd-order RBJ biquad (12 dB/octave; Q=0.71 Butterworth).\n\
         # Invariants: NO-DOUBLE-EQ (disable C3 HW EQ & FPS PEQ), NO-DOUBLE-NR (AI NR vs RNNoise/Teams),\n\
         #             NO-DOUBLE-AEC (PipeWire vs app AEC), Spatial 7.1 / StepSense OFF.\n\
         context.modules = [\n\
         \x20   {{ name = libpipewire-module-filter-chain\n\
         \x20     args = {{\n\
         \x20       node.description = \"Fosi C3 Comms Clarity ({safe_title})\"\n\
         \x20       media.name       = \"Fosi C3 Comms Clarity ({safe_title})\"\n\
         \x20       filter.graph = {{\n\
         \x20           nodes = [\n\
         {eq_nodes}\
         \x20           ]\n\
         \x20           links = [\n\
         {eq_links}\
         \x20           ]\n\
         \x20       }}\n\
         \x20       audio.channels = 2\n\
         \x20       audio.position = [ FL FR ]\n\
         \x20       capture.props = {{\n\
         \x20           node.name   = \"effect_input.fosi_c3_comms\"\n\
         \x20           media.class = Audio/Sink\n\
         \x20       }}\n\
         \x20       playback.props = {{\n\
         \x20           node.name    = \"effect_output.fosi_c3_comms\"\n\
         \x20           node.passive = true\n\
         {eq_target_line}\
         \x20       }}\n\
         \x20     }}\n\
         \x20   }}\n\
         {comp_section}\
         {mic_section}\
         ]\n"
    ))
}

pub fn write_pw_comms_clarity_conf_at_for_target(
    config_home: &Path,
    plan: &CommsCascadePlan,
    target_sink: Option<&str>,
    target_source: Option<&str>,
    mic_hygiene: Option<&MicHygieneSpec>,
    dry_run: bool,
) -> io::Result<PathBuf> {
    let path = comms_clarity_conf_path_at(config_home);
    let rendered =
        render_pw_comms_clarity_conf_for_target(plan, target_sink, target_source, mic_hygiene)?;
    if !dry_run {
        write_file_atomic_nofollow(&path, &rendered)?;
    }
    Ok(path)
}

/// Discovers the active Fosi Audio C3 PipeWire card name dynamically
/// (handles both UAC 1.0 `usb-XMOS_Fosi_Audio_C3-00` and UAC 2.0 `usb-Fosi_Fosi_Audio_C3-00`).
pub fn discover_fosi_pw_card() -> io::Result<Option<String>> {
    let cards = run_capture_timeout("pactl", &["list", "cards", "short"], PW_CMD_TIMEOUT_SECS)?;
    Ok(parse_fosi_pw_card_name(&cards))
}

/// Discovers the active physical Fosi Audio C3 hardware PipeWire sink object name dynamically
/// (handles both UAC 1.0 and UAC 2.0, excluding `effect_input.fosi_c3_peq`).
pub fn discover_fosi_pw_sink() -> io::Result<Option<String>> {
    let sinks = run_capture_timeout("pactl", &["list", "sinks", "short"], PW_CMD_TIMEOUT_SECS)?;
    Ok(parse_fosi_pw_sink_name(&sinks))
}

/// Discovers the physical Fosi Audio C3 PipeWire microphone source name dynamically
/// (excluding `effect_output.fosi_c3_mic_mono` and `.monitor` pseudo-sources).
pub fn discover_fosi_pw_source() -> io::Result<Option<String>> {
    let sources = run_capture_timeout("pactl", &["list", "sources", "short"], PW_CMD_TIMEOUT_SECS)?;
    Ok(parse_fosi_pw_source_name(&sources))
}

/// Builds and writes `61-fosi-c3-comms.conf` for a Comms Clarity Work/Call profile.
/// Uses graceful fallback when LADSPA/LV2 compressor plugins are absent on the host.
pub fn write_comms_clarity_conf_for_profile_at(
    config_home: &Path,
    headphone_query: Option<&str>,
    with_compressor: bool,
    mic_mono: bool,
    mic_hpf_hz: Option<u16>,
    dry_run: bool,
) -> io::Result<(PathBuf, Vec<String>)> {
    write_comms_clarity_conf_for_profile_with_autoeq_at(
        config_home,
        headphone_query,
        None,
        with_compressor,
        mic_mono,
        mic_hpf_hz,
        dry_run,
    )
}

/// Builds and writes `61-fosi-c3-comms.conf` for a Comms Clarity Work/Call profile,
/// optionally seeding Stage 1 with a pre-parsed offline AutoEQ/APO profile.
/// Uses graceful fallback when LADSPA/LV2 compressor plugins are absent on the host.
pub fn write_comms_clarity_conf_for_profile_with_autoeq_at(
    config_home: &Path,
    headphone_query: Option<&str>,
    stage1_autoeq: Option<ApoFullProfile>,
    with_compressor: bool,
    mic_mono: bool,
    mic_hpf_hz: Option<u16>,
    dry_run: bool,
) -> io::Result<(PathBuf, Vec<String>)> {
    let plugins = detect_audio_plugins();
    let req = CommsCascadeRequest {
        headphone_query: headphone_query.map(str::to_string),
        stage1_autoeq,
        enable_stage2_comms_clarity: true,
        compressor: with_compressor.then(CompressorConfig::default),
    };
    let plan = build_comms_clarity_cascade(&req, &plugins)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let mic_hygiene = mic_mono.then(|| {
        let mut spec = mmx_330_pro_mic_hygiene();
        if let Some(hz) = mic_hpf_hz {
            spec.hpf_hz = f64::from(hz);
        }
        spec
    });
    let target_sink = discover_fosi_pw_sink().ok().flatten();
    let target_source = mic_mono
        .then(|| discover_fosi_pw_source().ok().flatten())
        .flatten();
    let path = write_pw_comms_clarity_conf_at_for_target(
        config_home,
        &plan,
        target_sink.as_deref(),
        target_source.as_deref(),
        mic_hygiene.as_ref(),
        dry_run,
    )?;
    let mut warnings = plan.warnings;
    if hybrid_peq_conf_path_at(config_home).exists() {
        warnings.push(
            "WARN: NO-DOUBLE-EQ — 60-fosi-c3-peq.conf is also present; disable it while using Comms Clarity"
                .to_string(),
        );
    }
    Ok((path, warnings))
}

/// Switches C3 PipeWire card to Analog Stereo Duplex so the UAC 1.0 microphone appears.
pub fn enable_fosi_duplex_profile() -> io::Result<()> {
    let card = discover_fosi_pw_card()?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Fosi Audio C3 PipeWire card not found in `pactl list cards short`",
        )
    })?;
    let _ = run_capture_timeout(
        "pactl",
        &["set-card-profile", &card, FOSI_DUPLEX_PROFILE],
        PW_CMD_TIMEOUT_SECS,
    )?;
    Ok(())
}

/// Two-phase fail-closed mute guard (`NO-HDMI-BLAST-001`):
/// - Before `mark_switch_dispatched()`: `Drop` restores all already-muted sinks (Option A).
/// - After `mark_switch_dispatched()`: `Drop` leaves fallback sinks MUTED (Option B)
///   and logs exact recovery commands unless `restore_all()` was explicitly called
///   after verifying C3 re-enumeration and PipeWire default sink restoration.
pub struct FallbackMuteGuard<
    F: FnMut(u32, bool) -> io::Result<()> = fn(u32, bool) -> io::Result<()>,
> {
    muted_ids: Vec<u32>,
    switch_dispatched: bool,
    restored: bool,
    mute_fn: F,
}

impl<F: FnMut(u32, bool) -> io::Result<()>> FallbackMuteGuard<F> {
    pub fn new(mute_fn: F) -> Self {
        Self {
            muted_ids: Vec::new(),
            switch_dispatched: false,
            restored: false,
            mute_fn,
        }
    }

    pub fn mute_all(&mut self, ids: &[u32]) -> io::Result<()> {
        for &id in ids {
            (self.mute_fn)(id, true)?;
            self.muted_ids.push(id);
        }
        Ok(())
    }

    pub fn mark_switch_dispatched(&mut self) {
        self.switch_dispatched = true;
    }

    pub fn muted_ids(&self) -> &[u32] {
        &self.muted_ids
    }

    /// Attempts to unmute every guarded sink and returns any `(id, io::Error)` failures
    /// instead of swallowing them.
    pub fn restore_all(mut self) -> Vec<(u32, io::Error)> {
        self.restored = true;
        let mut failed = Vec::new();
        for &id in &self.muted_ids {
            if let Err(e) = (self.mute_fn)(id, false) {
                failed.push((id, e));
            }
        }
        failed
    }
}

impl<F: FnMut(u32, bool) -> io::Result<()>> Drop for FallbackMuteGuard<F> {
    fn drop(&mut self) {
        if self.restored || self.muted_ids.is_empty() {
            return;
        }
        if self.switch_dispatched {
            let cmds = format_unmute_hint(&self.muted_ids);
            eprintln!(
                "NO-HDMI-BLAST-001: leaving fallback sink(s) {:?} MUTED for acoustic safety; restore with: {cmds}",
                self.muted_ids
            );
        } else {
            for &id in &self.muted_ids {
                if let Err(e) = (self.mute_fn)(id, false) {
                    eprintln!(
                        "NO-HDMI-BLAST-001: Phase 1 rollback unmute failed for sink {id}: {e}"
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct UacSwitchPreview {
    pub current_uac1: bool,
    pub target_uac1: bool,
    pub pw_card_name: Option<String>,
    pub sinks_to_mute: Vec<(u32, String, Option<f64>)>,
}

#[derive(Debug, Clone)]
pub struct SwitchUacOutcome {
    pub status: DeviceStatus,
    pub switched: bool,
    pub fallbacks_left_muted: Vec<u32>,
    pub message: String,
}

fn format_muted_suffix(left: &[u32], sep: &str) -> String {
    if left.is_empty() {
        String::new()
    } else {
        format!(
            "{sep}fallback sink(s) {left:?} left MUTED; restore: {}",
            format_unmute_hint(left)
        )
    }
}

trait SwitchDeps<T: Transport> {
    fn open_client(&mut self, hidraw_root: &Path) -> Result<C3Client<T>, HidError>;
    fn probe_pw(&mut self) -> io::Result<PipeWireSnapshot>;
    fn set_default(&mut self, id: u32) -> io::Result<()>;
    fn enable_duplex(&mut self) -> io::Result<()>;
    fn write_stamp(&mut self, lock_dir: &Path, op: &str) -> io::Result<()>;
    fn sleep(&mut self, d: Duration);
    fn now(&mut self) -> Instant;
}

#[derive(Default)]
struct RealSwitchDeps<'a> {
    override_dev: Option<&'a Path>,
}

impl SwitchDeps<LinuxHidTransport> for RealSwitchDeps<'_> {
    fn open_client(&mut self, hidraw_root: &Path) -> Result<C3Client<LinuxHidTransport>, HidError> {
        let devs = discover_devices_at(hidraw_root);
        let chosen = select_single_device(&devs, self.override_dev)?;
        Ok(C3Client::new(LinuxHidTransport::open(chosen)?))
    }

    fn probe_pw(&mut self) -> io::Result<PipeWireSnapshot> {
        probe_pipewire_checked()
    }

    fn set_default(&mut self, id: u32) -> io::Result<()> {
        set_pw_default(id)
    }

    fn enable_duplex(&mut self) -> io::Result<()> {
        enable_fosi_duplex_profile()
    }

    fn write_stamp(&mut self, lock_dir: &Path, op: &str) -> io::Result<()> {
        write_stamp_atomic(lock_dir, op)
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn now(&mut self) -> Instant {
        Instant::now()
    }
}

pub fn preview_uac_switch_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    target_uac1: bool,
) -> Result<UacSwitchPreview, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let devs = discover_devices_at(hidraw_root);
    let chosen = select_single_device(&devs, None)?;
    let mut client = C3Client::new(LinuxHidTransport::open(chosen)?);
    let current_uac1 = client.current_uac_mode()?.is_uac1();
    drop(client);
    let pw = probe_pipewire_checked()?;
    let mute_ids = non_fosi_unmuted_sink_ids(&pw.sinks);
    let sinks_to_mute = pw
        .sinks
        .into_iter()
        .filter(|s| mute_ids.contains(&s.id))
        .map(|s| (s.id, s.name, s.volume_linear))
        .collect();
    let pw_card_name = discover_fosi_pw_card().ok().flatten();
    Ok(UacSwitchPreview {
        current_uac1,
        target_uac1,
        pw_card_name,
        sinks_to_mute,
    })
}

fn poll_reenumerated_client_with<T: Transport, D: SwitchDeps<T>>(
    hidraw_root: &Path,
    target_uac1: bool,
    deps: &mut D,
) -> Result<C3Client<T>, HidError> {
    let deadline = deps.now() + UAC_REENUM_MAX_WAIT;
    let mut delay_ms = 50_u64;
    loop {
        match deps.open_client(hidraw_root) {
            Ok(mut client) => {
                if let Ok(mode) = client.current_uac_mode()
                    && mode.is_uac1() == target_uac1
                {
                    return Ok(client);
                }
            }
            Err(HidError::NoPermission(_)) => {}
            Err(HidError::Io(e))
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT | libc::EACCES | libc::EPERM | libc::ENODEV)
                ) => {}
            Err(_) => {}
        }
        if deps.now() >= deadline {
            return Err(HidError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "C3 did not re-enumerate in UAC {} within {}s",
                    if target_uac1 { "1.0" } else { "2.0" },
                    UAC_REENUM_MAX_WAIT.as_secs()
                ),
            )));
        }
        deps.sleep(Duration::from_millis(delay_ms));
        delay_ms = (delay_ms + 50).min(250);
    }
}

fn verify_sinks_muted(pw: &PipeWireSnapshot, expected_ids: &[u32]) -> io::Result<()> {
    let unverified: Vec<u32> = expected_ids
        .iter()
        .copied()
        .filter(|id| !pw.sinks.iter().any(|s| s.id == *id && s.muted))
        .collect();
    if !unverified.is_empty() {
        return Err(io::Error::other(format!(
            "NO-HDMI-BLAST-001: mute readback verification failed for sink(s) {unverified:?}; aborting switch"
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_guarded_reenum_switch<T, D, M, S, V>(
    hidraw_root: &Path,
    mut client: C3Client<T>,
    op_label: &'static str,
    mode_desc: &str,
    poll_target_uac1: bool,
    need_duplex: bool,
    deps: &mut D,
    mute_fn: M,
    send_cmd: S,
    verify_post: V,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
    S: FnOnce(&mut C3Client<T>) -> Result<UacSwitchAck, HidError>,
    V: FnOnce(&mut C3Client<T>) -> Result<(), HidError>,
{
    // Fail-closed if PipeWire cannot be enumerated — never switch unguarded.
    let pw_before = deps.probe_pw()?;
    let to_mute = non_fosi_unmuted_sink_ids(&pw_before.sinks);
    let mut guard = FallbackMuteGuard::new(mute_fn);
    guard.mute_all(&to_mute)?;

    // NO-HDMI-BLAST-001: verify muted==true readback BEFORE dispatching the switch.
    // On failure, guard is still Phase 1 so Drop restores already-muted sinks.
    if !to_mute.is_empty() {
        let pw_muted = deps.probe_pw()?;
        verify_sinks_muted(&pw_muted, &to_mute)?;
    }

    // Phase 2: mark dispatched immediately before sending the re-enumerating command.
    guard.mark_switch_dispatched();
    let send_res = send_cmd(&mut client);
    // Close /dev/hidraw* immediately while keeping RuntimeLock held.
    drop(client);
    if let Err(e) = send_res {
        return Err(HidError::GuardedSwitchFailed {
            op: op_label,
            fallbacks_left_muted: guard.muted_ids().to_vec(),
            source: Box::new(e),
        });
    }

    let mut new_client = match poll_reenumerated_client_with(hidraw_root, poll_target_uac1, deps) {
        Ok(c) => c,
        Err(e) => {
            return Err(HidError::GuardedSwitchFailed {
                op: op_label,
                fallbacks_left_muted: guard.muted_ids().to_vec(),
                source: Box::new(e),
            });
        }
    };
    if let Err(e) = verify_post(&mut new_client) {
        return Err(HidError::GuardedSwitchFailed {
            op: op_label,
            fallbacks_left_muted: guard.muted_ids().to_vec(),
            source: Box::new(e),
        });
    }
    let status = match new_client.status() {
        Ok(s) => s,
        Err(e) => {
            return Err(HidError::GuardedSwitchFailed {
                op: op_label,
                fallbacks_left_muted: guard.muted_ids().to_vec(),
                source: Box::new(e),
            });
        }
    };
    drop(new_client);

    // Wait up to 4 s for PipeWire/WirePlumber UCM to expose Fosi sink (+ card/source on UAC 1.0).
    let pw_deadline = deps.now() + PW_SETTLE_MAX_WAIT;
    let mut duplex_done = !need_duplex;
    let mut fosi_is_default = false;
    loop {
        if let Ok(pw_now) = deps.probe_pw() {
            if !duplex_done && (pw_now.fosi_source_id.is_some() || deps.enable_duplex().is_ok()) {
                duplex_done = true;
            }
            if let Some(sink_id) = pw_now.fosi_sink_id {
                let _ = deps.set_default(sink_id);
            }
            if need_duplex && let Some(src_id) = pw_now.fosi_source_id {
                let _ = deps.set_default(src_id);
            }
            if let Ok(pw_chk) = deps.probe_pw()
                && pw_chk.default_sink_is_fosi
                && (!need_duplex || pw_chk.fosi_source_id.is_some() || duplex_done)
            {
                fosi_is_default = true;
                break;
            }
        } else if !duplex_done && deps.enable_duplex().is_ok() {
            duplex_done = true;
        }
        if deps.now() >= pw_deadline {
            break;
        }
        deps.sleep(PW_POLL_INTERVAL);
    }

    if !fosi_is_default {
        let left = guard.muted_ids().to_vec();
        return Ok(SwitchUacOutcome {
            status,
            switched: true,
            fallbacks_left_muted: left.clone(),
            message: format!(
                "{mode_desc}, but C3 not yet PW default{}",
                format_muted_suffix(&left, " — ")
            ),
        });
    }

    deps.sleep(PW_STREAM_SETTLE);
    // NO-HDMI-BLAST-001: re-verify default_sink_is_fosi AFTER PW_STREAM_SETTLE before unmuting.
    let still_default = deps.probe_pw().is_ok_and(|pw| pw.default_sink_is_fosi);
    if !still_default {
        let left = guard.muted_ids().to_vec();
        return Ok(SwitchUacOutcome {
            status,
            switched: true,
            fallbacks_left_muted: left.clone(),
            message: format!(
                "{mode_desc}, but C3 lost PW default during settle{}",
                format_muted_suffix(&left, " — ")
            ),
        });
    }

    let failed = guard.restore_all();
    if failed.is_empty() {
        Ok(SwitchUacOutcome {
            status,
            switched: true,
            fallbacks_left_muted: Vec::new(),
            message: format!("{mode_desc} (fallbacks restored)"),
        })
    } else {
        let failed_ids: Vec<u32> = failed.iter().map(|(id, _)| *id).collect();
        for (id, err) in &failed {
            eprintln!("NO-HDMI-BLAST-001: failed to restore sink {id}: {err}");
        }
        Ok(SwitchUacOutcome {
            status,
            switched: true,
            fallbacks_left_muted: failed_ids.clone(),
            message: format!(
                "{mode_desc}, but failed to restore fallback sink(s){}",
                format_muted_suffix(&failed_ids, " — ")
            ),
        })
    }
}

fn switch_uac_mode_locked_with<T, D, M>(
    hidraw_root: &Path,
    target_uac1: bool,
    allow_untested_fw: bool,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    let mut client = deps.open_client(hidraw_root)?;

    // Verify write certification and no-op status BEFORE muting any PipeWire sink.
    client.ensure_write_allowed(allow_untested_fw)?;
    if client.current_uac_mode()?.is_uac1() == target_uac1 {
        let mut msg = format!("Already in UAC {}", if target_uac1 { "1.0" } else { "2.0" });
        if target_uac1
            && let Ok(pw) = deps.probe_pw()
            && pw.fosi_source_id.is_none()
            && deps.enable_duplex().is_ok()
        {
            msg.push_str(" (enabled duplex mic profile)");
        }
        let status = client.status()?;
        return Ok(SwitchUacOutcome {
            status,
            switched: false,
            fallbacks_left_muted: Vec::new(),
            message: msg,
        });
    }

    let mode_desc = format!(
        "Switched to UAC {}",
        if target_uac1 { "1.0" } else { "2.0" }
    );
    run_guarded_reenum_switch(
        hidraw_root,
        client,
        "SetUacMode(155)",
        &mode_desc,
        target_uac1,
        target_uac1,
        deps,
        mute_fn,
        |c| c.send_uac_mode_once(target_uac1, allow_untested_fw),
        |_| Ok(()),
    )
}

/// Safe `NO-HDMI-BLAST-001` UAC mode switch under caller-held `RuntimeLock` (prevents self-deadlock).
pub fn switch_uac_mode_locked_at(
    _lock: &RuntimeLock,
    hidraw_root: &Path,
    target_uac1: bool,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let mut deps = RealSwitchDeps::default();
    switch_uac_mode_locked_with(
        hidraw_root,
        target_uac1,
        allow_untested_fw,
        &mut deps,
        set_pw_sink_mute,
    )
}

/// Public safe UAC mode switch acquiring `RuntimeLock` once (`NO-HDMI-BLAST-001`).
pub fn switch_uac_mode_safe_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    target_uac1: bool,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let outcome = switch_uac_mode_locked_at(&lock, hidraw_root, target_uac1, allow_untested_fw)?;
    if outcome.switched {
        let _ = write_stamp_atomic(lock_dir, "uac");
    }
    Ok(outcome)
}

fn set_game_mode_locked_with<T, D, M>(
    lock_dir: &Path,
    hidraw_root: &Path,
    target: GameMode,
    allow_untested_fw: bool,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    let mut client = deps.open_client(hidraw_root)?;
    client.ensure_write_allowed(allow_untested_fw)?;
    let initial_uac1 = client.current_uac_mode()?.is_uac1();
    if target.reenumerates_usb() && !initial_uac1 {
        return Err(HidError::UnsupportedInUac2("Spatial 7.1"));
    }
    let cur = client.game_mode()?;
    if cur == target {
        let status = client.status()?;
        return Ok(SwitchUacOutcome {
            status,
            switched: false,
            fallbacks_left_muted: Vec::new(),
            message: format!("Game mode already {}", target.label()),
        });
    }

    if !cur.reenumerates_usb() && !target.reenumerates_usb() {
        client.set_game_mode(target, allow_untested_fw)?;
        let status = client.status()?;
        let _ = deps.write_stamp(lock_dir, "game");
        return Ok(SwitchUacOutcome {
            status,
            switched: true,
            fallbacks_left_muted: Vec::new(),
            message: format!("Game mode: {}", target.label()),
        });
    }

    let mode_desc = if target == GameMode::Spatial71 {
        "Spatial 7.1: ON".to_string()
    } else {
        format!("Spatial 7.1: OFF (Game mode: {})", target.label())
    };
    let outcome = run_guarded_reenum_switch(
        hidraw_root,
        client,
        "SetGameMode(164)",
        &mode_desc,
        initial_uac1,
        initial_uac1,
        deps,
        mute_fn,
        |c| c.send_game_mode_once(target, allow_untested_fw),
        |c| {
            let actual = c.game_mode()?;
            if actual != target {
                return Err(HidError::Io(io::Error::other(format!(
                    "game mode readback mismatch: expected {}, got {}",
                    target.label(),
                    actual.label()
                ))));
            }
            Ok(())
        },
    )?;
    let _ = deps.write_stamp(lock_dir, "game");
    Ok(outcome)
}

/// Safe game-mode transition under caller-held `RuntimeLock`.
/// Automatically uses the two-phase `NO-HDMI-BLAST-001` mute guard when entering OR leaving `Spatial71`.
pub fn set_game_mode_locked_at(
    _lock: &RuntimeLock,
    lock_dir: &Path,
    hidraw_root: &Path,
    target: GameMode,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let mut deps = RealSwitchDeps::default();
    set_game_mode_locked_with(
        lock_dir,
        hidraw_root,
        target,
        allow_untested_fw,
        &mut deps,
        set_pw_sink_mute,
    )
}

/// Public safe game-mode transition acquiring `RuntimeLock` once (`NO-HDMI-BLAST-001`).
pub fn set_game_mode_safe_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    target: GameMode,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    set_game_mode_locked_at(&lock, lock_dir, hidraw_root, target, allow_untested_fw)
}

/// Atomic toggle (`cur == requested -> Off`, else `requested`) under a single `RuntimeLock`.
/// Guards both entering AND leaving `Spatial71` against `NO-HDMI-BLAST-001`.
pub fn toggle_game_mode_safe_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    requested: GameMode,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let mut deps = RealSwitchDeps::default();
    let mut client = deps.open_client(hidraw_root)?;
    let cur = client.game_mode()?;
    drop(client);
    let target = if cur == requested {
        GameMode::Off
    } else {
        requested
    };
    set_game_mode_locked_at(&lock, lock_dir, hidraw_root, target, allow_untested_fw)
}

/// Safe `Spatial 7.1` toggle (`NO-HDMI-BLAST-001`), delegating to [`set_game_mode_safe_at`].
pub fn set_spatial71_mode_safe_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    enable: bool,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let target = if enable {
        GameMode::Spatial71
    } else {
        GameMode::Off
    };
    set_game_mode_safe_at(lock_dir, hidraw_root, target, allow_untested_fw)
}

/// Clean non-clipping Voice/Teams PEQ preset (written into `Custom 1` with `-4 dB` preamp).
pub fn voice_calls_eq_bands() -> [EqBand; 8] {
    [
        EqBand {
            index: 0,
            filter_type: FilterType::Peak,
            freq_hz: 120.0,
            q: 0.9,
            bandwidth: 1.0,
            gain_db: -3.0,
        },
        EqBand {
            index: 1,
            filter_type: FilterType::Peak,
            freq_hz: 2500.0,
            q: 1.4,
            bandwidth: 1.0,
            gain_db: 2.5,
        },
        EqBand {
            index: 2,
            filter_type: FilterType::Peak,
            freq_hz: 4000.0,
            q: 1.6,
            bandwidth: 1.0,
            gain_db: 1.5,
        },
        EqBand::unused(3),
        EqBand::unused(4),
        EqBand::unused(5),
        EqBand::unused(6),
        EqBand::unused(7),
    ]
}

fn wrap_post_switch_err(op: &'static str, fallbacks_left_muted: &[u32], err: HidError) -> HidError {
    if fallbacks_left_muted.is_empty() {
        err
    } else {
        HidError::GuardedSwitchFailed {
            op,
            fallbacks_left_muted: fallbacks_left_muted.to_vec(),
            source: Box::new(err),
        }
    }
}

/// Optional hardware features applied when entering Work / Call Mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkModeOptions {
    pub monitor: Option<bool>,
    pub drc_level: Option<u8>,
}

/// Returns `true` only if `Custom 1` is empty or still named with a default / Work Mode label,
/// preventing `apply_work_call_mode` from silently overwriting user-tuned presets (`D2`).
pub fn should_overwrite_work_eq_slot(existing_name: &str) -> bool {
    matches!(
        existing_name.trim().to_ascii_lowercase().as_str(),
        "" | "voice calls" | "custom 1" | "user 1"
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_work_call_mode_with<T, D, M>(
    lock_dir: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
    has_hybrid_peq: bool,
    opts: WorkModeOptions,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    // Check write certification and writable custom EQ slot BEFORE switching UAC mode.
    let mut pre = deps.open_client(hidraw_root)?;
    let fw = pre.ensure_write_allowed(allow_untested_fw)?;
    let pre_count = pre.eq_count()?;
    drop(pre);
    if pre_count.custom_count() == 0 {
        return Err(HidError::NoCustomEqSlot);
    }

    let mut outcome =
        switch_uac_mode_locked_with(hidraw_root, true, allow_untested_fw, deps, mute_fn)?;
    if outcome.switched {
        let _ = deps.write_stamp(lock_dir, "uac");
    }

    let left = outcome.fallbacks_left_muted.clone();
    let mut notes: Vec<String> = Vec::new();
    let res = (|| -> Result<DeviceStatus, HidError> {
        let mut client = deps.open_client(hidraw_root)?;
        let count = client.eq_count()?;
        if count.custom_count() == 0 {
            return Err(HidError::NoCustomEqSlot);
        }
        let slot = count.predefined;
        client.set_gain(GainMode::Low, allow_untested_fw)?;
        client.set_game_mode(GameMode::Off, allow_untested_fw)?;

        if has_hybrid_peq {
            // D1: NO-DOUBLE-EQ — actively disable HW EQ and skip writing Custom 1.
            client.set_eq_enabled(false, allow_untested_fw)?;
            notes.push("Hybrid PEQ active — HW EQ disabled".into());
        } else {
            let meta = client.eq_preset_meta(Some(slot), count.predefined)?;
            if should_overwrite_work_eq_slot(&meta.name) {
                let bands = voice_calls_eq_bands();
                client.write_custom_eq(
                    slot,
                    "Voice Calls",
                    VOICE_CALLS_PREAMP_DB,
                    &bands,
                    false,
                    allow_untested_fw,
                )?;
                client.set_eq_preset(slot, false, allow_untested_fw)?;
                client.set_eq_enabled(true, allow_untested_fw)?;
                notes.push("Custom 1 Voice EQ -4 dB".into());
            } else {
                // D2: preserve user-owned Custom 1 — skip write, preset select, and EQ enable.
                let label = meta.display_name();
                notes.push(format!("Custom 1 '{label}' preserved (EQ unchanged)"));
            }
        }

        // D1: clear 10-band FPS PEQ if active when --drc is not rewriting cmd 181.
        if fw.supports_fps_bank_v15()
            && opts.drc_level.is_none()
            && let Ok(mod_en) = client.fps_module_enable()
            && mod_en.eq
        {
            let next = FpsModuleEnable {
                eq: false,
                ..mod_en
            };
            if let Err(e) = client.set_fps_module_enable(next, allow_untested_fw) {
                notes.push(format!("WARN: failed to clear FPS PEQ: {e}"));
            }
        }

        // Best-effort safety reset: never join a work call stuck on Cartoon/Monster voice.
        if fw.supports_fps_bank_v15()
            && let Ok(vm) = client.ns_voice_mode()
            && vm != VoiceMode::Original
        {
            match client.set_ns_voice_mode(VoiceMode::Original, allow_untested_fw) {
                Ok(_) => notes.push(format!("Voice reset {} -> original", vm.label())),
                Err(e) => notes.push(format!("WARN: voice reset failed: {e}")),
            }
        }

        if let Some(on) = opts.monitor {
            let applied = client.set_listen_switch(on, allow_untested_fw)?;
            notes.push(format!("Monitor {}", if applied { "ON" } else { "OFF" }));
        }

        // D3: explicit --drc in Work Mode sets { drc: true, fps: false, eq: false }.
        if let Some(lvl) = opts.drc_level {
            let applied_lvl = client.set_fps_drc_mode(lvl, allow_untested_fw)?;
            client.set_fps_module_enable(
                FpsModuleEnable {
                    drc: true,
                    fps: false,
                    eq: false,
                },
                allow_untested_fw,
            )?;
            notes.push(format!("Blast DRC lvl {applied_lvl} (exp.)"));
        }

        client.status()
    })();
    outcome.status = res.map_err(|e| wrap_post_switch_err("Work / Call Mode", &left, e))?;
    let _ = deps.write_stamp(lock_dir, "mode-work");
    let detail = if notes.is_empty() {
        String::new()
    } else {
        format!(", {}", notes.join(", "))
    };
    outcome.message = format!(
        "Work / Call Mode active (UAC 1.0, Low Gain{detail}){}",
        format_muted_suffix(&outcome.fallbacks_left_muted, " | ")
    );
    Ok(outcome)
}

/// 1-click **Work / Call Mode** with optional sidetone monitor & Blast Suppression DRC.
pub fn apply_work_call_mode_opts_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
    opts: WorkModeOptions,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let has_hybrid_peq = resolve_config_home().is_some_and(|d| has_active_pw_eq_conf_at(&d));
    let mut deps = RealSwitchDeps::default();
    apply_work_call_mode_with(
        lock_dir,
        hidraw_root,
        allow_untested_fw,
        has_hybrid_peq,
        opts,
        &mut deps,
        set_pw_sink_mute,
    )
}

/// 1-click **Work / Call Mode** (single `RuntimeLock`):
/// verifies custom EQ slot first, switches safely to UAC 1.0, sets Low Gain, turns off
/// StepSense/7.1, writes & selects Custom 1 Voice EQ (unless Hybrid PEQ or user preset).
pub fn apply_work_call_mode_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    apply_work_call_mode_opts_at(
        lock_dir,
        hidraw_root,
        allow_untested_fw,
        WorkModeOptions::default(),
    )
}

fn format_comms_clarity_suffix(
    autoeq_note: Option<&str>,
    conf_path: &Path,
    warns: &[String],
) -> String {
    let mut notes = Vec::with_capacity(2 + warns.len());
    if let Some(ae) = autoeq_note {
        notes.push(ae.to_string());
    }
    notes.push(format!("wrote {}", conf_path.display()));
    notes.extend(warns.iter().cloned());
    format!(" | {}", notes.join("; "))
}

fn ensure_work_snapshot_saved<T, D>(
    state_home: &Path,
    hidraw_root: &Path,
    has_hybrid_peq: bool,
    deps: &mut D,
) -> Result<(), HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
{
    // Preserve an existing pre-Work/Call snapshot so repeated Work/Call invocations never clobber it.
    if load_work_snapshot_at(state_home)
        .map_err(HidError::Io)?
        .is_none()
    {
        let mut pre = deps.open_client(hidraw_root)?;
        let status = pre.status()?;
        drop(pre);
        let snap = capture_work_snapshot(&status, has_hybrid_peq);
        save_work_snapshot_at(state_home, &snap).map_err(HidError::Io)?;
    }
    Ok(())
}

/// Saves a pre-Work/Call snapshot into `state_home` before applying Work / Call Mode.
/// Never overwrites `Custom 1` during subsequent `restore_work_snapshot_at`.
pub fn apply_work_call_mode_with_snapshot_at(
    lock_dir: &Path,
    state_home: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
    opts: WorkModeOptions,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let has_hybrid_peq = resolve_config_home().is_some_and(|d| has_active_pw_eq_conf_at(&d));
    let mut deps = RealSwitchDeps::default();
    ensure_work_snapshot_saved(state_home, hidraw_root, has_hybrid_peq, &mut deps)?;
    apply_work_call_mode_with(
        lock_dir,
        hidraw_root,
        allow_untested_fw,
        has_hybrid_peq,
        opts,
        &mut deps,
        set_pw_sink_mute,
    )
}

/// Options for unified **Work / Call + Comms Clarity** activation (CLI, GUI, Tray SSOT).
#[derive(Debug, Default)]
pub struct CommsClarityApplyOpts<'a> {
    /// When `Some`, preserves an existing snapshot or captures a pre-Work/Call snapshot here.
    pub snapshot_state_home: Option<&'a Path>,
    /// Optional explicit `/dev/hidrawN` device override (used by CLI `--device`).
    pub override_dev: Option<&'a Path>,
    pub allow_untested_fw: bool,
    pub work_opts: WorkModeOptions,
    pub stage1_autoeq: Option<ApoFullProfile>,
    pub autoeq_path: Option<&'a Path>,
}

fn apply_work_call_comms_clarity_with<T, D, M>(
    lock_dir: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    params: CommsClarityApplyOpts<'_>,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    let had_hybrid_peq = has_active_pw_eq_conf_at(config_home);
    if let Some(state_home) = params.snapshot_state_home {
        ensure_work_snapshot_saved(state_home, hidraw_root, had_hybrid_peq, deps)?;
    }
    // Pass `has_hybrid_peq = true` so `apply_work_call_mode_with` disables HW EQ in-place
    // (NO-DOUBLE-EQ) without overwriting Custom 1 or reporting false "Custom 1 Voice EQ".
    let mut outcome = apply_work_call_mode_with(
        lock_dir,
        hidraw_root,
        params.allow_untested_fw,
        true,
        params.work_opts,
        deps,
        mute_fn,
    )?;
    let autoeq_note = match (params.autoeq_path, params.stage1_autoeq.as_ref()) {
        (Some(p), Some(prof)) => Some(format!(
            "autoeq {} ({} filters)",
            p.display(),
            prof.filters.len()
        )),
        _ => None,
    };
    let defaults = mmx_330_pro_work_profile();
    let (conf_path, warns) = write_comms_clarity_conf_for_profile_with_autoeq_at(
        config_home,
        None,
        params.stage1_autoeq,
        defaults.comms_compressor,
        defaults.mic_mono,
        defaults.mic_hpf_hz,
        false,
    )
    .map_err(HidError::Io)?;
    outcome.message.push_str(&format_comms_clarity_suffix(
        autoeq_note.as_deref(),
        &conf_path,
        &warns,
    ));
    Ok(outcome)
}

/// Unified **Work / Call + Comms Clarity** entry point (single `RuntimeLock`):
/// optionally saves a pre-Work/Call snapshot, switches safely to UAC 1.0 + Low Gain, disables HW EQ
/// (`NO-DOUBLE-EQ` without overwriting `Custom 1`), and writes `61-fosi-c3-comms.conf` with optional
/// offline Stage 1 AutoEQ.
pub fn apply_work_call_comms_clarity_opts_at(
    lock_dir: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    params: CommsClarityApplyOpts<'_>,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let mut deps = RealSwitchDeps {
        override_dev: params.override_dev,
    };
    apply_work_call_comms_clarity_with(
        lock_dir,
        config_home,
        hidraw_root,
        params,
        &mut deps,
        set_pw_sink_mute,
    )
}

/// Saves a pre-Work/Call snapshot, switches safely to UAC 1.0 + Low Gain, disables HW EQ
/// (`NO-DOUBLE-EQ`), and writes `61-fosi-c3-comms.conf` (MMX 330 PRO defaults: HPF 95 Hz + mono).
pub fn apply_work_call_comms_clarity_at(
    lock_dir: &Path,
    state_home: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
    opts: WorkModeOptions,
) -> Result<SwitchUacOutcome, HidError> {
    apply_work_call_comms_clarity_opts_at(
        lock_dir,
        config_home,
        hidraw_root,
        CommsClarityApplyOpts {
            snapshot_state_home: Some(state_home),
            override_dev: None,
            allow_untested_fw,
            work_opts: opts,
            stage1_autoeq: None,
            autoeq_path: None,
        },
    )
}

fn restore_work_snapshot_with<T, D, M>(
    lock_dir: &Path,
    hidraw_root: &Path,
    snap: &WorkCallSnapshot,
    allow_untested_fw: bool,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    let mut outcome = switch_uac_mode_locked_with(
        hidraw_root,
        snap.uac_is_uac1,
        allow_untested_fw,
        deps,
        mute_fn,
    )?;
    if outcome.switched {
        let _ = deps.write_stamp(lock_dir, "uac");
    }
    let left = outcome.fallbacks_left_muted.clone();
    let mut notes: Vec<String> = Vec::new();
    let res = (|| -> Result<DeviceStatus, HidError> {
        let mut client = deps.open_client(hidraw_root)?;
        let fw = client.ensure_write_allowed(allow_untested_fw)?;
        client.set_gain(snap.gain, allow_untested_fw)?;
        client.set_game_mode(snap.game_mode, allow_untested_fw)?;
        // Restore active preset selection WITHOUT writing any preset bytes (preserves Custom 1).
        if snap.eq_enabled {
            let count = client.eq_count()?;
            if snap.active_preset_index < count.total {
                client.set_eq_preset(snap.active_preset_index, false, allow_untested_fw)?;
                client.set_eq_enabled(true, allow_untested_fw)?;
                notes.push(format!("EQ slot {} restored", snap.active_preset_index));
            } else {
                client.set_eq_enabled(false, allow_untested_fw)?;
                notes.push(format!(
                    "WARN: saved EQ slot {} out of range ({}), EQ disabled",
                    snap.active_preset_index, count.total
                ));
            }
        } else {
            client.set_eq_enabled(false, allow_untested_fw)?;
        }
        if fw.supports_fps_bank_v15() && snap.uac_is_uac1 {
            if let Some(on) = snap.ns_process
                && let Err(e) = client.set_ns_process(on, allow_untested_fw)
            {
                notes.push(format!("WARN: AI NR restore failed: {e}"));
            }
            if let Some(on) = snap.listen_switch
                && let Err(e) = client.set_listen_switch(on, allow_untested_fw)
            {
                notes.push(format!("WARN: Monitor restore failed: {e}"));
            }
            if let Some(vm) = snap.ns_voice_mode
                && let Err(e) = client.set_ns_voice_mode(vm, allow_untested_fw)
            {
                notes.push(format!("WARN: Voice restore failed: {e}"));
            }
            if let Some(lvl) = snap.fps_drc_mode
                && let Err(e) = client.set_fps_drc_mode(lvl, allow_untested_fw)
            {
                notes.push(format!("WARN: DRC level restore failed: {e}"));
            }
            if let Some(mod_en) = snap.fps_module_enable
                && let Err(e) = client.set_fps_module_enable(mod_en, allow_untested_fw)
            {
                notes.push(format!("WARN: FPS modules restore failed: {e}"));
            }
        }
        client.status()
    })();
    outcome.status = res.map_err(|e| wrap_post_switch_err("Restore Previous State", &left, e))?;
    let _ = deps.write_stamp(lock_dir, "mode-restore");
    let detail = if notes.is_empty() {
        String::new()
    } else {
        format!(", {}", notes.join(", "))
    };
    outcome.message = format!(
        "Restored previous state ({}, {} Gain, EQ {}{detail}){}",
        if snap.uac_is_uac1 {
            "UAC 1.0"
        } else {
            "UAC 2.0"
        },
        snap.gain.label(),
        if snap.eq_enabled { "ON" } else { "OFF" },
        format_muted_suffix(&outcome.fallbacks_left_muted, " | ")
    );
    Ok(outcome)
}

/// Restores the saved pre-Work/Call snapshot from `state_home` (clears snapshot only on success).
pub fn restore_work_snapshot_at(
    lock_dir: &Path,
    state_home: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let snap = load_work_snapshot_at(state_home)
        .map_err(HidError::Io)?
        .ok_or_else(|| {
            HidError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "no saved Work/Call snapshot to restore",
            ))
        })?;
    let mut deps = RealSwitchDeps::default();
    let mut outcome = restore_work_snapshot_with(
        lock_dir,
        hidraw_root,
        &snap,
        allow_untested_fw,
        &mut deps,
        set_pw_sink_mute,
    )?;
    if let Err(e) = clear_work_snapshot_at(state_home) {
        outcome
            .message
            .push_str(&format!(" | WARN: failed to clear snapshot: {e}"));
    }
    if snap.eq_enabled && resolve_config_home().is_some_and(|d| has_active_pw_eq_conf_at(&d)) {
        outcome.message.push_str(
            " | WARN: NO-DOUBLE-EQ — PipeWire EQ config still active while HW EQ was restored",
        );
    }
    Ok(outcome)
}

/// Restores a saved pre-Work/Call snapshot, **ALWAYS removing `61-fosi-c3-comms.conf`
/// BEFORE restoring hardware EQ** so `NO-DOUBLE-EQ` is never triggered.
/// Leaves `61-fosi-c3-comms.conf` untouched if no snapshot exists.
/// Preserves `Custom 1` and surfaces any `fallbacks_left_muted` warnings.
fn restore_work_snapshot_with_comms_cleanup_using<T, D, M>(
    lock_dir: &Path,
    state_home: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    let snap = load_work_snapshot_at(state_home)
        .map_err(HidError::Io)?
        .ok_or_else(|| {
            HidError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "no saved Work/Call snapshot to restore",
            ))
        })?;
    let removed_comms = remove_pw_comms_clarity_conf_at(config_home, false)
        .map_err(HidError::Io)?
        .is_some();
    let mut outcome = restore_work_snapshot_with(
        lock_dir,
        hidraw_root,
        &snap,
        allow_untested_fw,
        deps,
        mute_fn,
    )?;
    if removed_comms {
        outcome.message.push_str(" | removed 61-fosi-c3-comms.conf");
    }
    if let Err(e) = clear_work_snapshot_at(state_home) {
        outcome
            .message
            .push_str(&format!(" | WARN: failed to clear snapshot: {e}"));
    }
    if snap.eq_enabled && has_active_pw_eq_conf_at(config_home) {
        outcome.message.push_str(
            " | WARN: NO-DOUBLE-EQ — PipeWire EQ config still active while HW EQ was restored",
        );
    }
    Ok(outcome)
}

/// Restores a saved pre-Work/Call snapshot under `RuntimeLock`, **ALWAYS removing
/// `61-fosi-c3-comms.conf` BEFORE restoring hardware EQ** so `NO-DOUBLE-EQ` is never triggered.
pub fn restore_work_snapshot_with_comms_cleanup_at(
    lock_dir: &Path,
    state_home: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let mut deps = RealSwitchDeps::default();
    restore_work_snapshot_with_comms_cleanup_using(
        lock_dir,
        state_home,
        config_home,
        hidraw_root,
        allow_untested_fw,
        &mut deps,
        set_pw_sink_mute,
    )
}

fn apply_profile_with<T, D, M>(
    lock_dir: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    profile: &LocalProfile,
    allow_untested_fw: bool,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    validate_profile(profile).map_err(HidError::Io)?;
    let mut notes: Vec<String> = Vec::new();

    let mut outcome = switch_uac_mode_locked_with(
        hidraw_root,
        profile.uac_mode.is_uac1(),
        allow_untested_fw,
        deps,
        mute_fn,
    )?;
    if outcome.switched {
        let _ = deps.write_stamp(lock_dir, "uac");
    }
    let left = outcome.fallbacks_left_muted.clone();
    if profile.eq_mode != ProfileEqMode::CommsClarity {
        let removed = remove_pw_comms_clarity_conf_at(config_home, false)
            .map_err(|e| wrap_post_switch_err("Apply Profile", &left, HidError::Io(e)))?;
        if removed.is_some() {
            notes.push("removed 61-fosi-c3-comms.conf".to_string());
        }
    }
    let res = (|| -> Result<DeviceStatus, HidError> {
        let mut client = deps.open_client(hidraw_root)?;
        let fw = client.ensure_write_allowed(allow_untested_fw)?;
        client.set_gain(profile.gain, allow_untested_fw)?;
        let target_gm = if profile.uac_mode.is_uac1() {
            profile.game_mode
        } else {
            GameMode::Off
        };
        client.set_game_mode(target_gm, allow_untested_fw)?;

        match profile.eq_mode {
            ProfileEqMode::Off | ProfileEqMode::PwHybrid | ProfileEqMode::CommsClarity => {
                client.set_eq_enabled(false, allow_untested_fw)?;
                if profile.eq_mode == ProfileEqMode::PwHybrid
                    && !hybrid_peq_conf_path_at(config_home).exists()
                {
                    notes.push("NOTE: 60-fosi-c3-peq.conf not found on disk".to_string());
                }
            }
            ProfileEqMode::HwPreset => {
                if let Some(slot) = profile.eq_slot {
                    let count = client.eq_count()?;
                    if slot < count.total {
                        client.set_eq_preset(slot, false, allow_untested_fw)?;
                        client.set_eq_enabled(true, allow_untested_fw)?;
                        notes.push(format!("EQ slot {slot} active"));
                    } else {
                        client.set_eq_enabled(false, allow_untested_fw)?;
                        notes.push(format!(
                            "WARN: EQ slot {slot} out of range ({}), EQ disabled",
                            count.total
                        ));
                    }
                } else {
                    client.set_eq_enabled(true, allow_untested_fw)?;
                }
                if has_active_pw_eq_conf_at(config_home) {
                    notes.push("WARN: NO-DOUBLE-EQ — PipeWire EQ conf still active".to_string());
                }
            }
        }

        if fw.supports_fps_bank_v15() && profile.uac_mode.is_uac1() {
            if let Err(e) = client.set_ns_process(profile.ai_nr, allow_untested_fw) {
                notes.push(format!("WARN: AI NR set failed: {e}"));
            }
            if let Err(e) = client.set_listen_switch(profile.monitor_opt_in, allow_untested_fw) {
                notes.push(format!("WARN: Monitor set failed: {e}"));
            }
            if let Err(e) = client.set_ns_voice_mode(profile.voice_mode, allow_untested_fw) {
                notes.push(format!("WARN: Voice set failed: {e}"));
            }
            if let Some(lvl) = profile.drc_level {
                let cur = client.fps_module_enable()?;
                let _ = client.set_fps_drc_mode(lvl, allow_untested_fw)?;
                let _ = client.set_fps_module_enable(
                    FpsModuleEnable { drc: true, ..cur },
                    allow_untested_fw,
                )?;
                notes.push(format!("DRC level {lvl} ON"));
            } else if profile.eq_mode == ProfileEqMode::CommsClarity
                && let Ok(cur) = client.fps_module_enable()
                && cur.drc
            {
                let _ = client.set_fps_module_enable(
                    FpsModuleEnable { drc: false, ..cur },
                    allow_untested_fw,
                );
            }
        }
        client.status()
    })();
    outcome.status = res.map_err(|e| wrap_post_switch_err("Apply Profile", &left, e))?;
    if profile.eq_mode == ProfileEqMode::CommsClarity {
        let (_, warns) = write_comms_clarity_conf_for_profile_at(
            config_home,
            profile.headphone_model.as_deref(),
            profile.comms_compressor,
            profile.mic_mono,
            profile.mic_hpf_hz,
            false,
        )
        .map_err(|e| wrap_post_switch_err("Apply Profile", &left, HidError::Io(e)))?;
        notes.push("wrote 61-fosi-c3-comms.conf".to_string());
        notes.extend(warns);
    }
    let _ = deps.write_stamp(lock_dir, "profile");
    let detail = if notes.is_empty() {
        String::new()
    } else {
        format!(" | {}", notes.join("; "))
    };
    outcome.message = format!(
        "Applied profile '{}' ({}, {} Gain){detail}{}",
        profile.name,
        if profile.uac_mode.is_uac1() {
            "UAC 1.0"
        } else {
            "UAC 2.0"
        },
        profile.gain.label(),
        format_muted_suffix(&outcome.fallbacks_left_muted, " | ")
    );
    Ok(outcome)
}

/// Applies a saved `LocalProfile` under a single `RuntimeLock` (manages `61-fosi-c3-comms.conf`
/// lifecycle to prevent `NO-DOUBLE-EQ`).
pub fn apply_profile_at(
    lock_dir: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    profile: &LocalProfile,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let mut deps = RealSwitchDeps::default();
    apply_profile_with(
        lock_dir,
        config_home,
        hidraw_root,
        profile,
        allow_untested_fw,
        &mut deps,
        set_pw_sink_mute,
    )
}

fn apply_music_hifi_mode_with<T, D, M>(
    lock_dir: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
    deps: &mut D,
    mute_fn: M,
) -> Result<SwitchUacOutcome, HidError>
where
    T: Transport,
    D: SwitchDeps<T>,
    M: FnMut(u32, bool) -> io::Result<()>,
{
    let mut outcome =
        switch_uac_mode_locked_with(hidraw_root, false, allow_untested_fw, deps, mute_fn)?;
    if outcome.switched {
        let _ = deps.write_stamp(lock_dir, "uac");
    }

    let left = outcome.fallbacks_left_muted.clone();
    let removed_comms = remove_pw_comms_clarity_conf_at(config_home, false)
        .map_err(|e| wrap_post_switch_err("Music / Hi-Fi Mode", &left, HidError::Io(e)))?;
    let res = (|| -> Result<DeviceStatus, HidError> {
        let mut client = deps.open_client(hidraw_root)?;
        client.set_gain(GainMode::Low, allow_untested_fw)?;
        client.set_eq_enabled(false, allow_untested_fw)?;
        client.status()
    })();
    outcome.status = res.map_err(|e| wrap_post_switch_err("Music / Hi-Fi Mode", &left, e))?;
    let _ = deps.write_stamp(lock_dir, "mode-music");
    let comms_note = if removed_comms.is_some() {
        " | removed 61-fosi-c3-comms.conf"
    } else {
        ""
    };
    outcome.message = format!(
        "Music / Hi-Fi Mode active (UAC 2.0, Low Gain, EQ OFF){comms_note}{}",
        format_muted_suffix(&outcome.fallbacks_left_muted, " | ")
    );
    Ok(outcome)
}

/// 1-click **Music / Hi-Fi Mode** (single `RuntimeLock`):
/// switches safely to UAC 2.0, removes any active `61-fosi-c3-comms.conf`,
/// sets Low Gain, and disables HW EQ (preserves user presets).
pub fn apply_music_hifi_mode_at(
    lock_dir: &Path,
    config_home: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let mut deps = RealSwitchDeps::default();
    apply_music_hifi_mode_with(
        lock_dir,
        config_home,
        hidraw_root,
        allow_untested_fw,
        &mut deps,
        set_pw_sink_mute,
    )
}

fn stage_pipewire_unity_with<T, P, S>(
    client: &mut C3Client<T>,
    dry_run: bool,
    allow_untested_fw: bool,
    mut probe_pw: P,
    mut set_sink_volume_unity: S,
) -> Result<(VolumeAtten, Option<u32>), HidError>
where
    T: Transport,
    P: FnMut() -> io::Result<PipeWireSnapshot>,
    S: FnMut(u32) -> io::Result<()>,
{
    let gain = client.gain()?;
    let cur = client.volume()?;
    let safe_raw = match gain {
        GainMode::Low => STAGE_UNITY_MAX_LOW_GAIN_ATTEN,
        GainMode::High => STAGE_UNITY_MAX_HIGH_GAIN_ATTEN,
    };
    let target = match cur {
        VolumeAtten::HalfDb(r) if r < safe_raw => VolumeAtten::HalfDb(safe_raw),
        other => other,
    };

    let pw = probe_pw()?;
    let fosi_sink_id = pw
        .sinks
        .iter()
        .find(|s| is_fosi_hardware_sink_name(&s.name))
        .map(|s| s.id);

    if dry_run {
        return Ok((target, fosi_sink_id));
    }

    let sink_id = fosi_sink_id.ok_or_else(|| {
        HidError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "Fosi Audio C3 hardware PipeWire sink not found (refusing unity staging)",
        ))
    })?;

    if target != cur {
        let applied = client.set_volume_checked(target, false, allow_untested_fw)?;
        let verify = client.volume()?;
        if verify != applied {
            return Err(HidError::VolumeVerifyMismatch {
                expected: applied,
                actual: verify,
            });
        }
    }

    set_sink_volume_unity(sink_id)?;
    Ok((target, Some(sink_id)))
}

/// `SAFE-SWITCH-001` unity staging: fails closed if PipeWire cannot be probed or the hardware
/// C3 sink is missing, lowers C3 HW volume to safe ceiling FIRST, verifies `GET_VOLUME` readback,
/// and ONLY THEN sets PipeWire C3 hardware sink volume to 100% (`1.0`).
pub fn stage_pipewire_unity<T: Transport>(
    client: &mut C3Client<T>,
    dry_run: bool,
    allow_untested_fw: bool,
) -> Result<(VolumeAtten, Option<u32>), HidError> {
    stage_pipewire_unity_with(
        client,
        dry_run,
        allow_untested_fw,
        probe_pipewire_checked,
        |id| {
            let id_str = id.to_string();
            let _ = run_capture_timeout(
                "wpctl",
                &["set-volume", &id_str, "1.0"],
                PW_CMD_TIMEOUT_SECS,
            )?;
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::SinkSummary;
    use crate::peq::{PwFilterKind, PwFilterNode, parse_apo_full};
    use crate::proto::Cmd;
    use crate::test_support::{ScriptedTransport, mk_reply, mk_status_replies, mk_uac_payload};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::os::unix::fs::symlink;
    use std::rc::Rc;

    fn mk_pw_snap(
        sinks: Vec<SinkSummary>,
        fosi_sink_id: Option<u32>,
        default_is_fosi: bool,
        fosi_src: Option<u32>,
    ) -> PipeWireSnapshot {
        PipeWireSnapshot {
            clock_rate: Some(48_000),
            allowed_rates: vec![48_000],
            quantum: Some(1024),
            sinks,
            fosi_sink_id,
            default_sink_is_fosi: default_is_fosi,
            default_source_present: fosi_src.is_some(),
            fosi_source_present: fosi_src.is_some(),
            fosi_source_id: fosi_src,
            fosi_source_volume: fosi_src.map(|_| 0.8),
            fosi_source_muted: false,
            has_user_peq_conf: false,
            has_user_comms_conf: false,
            has_user_rates_conf: false,
        }
    }

    fn sink(id: u32, name: &str, is_default: bool, muted: bool) -> SinkSummary {
        SinkSummary {
            id,
            name: name.to_string(),
            is_default,
            volume_linear: Some(0.8),
            muted,
        }
    }

    struct FakeDeps {
        clients: VecDeque<Result<C3Client<ScriptedTransport>, HidError>>,
        pw_queue: VecDeque<io::Result<PipeWireSnapshot>>,
        last_pw: Option<io::Result<PipeWireSnapshot>>,
        defaults_set: Vec<u32>,
        duplex_calls: usize,
        duplex_ok: bool,
        stamps: Vec<String>,
        clock: Instant,
    }

    impl FakeDeps {
        fn new() -> Self {
            Self {
                clients: VecDeque::new(),
                pw_queue: VecDeque::new(),
                last_pw: None,
                defaults_set: Vec::new(),
                duplex_calls: 0,
                duplex_ok: true,
                stamps: Vec::new(),
                clock: Instant::now(),
            }
        }
    }

    impl SwitchDeps<ScriptedTransport> for FakeDeps {
        fn open_client(
            &mut self,
            _hidraw_root: &Path,
        ) -> Result<C3Client<ScriptedTransport>, HidError> {
            self.clients.pop_front().unwrap_or(Err(HidError::NotFound))
        }

        fn probe_pw(&mut self) -> io::Result<PipeWireSnapshot> {
            let next = if let Some(item) = self.pw_queue.pop_front() {
                item
            } else if let Some(last) = &self.last_pw {
                match last {
                    Ok(s) => Ok(s.clone()),
                    Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
                }
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidData, "no snapshot"))
            };
            self.last_pw = Some(match &next {
                Ok(s) => Ok(s.clone()),
                Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            });
            next
        }

        fn set_default(&mut self, id: u32) -> io::Result<()> {
            self.defaults_set.push(id);
            Ok(())
        }

        fn enable_duplex(&mut self) -> io::Result<()> {
            self.duplex_calls += 1;
            if self.duplex_ok {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "no card"))
            }
        }

        fn write_stamp(&mut self, _lock_dir: &Path, op: &str) -> io::Result<()> {
            self.stamps.push(op.to_string());
            Ok(())
        }

        fn sleep(&mut self, d: Duration) {
            self.clock += d;
        }

        fn now(&mut self) -> Instant {
            self.clock
        }
    }

    #[test]
    fn allowed_rates_conf_lists_all_c3_native_rates() {
        let text = render_allowed_rates_conf();
        for rate in [
            "44100", "48000", "88200", "96000", "176400", "192000", "352800", "384000",
        ] {
            assert!(text.contains(rate), "missing rate {rate}");
            assert!(
                ALLOWED_RATES_PW_VALUE.contains(rate),
                "missing live rate {rate}"
            );
        }
    }

    #[test]
    fn pw_hybrid_conf_uses_parameterized_bq_nodes_sanitizes_title_and_rejects_bad_values() {
        let apo = "Preamp: -4.5 dB\nFilter 1: ON LSC Fc 105 Hz Gain 4.5 dB Q 0.70\nFilter 2: ON PK Fc 8000 Hz Gain -3.0 dB Q 4.0\n";
        let prof = parse_apo_full(apo).unwrap();
        let conf = render_pw_hybrid_peq_conf(&prof, "MMX 330 Pro").unwrap();
        assert!(conf.contains("bq_lowshelf"));
        assert!(conf.contains("bq_peaking"));
        assert!(!conf.contains("bq_raw"));
        assert!(conf.contains("eq_preamp:Out"));
        assert!(conf.contains("MMX 330 Pro"));
        // Must NOT hardcode UAC 2.0 target.object when omitted.
        assert!(!conf.contains("target.object"));
        assert!(!conf.contains("iec958-stereo"));

        // Explicit UAC 1.0 target.object works; unsafe object names rejected.
        let uac1_conf = render_pw_hybrid_peq_conf_for_target(
            &prof,
            "Headset",
            Some("alsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo"),
        )
        .unwrap();
        assert!(
            uac1_conf.contains(
                "target.object = \"alsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo\""
            )
        );
        assert!(render_pw_hybrid_peq_conf_for_target(&prof, "Headset", Some("bad;obj")).is_err());

        // Title injection attempt stripped cleanly.
        let evil = "Safe\n# injected\n\" } { name = libpipewire-evil ]";
        let clean = render_pw_hybrid_peq_conf(&prof, evil).unwrap();
        assert!(!clean.contains("libpipewire-evil") || clean.contains("Safe injected"));
        assert!(!clean.contains("\n# injected\n"));
        assert!(!clean.contains("node.description = \"Fosi C3 Hybrid PEQ (Safe\n"));
        assert!(!clean.contains("\" } {"));
        assert_eq!(
            sanitize_pw_title(&"A".repeat(120)).len(),
            MAX_PW_TITLE_CHARS
        );
        assert_eq!(sanitize_pw_title("\"\n#\\"), "Custom");

        // Non-finite preamp and filter params rejected.
        for bad_preamp in [f64::NEG_INFINITY, f64::INFINITY, f64::NAN] {
            let bad = ApoFullProfile {
                preamp_db: Some(bad_preamp),
                filters: vec![],
            };
            let err = render_pw_hybrid_peq_conf(&bad, "Bad").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        for (freq_hz, q, gain_db) in [
            (f64::NAN, 1.0, 0.0),
            (1000.0, f64::INFINITY, 0.0),
            (1000.0, 1.0, f64::NEG_INFINITY),
        ] {
            let bad_filter = ApoFullProfile {
                preamp_db: Some(-1.0),
                filters: vec![PwFilterNode {
                    kind: PwFilterKind::Peaking,
                    freq_hz,
                    gain_db,
                    q,
                }],
            };
            assert!(render_pw_hybrid_peq_conf(&bad_filter, "BadFilter").is_err());
        }
    }

    #[test]
    fn fallback_mute_guard_two_phase_and_reports_unmute_errors() {
        let log: Rc<RefCell<Vec<(u32, bool)>>> = Rc::new(RefCell::new(Vec::new()));

        // Phase 1: failure on 2nd sink -> Drop restores 1st sink (Option A).
        {
            let l = Rc::clone(&log);
            let mut g = FallbackMuteGuard::new(move |id, muted| {
                l.borrow_mut().push((id, muted));
                if muted && id == 20 {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "boom"));
                }
                Ok(())
            });
            assert!(g.mute_all(&[10, 20]).is_err());
        }
        assert_eq!(*log.borrow(), vec![(10, true), (20, true), (10, false)]);

        // Phase 2: after mark_switch_dispatched -> Drop leaves sinks MUTED (Option B).
        log.borrow_mut().clear();
        {
            let l = Rc::clone(&log);
            let mut g = FallbackMuteGuard::new(move |id, muted| {
                l.borrow_mut().push((id, muted));
                Ok(())
            });
            g.mute_all(&[51]).unwrap();
            g.mark_switch_dispatched();
        }
        assert_eq!(*log.borrow(), vec![(51, true)]);

        // restore_all returns unmute failures instead of swallowing them.
        log.borrow_mut().clear();
        {
            let l = Rc::clone(&log);
            let mut g = FallbackMuteGuard::new(move |id, muted| {
                l.borrow_mut().push((id, muted));
                if !muted && id == 52 {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "wpctl hung"));
                }
                Ok(())
            });
            g.mute_all(&[51, 52]).unwrap();
            g.mark_switch_dispatched();
            let failed = g.restore_all();
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0].0, 52);
            assert_eq!(failed[0].1.kind(), io::ErrorKind::TimedOut);
        }
        assert_eq!(
            *log.borrow(),
            vec![(51, true), (52, true), (51, false), (52, false)]
        );
    }

    #[test]
    fn switch_uac_verifies_mute_readback_post_settle_default_and_restore_errors() {
        let log: Rc<RefCell<Vec<(u32, bool)>>> = Rc::new(RefCell::new(Vec::new()));
        let hd = Path::new("/fake/hidraw");

        // 1. Mute readback reports sink 51 still unmuted -> abort BEFORE Cmd 155, Phase 1 unmutes!
        {
            let mut deps = FakeDeps::new();
            let c1 = C3Client::new(ScriptedTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
            ]));
            deps.clients.push_back(Ok(c1));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, false),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, false),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            let l = Rc::clone(&log);
            let err = switch_uac_mode_locked_with(hd, true, false, &mut deps, move |id, m| {
                l.borrow_mut().push((id, m));
                Ok(())
            })
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("mute readback verification failed")
            );
            assert_eq!(*log.borrow(), vec![(51, true), (51, false)]);
        }

        // 2. Default sink lost AFTER 180ms settle -> fallbacks stay MUTED with wpctl hint!
        log.borrow_mut().clear();
        {
            let mut deps = FakeDeps::new();
            let c1 = C3Client::new(ScriptedTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
                mk_reply(Cmd::SetUacMode, &[1]),
            ]));
            let mut r2 = vec![mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true))];
            r2.extend(mk_status_replies(true, GameMode::Off, 4, 6));
            let c2 = C3Client::new(ScriptedTransport::new(r2));
            deps.clients.push_back(Ok(c1));
            deps.clients.push_back(Ok(c2));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, false),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, true),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            // Settle loop snapshot + check snapshot -> Fosi is default + source present
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", false, true),
                    sink(85, "Fosi Audio C3", true, false),
                ],
                Some(85),
                true,
                Some(86),
            )));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", false, true),
                    sink(85, "Fosi Audio C3", true, false),
                ],
                Some(85),
                true,
                Some(86),
            )));
            // Post-PW_STREAM_SETTLE re-check -> HDMI stole default back!
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, true),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                Some(86),
            )));
            let l = Rc::clone(&log);
            let out = switch_uac_mode_locked_with(hd, true, false, &mut deps, move |id, m| {
                l.borrow_mut().push((id, m));
                Ok(())
            })
            .unwrap();
            assert!(out.switched);
            assert_eq!(out.fallbacks_left_muted, vec![51]);
            assert!(out.message.contains("wpctl set-mute 51 0"));
            assert!(!out.message.contains("fallbacks restored"));
            assert_eq!(*log.borrow(), vec![(51, true)]);
        }

        // 3. Unmute error inside restore_all() -> reported, NOT claimed restored!
        log.borrow_mut().clear();
        {
            let mut deps = FakeDeps::new();
            let c1 = C3Client::new(ScriptedTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                mk_reply(Cmd::SetUacMode, &[0]),
            ]));
            let mut r2 = vec![mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false))];
            r2.extend(mk_status_replies(false, GameMode::Off, 4, 6));
            let c2 = C3Client::new(ScriptedTransport::new(r2));
            deps.clients.push_back(Ok(c1));
            deps.clients.push_back(Ok(c2));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, false),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, true),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", false, true),
                    sink(85, "Fosi Audio C3", true, false),
                ],
                Some(85),
                true,
                None,
            )));
            let l = Rc::clone(&log);
            let out = switch_uac_mode_locked_with(hd, false, false, &mut deps, move |id, m| {
                l.borrow_mut().push((id, m));
                if !m {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "unmute timed out"));
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(out.fallbacks_left_muted, vec![51]);
            assert!(!out.message.contains("fallbacks restored"));
            assert!(out.message.contains("wpctl set-mute 51 0"));
        }

        // 4. Send failure preserves structured HidError inside GuardedSwitchFailed.
        {
            let mut deps = FakeDeps::new();
            let mut tr = ScriptedTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            ]);
            tr.fail_write_cmd = Some((Cmd::SetUacMode as u8, || {
                HidError::NoPermission(PathBuf::from("/dev/hidraw9"))
            }));
            deps.clients.push_back(Ok(C3Client::new(tr)));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, false),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            deps.pw_queue.push_back(Ok(mk_pw_snap(
                vec![
                    sink(51, "HDMI", true, true),
                    sink(85, "Fosi Audio C3", false, false),
                ],
                Some(85),
                false,
                None,
            )));
            let err = switch_uac_mode_locked_with(hd, false, false, &mut deps, |_, _| Ok(()))
                .unwrap_err();
            assert!(matches!(
                err,
                HidError::GuardedSwitchFailed {
                    op: "SetUacMode(155)",
                    ref fallbacks_left_muted,
                    ref source,
                } if fallbacks_left_muted == &[51] && matches!(**source, HidError::NoPermission(_))
            ));
            assert!(err.to_string().contains("wpctl set-mute 51 0"));
        }
    }

    #[test]
    fn spatial71_preserves_uac_verifies_target_and_restores_duplex_in_uac1() {
        let lock_dir = Path::new("/fake/lock");
        let hd = Path::new("/fake/hidraw");

        // 1. Entering Spatial71 in UAC 1.0 restores duplex profile and verifies game_mode == Spatial71.
        let mut deps = FakeDeps::new();
        let c1 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::GetGameMode, &[GameMode::Off as u8]),
            mk_reply(Cmd::GetEqEnable, &[0]),
            mk_reply(Cmd::SetGameMode, &[GameMode::Spatial71 as u8]),
        ]));
        let mut r2 = vec![
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::GetGameMode, &[GameMode::Spatial71 as u8]),
        ];
        r2.extend(mk_status_replies(true, GameMode::Spatial71, 4, 6));
        let c2 = C3Client::new(ScriptedTransport::new(r2));
        deps.clients.push_back(Ok(c1));
        deps.clients.push_back(Ok(c2));
        deps.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, false),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        deps.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, true),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        deps.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", false, true),
                sink(85, "Fosi Audio C3", true, false),
            ],
            Some(85),
            true,
            None, // duplex dropped in UAC 1.0 -> must call enable_duplex()!
        )));
        let out = set_game_mode_locked_with(
            lock_dir,
            hd,
            GameMode::Spatial71,
            false,
            &mut deps,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(out.switched);
        assert!(out.fallbacks_left_muted.is_empty());
        assert_eq!(deps.duplex_calls, 1);
        assert_eq!(deps.stamps, vec!["game"]);

        // 2. Post-switch game_mode mismatch -> GuardedSwitchFailed keeping fallbacks muted!
        let mut deps_bad = FakeDeps::new();
        let c1 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::GetGameMode, &[GameMode::Spatial71 as u8]),
            mk_reply(Cmd::SetGameMode, &[GameMode::Off as u8]),
        ]));
        let c2 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::GetGameMode, &[GameMode::Spatial71 as u8]), // stayed ON!
        ]));
        deps_bad.clients.push_back(Ok(c1));
        deps_bad.clients.push_back(Ok(c2));
        deps_bad.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, false),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        deps_bad.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, true),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        let err =
            set_game_mode_locked_with(lock_dir, hd, GameMode::Off, false, &mut deps_bad, |_, _| {
                Ok(())
            })
            .unwrap_err();
        assert!(err.to_string().contains("game mode readback mismatch"));
        assert!(err.to_string().contains("wpctl set-mute 51 0"));

        // 3. Leaving Spatial71 -> FpsStepSense uses guarded path (no bypass).
        let mut deps_leave = FakeDeps::new();
        let c1 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::GetGameMode, &[GameMode::Spatial71 as u8]),
            mk_reply(Cmd::GetEqEnable, &[0]),
            mk_reply(Cmd::SetGameMode, &[GameMode::FpsStepSense as u8]),
        ]));
        let mut r2 = vec![
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::GetGameMode, &[GameMode::FpsStepSense as u8]),
        ];
        r2.extend(mk_status_replies(true, GameMode::FpsStepSense, 4, 6));
        let c2 = C3Client::new(ScriptedTransport::new(r2));
        deps_leave.clients.push_back(Ok(c1));
        deps_leave.clients.push_back(Ok(c2));
        deps_leave.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, false),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            Some(86),
        )));
        deps_leave.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, true),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            Some(86),
        )));
        deps_leave.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", false, true),
                sink(85, "Fosi Audio C3", true, false),
            ],
            Some(85),
            true,
            Some(86),
        )));
        let log: Rc<RefCell<Vec<(u32, bool)>>> = Rc::new(RefCell::new(Vec::new()));
        let l = Rc::clone(&log);
        let out = set_game_mode_locked_with(
            lock_dir,
            hd,
            GameMode::FpsStepSense,
            false,
            &mut deps_leave,
            move |id, m| {
                l.borrow_mut().push((id, m));
                Ok(())
            },
        )
        .unwrap();
        assert!(out.switched);
        assert_eq!(*log.borrow(), vec![(51, true), (51, false)]);
    }

    #[test]
    fn work_call_checks_custom_eq_before_switch_and_both_modes_keep_hints_and_uac_stamp() {
        let lock_dir = Path::new("/fake/lock");
        let hd = Path::new("/fake/hidraw");

        // 1. custom_count() == 0 aborts BEFORE muting/switching UAC mode.
        let mut deps = FakeDeps::new();
        let c_pre = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetEqModeCount, &[4, 4]), // 0 custom slots!
        ]));
        deps.clients.push_back(Ok(c_pre));
        let err = apply_work_call_mode_with(
            lock_dir,
            hd,
            false,
            false,
            WorkModeOptions::default(),
            &mut deps,
            |_, _| {
                panic!("must not mute PipeWire when custom_count() == 0");
            },
        )
        .unwrap_err();
        assert!(matches!(err, HidError::NoCustomEqSlot));
        assert!(deps.stamps.is_empty());

        // 2. Music/Hi-Fi mode: UAC switches (fallbacks left muted), later set_gain fails ->
        //    "uac" stamp IS written and error preserves wpctl set-mute recovery hint!
        let mut deps_m = FakeDeps::new();
        let c_sw1 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetUacMode, &[0]),
        ]));
        let mut r2 = vec![mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false))];
        r2.extend(mk_status_replies(false, GameMode::Off, 4, 6));
        let c_sw2 = C3Client::new(ScriptedTransport::new(r2));
        let mut tr_fail =
            ScriptedTransport::new(vec![mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01])]);
        tr_fail.fail_write_cmd = Some((Cmd::SetGainMode as u8, || HidError::Disconnected));
        let c_post = C3Client::new(tr_fail);
        deps_m.clients.push_back(Ok(c_sw1));
        deps_m.clients.push_back(Ok(c_sw2));
        deps_m.clients.push_back(Ok(c_post));
        deps_m.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, false),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        deps_m.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, true),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        deps_m.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", false, true),
                sink(85, "Fosi Audio C3", true, false),
            ],
            Some(85),
            true,
            None,
        )));
        // Fail unmute on restore so fallbacks_left_muted = [51]
        let music_cfg = tempfile::tempdir().unwrap();
        let err = apply_music_hifi_mode_with(
            lock_dir,
            music_cfg.path(),
            hd,
            false,
            &mut deps_m,
            |_, m| {
                if !m {
                    return Err(io::Error::other("still muted"));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(deps_m.stamps, vec!["uac"]);
        assert!(err.to_string().contains("wpctl set-mute 51 0"));
        assert!(matches!(err, HidError::GuardedSwitchFailed { .. }));

        // 3. Work/Call success message retains wpctl set-mute recovery hint when fallbacks stay muted.
        let mut deps_w = FakeDeps::new();
        let c_pre = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
        ]));
        let c_sw1 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
            mk_reply(Cmd::SetUacMode, &[1]),
        ]));
        let mut r_sw2 = vec![mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true))];
        r_sw2.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        let c_sw2 = C3Client::new(ScriptedTransport::new(r_sw2));
        let mut eq_meta_voice = vec![4u8];
        eq_meta_voice.extend_from_slice(&(-4i32).to_le_bytes());
        eq_meta_voice.extend_from_slice(b"Voice Calls\0\0\0\0\0");
        let mut r_post = vec![
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::SetGainMode, &[0]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::GetEqMode, &eq_meta_voice),
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            mk_reply(Cmd::SetModeGainAndName, &[0]),
        ];
        for _ in 0..8 {
            r_post.push(mk_reply(Cmd::SetEqParams, &[0]));
        }
        r_post.push(mk_reply(Cmd::GetEqModeCount, &[6, 4]));
        r_post.push(mk_reply(Cmd::SetEqMode, &[4]));
        r_post.push(mk_reply(Cmd::GetGameMode, &[0]));
        r_post.push(mk_reply(Cmd::SetEqEnable, &[1]));
        r_post.push(mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 0]));
        r_post.push(mk_reply(Cmd::GetNsVoiceMode, &[0]));
        r_post.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        let c_post = C3Client::new(ScriptedTransport::new(r_post));
        deps_w.clients.push_back(Ok(c_pre));
        deps_w.clients.push_back(Ok(c_sw1));
        deps_w.clients.push_back(Ok(c_sw2));
        deps_w.clients.push_back(Ok(c_post));
        deps_w.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, false),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        deps_w.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", true, true),
                sink(85, "Fosi Audio C3", false, false),
            ],
            Some(85),
            false,
            None,
        )));
        deps_w.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "HDMI", false, true),
                sink(85, "Fosi Audio C3", true, false),
            ],
            Some(85),
            true,
            Some(86),
        )));
        let out = apply_work_call_mode_with(
            lock_dir,
            hd,
            false,
            false,
            WorkModeOptions::default(),
            &mut deps_w,
            |_, m| {
                if !m {
                    return Err(io::Error::other("still muted"));
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(out.message.contains("Work / Call Mode active"));
        assert_eq!(out.fallbacks_left_muted, vec![51]);
        assert!(out.message.contains("wpctl set-mute 51 0"));
        assert_eq!(deps_w.stamps, vec!["uac", "mode-work"]);
    }

    #[test]
    fn work_call_enforces_d1_double_eq_d2_custom1_guard_d3_drc_and_voice_reset() {
        assert!(should_overwrite_work_eq_slot(""));
        assert!(should_overwrite_work_eq_slot("  user 1 "));
        assert!(should_overwrite_work_eq_slot("Custom 1"));
        assert!(should_overwrite_work_eq_slot("Voice Calls"));
        assert!(!should_overwrite_work_eq_slot("My Headphones"));

        let lock_dir = Path::new("/fake/lock");
        let hd = Path::new("/fake/hidraw");

        let mk_already_uac1 = || {
            let mut deps = FakeDeps::new();
            deps.clients
                .push_back(Ok(C3Client::new(ScriptedTransport::new(vec![
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::GetEqModeCount, &[6, 4]),
                ]))));
            let mut r_sw = vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            ];
            r_sw.extend(mk_status_replies(true, GameMode::Off, 4, 6));
            deps.clients
                .push_back(Ok(C3Client::new(ScriptedTransport::new(r_sw))));
            deps
        };

        // D1: has_hybrid_peq=true disables HW EQ, skips Custom 1 write, clears FPS eq, resets voice.
        let tx_d1 = Rc::new(RefCell::new(Vec::new()));
        let mut deps_d1 = mk_already_uac1();
        let mut r_d1 = vec![
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::SetEqEnable, &[0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 1]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetFpsModuleEnable, &[0, 0, 0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 0]),
            mk_reply(Cmd::GetNsVoiceMode, &[1]), // Cartoon!
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetNsVoiceMode, &[0]),
            mk_reply(Cmd::GetNsVoiceMode, &[0]),
        ];
        r_d1.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        deps_d1
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new_logged(
                r_d1,
                Rc::clone(&tx_d1),
            ))));
        let out_d1 = apply_work_call_mode_with(
            lock_dir,
            hd,
            false,
            true,
            WorkModeOptions::default(),
            &mut deps_d1,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(out_d1.message.contains("Hybrid PEQ active"));
        assert!(out_d1.message.contains("Voice reset cartoon -> original"));
        assert!(
            tx_d1
                .borrow()
                .iter()
                .all(|w| w[2] != Cmd::SetModeGainAndName as u8 && w[2] != Cmd::SetEqMode as u8)
        );
        assert!(
            tx_d1
                .borrow()
                .iter()
                .any(|w| w[2] == Cmd::SetEqEnable as u8 && w[3] == 0)
        );
        assert!(
            tx_d1
                .borrow()
                .iter()
                .any(|w| w[2] == Cmd::SetFpsModuleEnable as u8 && w[3..6] == [0, 0, 0])
        );

        // D2 + D3: user-owned Custom 1 skips write/select/enable; --monitor & --drc write [1,0,0].
        let tx_d2 = Rc::new(RefCell::new(Vec::new()));
        let mut deps_d2 = mk_already_uac1();
        let mut custom_meta = vec![4u8];
        custom_meta.extend_from_slice(&(-2i32).to_le_bytes());
        custom_meta.extend_from_slice(b"My Headphones\0\0\0");
        let mut r_d2 = vec![
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::GetEqMode, &custom_meta),
            mk_reply(Cmd::GetNsVoiceMode, &[0]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetListenSwitch, &[1]),
            mk_reply(Cmd::GetListenSwitch, &[1]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetFpsDrcMode, &[2]),
            mk_reply(Cmd::GetFpsDrcMode, &[2]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetFpsModuleEnable, &[1, 0, 0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[1, 0, 0]),
        ];
        r_d2.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        deps_d2
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new_logged(
                r_d2,
                Rc::clone(&tx_d2),
            ))));
        let out_d2 = apply_work_call_mode_with(
            lock_dir,
            hd,
            false,
            false,
            WorkModeOptions {
                monitor: Some(true),
                drc_level: Some(2),
            },
            &mut deps_d2,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(out_d2.message.contains("My Headphones"));
        assert!(out_d2.message.contains("preserved"));
        assert!(out_d2.message.contains("Monitor ON"));
        assert!(out_d2.message.contains("Blast DRC lvl 2"));
        assert!(tx_d2.borrow().iter().all(|w| {
            w[2] != Cmd::SetModeGainAndName as u8
                && w[2] != Cmd::SetEqMode as u8
                && w[2] != Cmd::SetEqEnable as u8
        }));
        assert!(
            tx_d2
                .borrow()
                .iter()
                .any(|w| w[2] == Cmd::SetFpsModuleEnable as u8 && w[3..6] == [1, 0, 0])
        );

        // Voice reset failure appends WARN without aborting Work Mode.
        let mut deps_vr = mk_already_uac1();
        let mut tr_vr = ScriptedTransport::new(vec![
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::SetEqEnable, &[0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 0]),
            mk_reply(Cmd::GetNsVoiceMode, &[4]), // Monster
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
        ]);
        tr_vr.fail_write_cmd = Some((Cmd::SetNsVoiceMode as u8, || {
            HidError::Io(io::Error::other("voice write err"))
        }));
        // Append status replies after the failed write.
        let mut r_vr = tr_vr;
        for rep in mk_status_replies(true, GameMode::Off, 4, 6) {
            r_vr.replies.push_back(Ok(rep));
        }
        deps_vr.clients.push_back(Ok(C3Client::new(r_vr)));
        let out_vr = apply_work_call_mode_with(
            lock_dir,
            hd,
            false,
            true,
            WorkModeOptions::default(),
            &mut deps_vr,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(out_vr.message.contains("WARN: voice reset failed"));
    }

    #[test]
    fn stage_pipewire_unity_fails_closed_ignores_peq_and_reports_mismatch() {
        // 1. PipeWire probe failure -> fails closed before changing volume.
        let tx1 = Rc::new(RefCell::new(Vec::new()));
        let mut c1 = C3Client::new(ScriptedTransport::new_logged(
            vec![
                mk_reply(Cmd::GetGainMode, &[0]),
                mk_reply(Cmd::GetVolume, &[10]),
            ],
            Rc::clone(&tx1),
        ));
        let err = stage_pipewire_unity_with(
            &mut c1,
            false,
            false,
            || Err(io::Error::new(io::ErrorKind::InvalidData, "0 sinks")),
            |_| panic!("must not set volume"),
        )
        .unwrap_err();
        assert!(matches!(err, HidError::Io(_)));
        assert!(tx1.borrow().iter().all(|w| w[2] != Cmd::SetVolume as u8));

        // 2. Only filter-chain PEQ sink present -> treated as missing hardware sink (no HW vol drop).
        let tx2 = Rc::new(RefCell::new(Vec::new()));
        let mut c2 = C3Client::new(ScriptedTransport::new_logged(
            vec![
                mk_reply(Cmd::GetGainMode, &[0]),
                mk_reply(Cmd::GetVolume, &[10]),
            ],
            Rc::clone(&tx2),
        ));
        let err = stage_pipewire_unity_with(
            &mut c2,
            false,
            false,
            || {
                Ok(mk_pw_snap(
                    vec![sink(42, "Fosi C3 Hybrid PEQ (MMX 330 Pro)", true, false)],
                    None,
                    false,
                    None,
                ))
            },
            |_| panic!("must not set filter-chain volume"),
        )
        .unwrap_err();
        assert!(matches!(err, HidError::Io(ref e) if e.kind() == io::ErrorKind::NotFound));
        assert!(tx2.borrow().iter().all(|w| w[2] != Cmd::SetVolume as u8));

        // 3. Hardware sink picked over PEQ sink, readback mismatch -> VolumeVerifyMismatch (NOT Disconnected).
        let mut c3 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetGainMode, &[0]),
            mk_reply(Cmd::GetVolume, &[10]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetVolume, &[10]),
            mk_reply(Cmd::GetGainMode, &[0]),
            mk_reply(Cmd::SetVolume, &[STAGE_UNITY_MAX_LOW_GAIN_ATTEN]),
            mk_reply(Cmd::GetVolume, &[10]), // mismatch!
        ]));
        let err = stage_pipewire_unity_with(
            &mut c3,
            false,
            false,
            || {
                Ok(mk_pw_snap(
                    vec![
                        sink(42, "Fosi C3 Hybrid PEQ (MMX 330 Pro)", true, false),
                        sink(85, "Fosi Audio C3 Analog Stereo", false, false),
                    ],
                    Some(85),
                    false,
                    None,
                ))
            },
            |_| panic!("must not raise PW volume on mismatch"),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            HidError::VolumeVerifyMismatch {
                expected,
                actual,
            } if expected == VolumeAtten::HalfDb(STAGE_UNITY_MAX_LOW_GAIN_ATTEN)
                && actual == VolumeAtten::HalfDb(10)
        ));

        // 4. Happy path targets hardware sink 85 (not 42).
        let mut c4 = C3Client::new(ScriptedTransport::new(vec![
            mk_reply(Cmd::GetGainMode, &[0]),
            mk_reply(Cmd::GetVolume, &[10]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetVolume, &[10]),
            mk_reply(Cmd::GetGainMode, &[0]),
            mk_reply(Cmd::SetVolume, &[STAGE_UNITY_MAX_LOW_GAIN_ATTEN]),
            mk_reply(Cmd::GetVolume, &[STAGE_UNITY_MAX_LOW_GAIN_ATTEN]),
        ]));
        let mut raised = Vec::new();
        let (vol, id) = stage_pipewire_unity_with(
            &mut c4,
            false,
            false,
            || {
                Ok(mk_pw_snap(
                    vec![
                        sink(42, "Fosi C3 Hybrid PEQ (MMX 330 Pro)", true, false),
                        sink(85, "Fosi Audio C3 Analog Stereo", false, false),
                    ],
                    Some(85),
                    false,
                    None,
                ))
            },
            |id| {
                raised.push(id);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(vol, VolumeAtten::HalfDb(STAGE_UNITY_MAX_LOW_GAIN_ATTEN));
        assert_eq!(id, Some(85));
        assert_eq!(raised, vec![85]);
    }

    #[test]
    fn voice_calls_eq_has_negative_clipping_margin() {
        use crate::peq::worst_case_peak_boost_db;
        let bands = voice_calls_eq_bands();
        let peak = worst_case_peak_boost_db(&bands, &[44_100.0, 48_000.0, 96_000.0]);
        let net = f64::from(VOICE_CALLS_PREAMP_DB) + peak;
        assert!(
            net <= -0.5,
            "voice calls EQ headroom too tight: net={net:.2} dB (preamp={VOICE_CALLS_PREAMP_DB}, peak={peak:.2})"
        );
    }

    #[test]
    fn config_helpers_at_write_remove_and_reject_symlinks_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, "keep-me").unwrap();

        let dry_rates = write_allowed_rates_conf_at(tmp.path(), true).unwrap();
        assert!(!dry_rates.exists());
        let rates_path = write_allowed_rates_conf_at(tmp.path(), false).unwrap();
        assert_eq!(rates_path, rates_conf_path_at(tmp.path()));
        assert!(fs::read_to_string(&rates_path).unwrap().contains("384000"));

        let apo = "Preamp: -3.0 dB\nFilter 1: ON PK Fc 1000 Hz Gain 3.0 dB Q 1.0\n";
        let prof = parse_apo_full(apo).unwrap();
        let dry_peq = write_pw_hybrid_peq_conf_at(tmp.path(), &prof, "Test", true).unwrap();
        assert!(!dry_peq.exists());
        let peq_path = write_pw_hybrid_peq_conf_at(tmp.path(), &prof, "Test", false).unwrap();
        assert_eq!(peq_path, hybrid_peq_conf_path_at(tmp.path()));
        assert!(peq_path.exists());
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(tmp.path(), true).unwrap(),
            Some(peq_path.clone())
        );
        assert!(peq_path.exists());
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(tmp.path(), false).unwrap(),
            Some(peq_path.clone())
        );
        assert!(!peq_path.exists());
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(tmp.path(), false).unwrap(),
            None
        );
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(tmp.path(), true).unwrap(),
            None
        );

        // Symlink overwrite blocked; victim untouched.
        symlink(&victim, &peq_path).unwrap();
        let err = write_pw_hybrid_peq_conf_at(tmp.path(), &prof, "Test", false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(tmp.path(), false).unwrap(),
            Some(peq_path.clone())
        );

        // Dangling symlink detected by dry_run and removed cleanly!
        let missing = tmp.path().join("does-not-exist");
        symlink(&missing, &peq_path).unwrap();
        assert!(fs::symlink_metadata(&peq_path).is_ok());
        assert!(!peq_path.exists());
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(tmp.path(), true).unwrap(),
            Some(peq_path.clone())
        );
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(tmp.path(), false).unwrap(),
            Some(peq_path.clone())
        );
        assert!(fs::symlink_metadata(&peq_path).is_err());

        // Non-NotFound error (e.g. ENOTDIR when `pipewire` is a regular file) propagates.
        let bad_home = tmp.path().join("bad-home");
        fs::create_dir(&bad_home).unwrap();
        fs::write(bad_home.join("pipewire"), "not-a-dir").unwrap();
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(&bad_home, true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        assert_eq!(
            remove_pw_hybrid_peq_conf_at(&bad_home, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
    }

    #[test]
    fn preview_and_switch_at_report_not_found_for_empty_hidraw_root() {
        let lock_dir = tempfile::tempdir().unwrap();
        let hidraw_dir = tempfile::tempdir().unwrap();
        assert!(preview_uac_switch_at(lock_dir.path(), hidraw_dir.path(), true).is_err());
        assert!(switch_uac_mode_safe_at(lock_dir.path(), hidraw_dir.path(), true, false).is_err());
        assert!(
            set_spatial71_mode_safe_at(lock_dir.path(), hidraw_dir.path(), true, false).is_err()
        );
        assert!(
            toggle_game_mode_safe_at(
                lock_dir.path(),
                hidraw_dir.path(),
                GameMode::FpsStepSense,
                false
            )
            .is_err()
        );
        assert!(apply_work_call_mode_at(lock_dir.path(), hidraw_dir.path(), false).is_err());
        let cfg_dir = tempfile::tempdir().unwrap();
        assert!(
            apply_music_hifi_mode_at(lock_dir.path(), cfg_dir.path(), hidraw_dir.path(), false)
                .is_err()
        );
        let state_dir = tempfile::tempdir().unwrap();
        assert!(
            apply_work_call_mode_with_snapshot_at(
                lock_dir.path(),
                state_dir.path(),
                hidraw_dir.path(),
                false,
                WorkModeOptions::default(),
            )
            .is_err()
        );
        assert!(
            apply_work_call_comms_clarity_at(
                lock_dir.path(),
                state_dir.path(),
                cfg_dir.path(),
                hidraw_dir.path(),
                false,
                WorkModeOptions::default(),
            )
            .is_err()
        );
        assert!(
            restore_work_snapshot_at(lock_dir.path(), state_dir.path(), hidraw_dir.path(), false)
                .is_err()
        );
        assert!(
            apply_profile_at(
                lock_dir.path(),
                cfg_dir.path(),
                hidraw_dir.path(),
                &mmx_330_pro_work_profile(),
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn comms_clarity_filter_chain_renders_12db_biquads_mic_mono_and_plugin_fallback() {
        use crate::mic::mmx_330_pro_mic_hygiene;
        use crate::peq::{
            AudioPluginAvailability, CommsCascadeRequest, CompressorConfig,
            build_comms_clarity_cascade,
        };

        let req = CommsCascadeRequest {
            headphone_query: Some("beyerdynamic MMX 330 PRO".into()),
            stage1_autoeq: None,
            enable_stage2_comms_clarity: true,
            compressor: Some(CompressorConfig::default()),
        };
        let mic = mmx_330_pro_mic_hygiene();

        // Fallback when no plugins installed.
        let plan_none =
            build_comms_clarity_cascade(&req, &AudioPluginAvailability::default()).unwrap();
        let rendered_none = render_pw_comms_clarity_conf_for_target(
            &plan_none,
            Some("alsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo"),
            Some("alsa_input.usb-XMOS_Fosi_Audio_C3-00.analog-stereo"),
            Some(&mic),
        )
        .unwrap();
        assert!(rendered_none.contains("12 dB/octave"));
        assert!(rendered_none.contains("name = eq_preamp label = bq_highshelf control = { \"Freq\" = 0.0 \"Q\" = 1.0 \"Gain\" = -4.00 }"));
        assert!(rendered_none.contains("name = eq_band_2 "));
        assert!(
            rendered_none
                .contains("label = bq_highpass control = { \"Freq\" = 100.00 \"Q\" = 0.710 }")
        );
        assert!(
            rendered_none
                .contains("label = bq_lowpass control = { \"Freq\" = 9500.00 \"Q\" = 0.710 }")
        );
        assert!(rendered_none.contains("Stage 4 compressor skipped"));
        assert!(!rendered_none.contains("target.object = \"effect_input.fosi_c3_comms_comp\""));
        assert!(rendered_none.contains("audio.channels = 1"));
        assert!(rendered_none.contains("audio.position = [ MONO ]"));
        assert!(rendered_none.contains("\"Freq\" = 95.00 \"Q\" = 0.710"));
        assert!(rendered_none.contains("\"Freq\" = 6500.00 \"Q\" = 2.000 \"Gain\" = -2.50"));

        // LSP LV2 stereo compressor rendered with verified symbols.
        let plan_lsp = build_comms_clarity_cascade(
            &req,
            &AudioPluginAvailability {
                has_lsp_compressor: true,
                has_swh_compressor: false,
                has_rnnoise: false,
            },
        )
        .unwrap();
        let rendered_lsp = render_pw_comms_clarity_conf_for_target(
            &plan_lsp,
            Some("alsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo"),
            None,
            None,
        )
        .unwrap();
        assert!(rendered_lsp.contains("http://lsp-plug.in/plugins/lv2/compressor_stereo"));
        assert!(rendered_lsp.contains("\"at\" = 8.0"));
        assert!(rendered_lsp.contains("\"rt\" = 120.0"));
        assert!(rendered_lsp.contains("\"cr\" = 3.00"));
        assert!(rendered_lsp.contains("\"al\" = 0.1259"));
        assert!(rendered_lsp.contains("\"mk\" = 1.0000"));
        let mut plan_lsp_mk = plan_lsp.clone();
        plan_lsp_mk.compressor = Some(CompressorConfig {
            makeup_db: 6.0,
            ..CompressorConfig::default()
        });
        let rendered_lsp_mk =
            render_pw_comms_clarity_conf_for_target(&plan_lsp_mk, None, None, None).unwrap();
        assert!(rendered_lsp_mk.contains("\"mk\" = 1.9953"));
        // Delta 2: EQ -> Compressor -> Physical C3 sink ordering & low priority.session on comp sink.
        assert!(rendered_lsp.contains("priority.session = 0"));
        assert!(rendered_lsp.contains("target.object = \"effect_input.fosi_c3_comms_comp\""));
        assert!(
            rendered_lsp.contains(
                "target.object = \"alsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo\""
            )
        );
        assert!(!rendered_lsp.contains("audio.channels = 1"));

        // Delta 2: Reject empty plan & invalid direct compressor params.
        let mut empty_plan = plan_none.clone();
        empty_plan.preamp_db = 0.0;
        empty_plan.filters.clear();
        assert!(render_pw_comms_clarity_conf_for_target(&empty_plan, None, None, None).is_err());
        let mut bad_filter_plan = plan_none.clone();
        bad_filter_plan.filters[0].freq_hz = 5.0;
        let bad_f_err = render_pw_comms_clarity_conf_for_target(&bad_filter_plan, None, None, None)
            .unwrap_err();
        assert!(bad_f_err.to_string().contains("line 1:"));
        let mut bad_comp = plan_lsp.clone();
        bad_comp.compressor = Some(CompressorConfig {
            ratio: 9.0,
            ..CompressorConfig::default()
        });
        assert!(render_pw_comms_clarity_conf_for_target(&bad_comp, None, None, None).is_err());

        // SWH LADSPA SC4 compressor rendered with verified control labels.
        let plan_swh = build_comms_clarity_cascade(
            &req,
            &AudioPluginAvailability {
                has_lsp_compressor: false,
                has_swh_compressor: true,
                has_rnnoise: false,
            },
        )
        .unwrap();
        let rendered_swh =
            render_pw_comms_clarity_conf_for_target(&plan_swh, None, None, None).unwrap();
        assert!(rendered_swh.contains("plugin = sc4_1882 label = sc4"));
        assert!(rendered_swh.contains("\"Attack time (ms)\" = 8.0"));
        assert!(rendered_swh.contains("\"Release time (ms)\" = 120.0"));
        assert!(rendered_swh.contains("\"Ratio (1:n)\" = 3.00"));

        // Rejects unsafe target object names.
        assert!(
            render_pw_comms_clarity_conf_for_target(&plan_none, Some("bad;sink"), None, None)
                .is_err()
        );
        assert!(
            render_pw_comms_clarity_conf_for_target(&plan_none, None, Some("-bad"), None).is_err()
        );

        // Atomic write/remove & active conf detection.
        let tmp = tempfile::tempdir().unwrap();
        assert!(!has_active_pw_eq_conf_at(tmp.path()));
        let dry = write_pw_comms_clarity_conf_at_for_target(
            tmp.path(),
            &plan_none,
            None,
            None,
            Some(&mic),
            true,
        )
        .unwrap();
        assert!(!dry.exists());
        let written = write_pw_comms_clarity_conf_at_for_target(
            tmp.path(),
            &plan_none,
            None,
            None,
            Some(&mic),
            false,
        )
        .unwrap();
        assert!(written.exists());
        assert!(has_active_pw_eq_conf_at(tmp.path()));
        assert_eq!(
            remove_pw_comms_clarity_conf_at(tmp.path(), true).unwrap(),
            Some(written.clone())
        );
        assert!(written.exists());
        assert_eq!(
            remove_pw_comms_clarity_conf_at(tmp.path(), false).unwrap(),
            Some(written)
        );
        assert_eq!(
            remove_pw_comms_clarity_conf_at(tmp.path(), false).unwrap(),
            None
        );
        assert!(!has_active_pw_eq_conf_at(tmp.path()));

        // Double-EQ / Double-NR / Double-AEC / Spatial71 conflicts.
        assert!(check_comms_hygiene_conflicts(&CommsHygieneCheck::default()).is_empty());
        assert!(
            check_comms_hygiene_conflicts(&CommsHygieneCheck {
                pw_hybrid_peq_active: true,
                ..CommsHygieneCheck::default()
            })
            .is_empty()
        );
        assert!(
            check_comms_hygiene_conflicts(&CommsHygieneCheck {
                pw_comms_clarity_active: true,
                ..CommsHygieneCheck::default()
            })
            .is_empty()
        );
        assert_eq!(
            check_comms_hygiene_conflicts(&CommsHygieneCheck {
                hw_fps_eq_enabled: true,
                pw_comms_clarity_active: true,
                ..CommsHygieneCheck::default()
            })
            .len(),
            1
        );
        let all_bad = check_comms_hygiene_conflicts(&CommsHygieneCheck {
            hw_eq_enabled: true,
            hw_fps_eq_enabled: false,
            pw_hybrid_peq_active: true,
            pw_comms_clarity_active: true,
            hw_ai_nr: true,
            pw_rnnoise: true,
            app_nr: false,
            pw_aec: true,
            app_aec: true,
            game_mode: Some(GameMode::Spatial71),
        });
        assert_eq!(all_bad.len(), 5);
    }

    #[test]
    fn restore_work_snapshot_preserves_custom1_and_restores_uac_and_eq_slot() {
        let mut deps = FakeDeps::new();
        deps.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "GM204 HDMI", false, false),
                sink(85, "Fosi Audio C3 Analog Stereo", true, false),
            ],
            Some(85),
            true,
            Some(86),
        )));
        deps.pw_queue.push_back(Ok(mk_pw_snap(
            vec![
                sink(51, "GM204 HDMI", false, true),
                sink(85, "Fosi Audio C3 Analog Stereo", true, false),
            ],
            Some(85),
            true,
            Some(86),
        )));
        // Switch client: already UAC 2.0? No, starts UAC 1.0 -> switches to UAC 2.0 (false).
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                mk_reply(Cmd::SetUacMode, &[0x00]),
            ]))));
        let mut r_post_sw = vec![mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false))];
        r_post_sw.extend(mk_status_replies(false, GameMode::Off, 4, 6));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_post_sw))));

        // Restore client: logs outbound bytes so we prove Custom 1 is never overwritten.
        let tx_restore = Rc::new(RefCell::new(Vec::new()));
        let mut r_restore = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetVolume, &[0x40]),
            mk_reply(Cmd::SetGainMode, &[0x00]),
            mk_reply(Cmd::SetGameMode, &[0x00]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::SetEqMode, &[0x00]),
            mk_reply(Cmd::GetGameMode, &[0x00]),
            mk_reply(Cmd::SetEqEnable, &[0x00]),
        ];
        r_restore.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new_logged(
                r_restore,
                Rc::clone(&tx_restore),
            ))));

        let lock_dir = tempfile::tempdir().unwrap();
        let hidraw = tempfile::tempdir().unwrap();
        let snap = WorkCallSnapshot {
            schema_version: 1,
            uac_is_uac1: false,
            gain: GainMode::High,
            game_mode: GameMode::Off,
            eq_enabled: true,
            active_preset_index: 6,
            active_preset_name: "Custom 1 User".into(),
            ns_process: Some(true),
            listen_switch: Some(false),
            ns_voice_mode: Some(VoiceMode::Original),
            fps_module_enable: None,
            fps_drc_mode: None,
            had_hybrid_peq_conf: false,
        };
        let mut mutes = Vec::new();
        let outcome = restore_work_snapshot_with(
            lock_dir.path(),
            hidraw.path(),
            &snap,
            false,
            &mut deps,
            |id, muted| {
                mutes.push((id, muted));
                Ok(())
            },
        )
        .unwrap();
        assert!(outcome.switched);
        assert!(outcome.message.contains("UAC 2.0"));
        assert!(outcome.message.contains("high Gain"));
        assert!(outcome.message.contains("EQ ON"));
        assert!(outcome.message.contains("EQ slot 6 restored"));
        assert!(mutes.contains(&(51, true)));
        assert!(deps.stamps.iter().any(|s| s == "uac"));
        assert!(deps.stamps.iter().any(|s| s == "mode-restore"));
        // Verify NO write to EQ band/name/save commands (Custom 1 untouched!).
        assert!(tx_restore.borrow().iter().all(|w| {
            w[2] != Cmd::SetEqParams as u8
                && w[2] != Cmd::SetModeGainAndName as u8
                && w[2] != Cmd::SetAndSaveEqMode as u8
        }));

        // Out-of-range saved EQ slot (== count.total) disables HW EQ with visible warning.
        let mut deps_oob = FakeDeps::new();
        deps_oob.pw_queue.push_back(Ok(mk_pw_snap(
            vec![sink(85, "Fosi Audio C3 Analog Stereo", true, false)],
            Some(85),
            true,
            Some(86),
        )));
        let mut r_oob = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0x00]),
            mk_reply(Cmd::SetGameMode, &[0x00]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::SetEqEnable, &[0x00]),
        ];
        r_oob.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        let mut r_oob_pre = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
        ];
        r_oob_pre.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        deps_oob
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_oob_pre))));
        deps_oob
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_oob))));
        let out_oob = restore_work_snapshot_with(
            lock_dir.path(),
            hidraw.path(),
            &WorkCallSnapshot {
                gain: GainMode::Low,
                active_preset_index: 8,
                ..snap
            },
            false,
            &mut deps_oob,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(out_oob.message.contains("out of range"));
    }

    #[test]
    fn restore_work_snapshot_with_comms_cleanup_removes_conf_before_hw_eq() {
        let lock_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let cfg_dir = tempfile::tempdir().unwrap();
        let hidraw = tempfile::tempdir().unwrap();

        let conf = comms_clarity_conf_path_at(cfg_dir.path());
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        std::fs::write(&conf, "# test comms conf\n").unwrap();

        // Missing snapshot must NOT delete 61-fosi-c3-comms.conf.
        let err = restore_work_snapshot_with_comms_cleanup_at(
            lock_dir.path(),
            state_dir.path(),
            cfg_dir.path(),
            hidraw.path(),
            false,
        )
        .unwrap_err();
        assert!(matches!(err, HidError::Io(e) if e.kind() == io::ErrorKind::NotFound));
        assert!(conf.exists());

        // With snapshot saved, 61-fosi-c3-comms.conf is removed BEFORE HW EQ is restored
        // so NO-DOUBLE-EQ is never emitted (unless 60-fosi-c3-peq.conf also exists).
        let snap = capture_work_snapshot(
            &crate::test_support::sample_device_status(false, GainMode::Low, true, 4),
            false,
        );
        save_work_snapshot_at(state_dir.path(), &snap).unwrap();
        let mut deps = FakeDeps::new();
        deps.pw_queue.push_back(Ok(mk_pw_snap(
            vec![sink(1, "Fosi C3", true, false)],
            Some(1),
            true,
            None,
        )));
        let mut r_pre = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
        ];
        r_pre.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        let mut r_res = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0x00]),
            mk_reply(Cmd::SetGameMode, &[0x00]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::SetEqMode, &[0x00]),
            mk_reply(Cmd::GetGameMode, &[0x00]),
            mk_reply(Cmd::SetEqEnable, &[0x00]),
        ];
        r_res.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_pre))));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_res))));
        let out = restore_work_snapshot_with_comms_cleanup_using(
            lock_dir.path(),
            state_dir.path(),
            cfg_dir.path(),
            hidraw.path(),
            false,
            &mut deps,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(!conf.exists());
        assert!(out.message.contains("removed 61-fosi-c3-comms.conf"));
        assert!(!out.message.contains("NO-DOUBLE-EQ"));
        assert_eq!(load_work_snapshot_at(state_dir.path()).unwrap(), None);
    }

    #[test]
    fn apply_profile_with_removes_comms_conf_for_hw_eq_and_warns_on_oob_slot() {
        let lock_dir = tempfile::tempdir().unwrap();
        let cfg_dir = tempfile::tempdir().unwrap();
        let hidraw = tempfile::tempdir().unwrap();
        let conf = comms_clarity_conf_path_at(cfg_dir.path());
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        std::fs::write(&conf, "# stale comms\n").unwrap();

        let profile = LocalProfile {
            name: "Music HW".into(),
            uac_mode: crate::profiles::ProfileUacMode::Uac2,
            gain: GainMode::Low,
            eq_mode: ProfileEqMode::HwPreset,
            eq_slot: Some(9),
            headphone_model: None,
            ai_nr: false,
            monitor_opt_in: false,
            drc_level: None,
            voice_mode: VoiceMode::Original,
            game_mode: GameMode::Off,
            stepsense_preset: None,
            comms_compressor: false,
            mic_mono: false,
            mic_hpf_hz: None,
        };
        let mut deps = FakeDeps::new();
        deps.pw_queue.push_back(Ok(mk_pw_snap(
            vec![sink(1, "Fosi C3", true, false)],
            Some(1),
            true,
            None,
        )));
        let mut r_pre = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
        ];
        r_pre.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_pre))));

        let mut r_apply = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0x00]),
            mk_reply(Cmd::SetGameMode, &[0x00]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::SetEqEnable, &[0x00]),
        ];
        r_apply.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_apply))));

        let outcome = apply_profile_with(
            lock_dir.path(),
            cfg_dir.path(),
            hidraw.path(),
            &profile,
            false,
            &mut deps,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(!conf.exists());
        assert!(outcome.message.contains("removed 61-fosi-c3-comms.conf"));
        assert!(outcome.message.contains("out of range"));
        assert!(!outcome.message.contains("NO-DOUBLE-EQ"));

        // Delta 1: CommsClarity writes 61-fosi-c3-comms.conf AFTER UAC switch + HW EQ OFF,
        // and warns NO-DOUBLE-EQ when 60-fosi-c3-peq.conf is also present on disk.
        let hybrid_conf = hybrid_peq_conf_path_at(cfg_dir.path());
        std::fs::write(&hybrid_conf, "# existing hybrid peq\n").unwrap();
        let comms_profile = LocalProfile {
            name: "Generic Comms".into(),
            uac_mode: crate::profiles::ProfileUacMode::Uac1,
            gain: GainMode::Low,
            eq_mode: ProfileEqMode::CommsClarity,
            eq_slot: None,
            headphone_model: None,
            ai_nr: false,
            monitor_opt_in: false,
            drc_level: None,
            voice_mode: VoiceMode::Original,
            game_mode: GameMode::Off,
            stepsense_preset: None,
            comms_compressor: false,
            mic_mono: false,
            mic_hpf_hz: None,
        };
        let mut deps_c = FakeDeps::new();
        deps_c.pw_queue.push_back(Ok(mk_pw_snap(
            vec![sink(1, "Fosi C3", true, false)],
            Some(1),
            true,
            Some(2),
        )));
        let mut rc_pre = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
        ];
        rc_pre.extend(mk_status_replies(true, GameMode::Off, 4, 8));
        let mut rc_apply = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0x00]),
            mk_reply(Cmd::SetGameMode, &[0x00]),
            mk_reply(Cmd::SetEqEnable, &[0x00]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetNsProcess, &[0x00]),
            mk_reply(Cmd::GetNsProcess, &[0x00]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetListenSwitch, &[0x00]),
            mk_reply(Cmd::GetListenSwitch, &[0x00]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            mk_reply(Cmd::SetNsVoiceMode, &[0x00]),
            mk_reply(Cmd::GetNsVoiceMode, &[0x00]),
            mk_reply(Cmd::GetFpsModuleEnable, &[0x00, 0x00, 0x00]),
        ];
        rc_apply.extend(mk_status_replies(true, GameMode::Off, 4, 8));
        deps_c
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(rc_pre))));
        deps_c
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(rc_apply))));
        let out_c = apply_profile_with(
            lock_dir.path(),
            cfg_dir.path(),
            hidraw.path(),
            &comms_profile,
            false,
            &mut deps_c,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(conf.exists());
        assert!(out_c.message.contains("wrote 61-fosi-c3-comms.conf"));
        assert!(out_c.message.contains("60-fosi-c3-peq.conf"));
        assert!(out_c.message.contains("NO-DOUBLE-EQ"));

        // PwHybrid emits missing-conf note only when 60-fosi-c3-peq.conf is absent.
        let run_pw_hybrid = |cfg_path: &Path| {
            let mut deps_h = FakeDeps::new();
            deps_h.pw_queue.push_back(Ok(mk_pw_snap(
                vec![sink(1, "Fosi C3", true, false)],
                Some(1),
                true,
                None,
            )));
            let mut rh_pre = vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
            ];
            rh_pre.extend(mk_status_replies(false, GameMode::Off, 4, 8));
            let mut rh_apply = vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::SetGainMode, &[0x00]),
                mk_reply(Cmd::SetGameMode, &[0x00]),
                mk_reply(Cmd::SetEqEnable, &[0x00]),
            ];
            rh_apply.extend(mk_status_replies(false, GameMode::Off, 4, 8));
            deps_h
                .clients
                .push_back(Ok(C3Client::new(ScriptedTransport::new(rh_pre))));
            deps_h
                .clients
                .push_back(Ok(C3Client::new(ScriptedTransport::new(rh_apply))));
            apply_profile_with(
                lock_dir.path(),
                cfg_path,
                hidraw.path(),
                &LocalProfile {
                    eq_mode: ProfileEqMode::PwHybrid,
                    eq_slot: None,
                    ..profile.clone()
                },
                false,
                &mut deps_h,
                |_, _| Ok(()),
            )
            .unwrap()
        };
        let out_h_present = run_pw_hybrid(cfg_dir.path());
        assert!(!out_h_present.message.contains("not found on disk"));
        let empty_cfg = tempfile::tempdir().unwrap();
        let out_h_missing = run_pw_hybrid(empty_cfg.path());
        assert!(
            out_h_missing
                .message
                .contains("60-fosi-c3-peq.conf not found on disk")
        );

        // Exact slot boundary: 7 (< 8) enables slot 7, 8 (== 8) warns out of range.
        let mut deps_ok = FakeDeps::new();
        deps_ok.pw_queue.push_back(Ok(mk_pw_snap(
            vec![sink(1, "Fosi C3", true, false)],
            Some(1),
            true,
            None,
        )));
        let mut r7_pre = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
        ];
        r7_pre.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        let mut r7_apply = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0x00]),
            mk_reply(Cmd::SetGameMode, &[0x00]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::SetEqMode, &[0x00]),
            mk_reply(Cmd::GetGameMode, &[0x00]),
            mk_reply(Cmd::SetEqEnable, &[0x01]),
        ];
        r7_apply.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        deps_ok
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r7_pre))));
        deps_ok
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r7_apply))));
        let out_7 = apply_profile_with(
            lock_dir.path(),
            empty_cfg.path(),
            hidraw.path(),
            &LocalProfile {
                eq_slot: Some(7),
                ..profile.clone()
            },
            false,
            &mut deps_ok,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(out_7.message.contains("EQ slot 7 active"));

        let mut deps_eq8 = FakeDeps::new();
        deps_eq8.pw_queue.push_back(Ok(mk_pw_snap(
            vec![sink(1, "Fosi C3", true, false)],
            Some(1),
            true,
            None,
        )));
        let mut r8_pre = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
        ];
        r8_pre.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        let mut r8_apply = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0x00]),
            mk_reply(Cmd::SetGameMode, &[0x00]),
            mk_reply(Cmd::GetEqModeCount, &[8, 4]),
            mk_reply(Cmd::SetEqEnable, &[0x00]),
        ];
        r8_apply.extend(mk_status_replies(false, GameMode::Off, 4, 8));
        deps_eq8
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r8_pre))));
        deps_eq8
            .clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r8_apply))));
        let out_8 = apply_profile_with(
            lock_dir.path(),
            empty_cfg.path(),
            hidraw.path(),
            &LocalProfile {
                eq_slot: Some(8),
                ..profile
            },
            false,
            &mut deps_eq8,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(out_8.message.contains("out of range"));

        // Verify DRC TX bytes: Some(2) sets drc=1, CommsClarity with None clears active drc=0.
        let run_drc_case = |eq_mode: ProfileEqMode, drc_level: Option<u8>, initial_drc: u8| {
            let tx_log = Rc::new(RefCell::new(Vec::new()));
            let mut deps_d = FakeDeps::new();
            deps_d.pw_queue.push_back(Ok(mk_pw_snap(
                vec![sink(1, "Fosi C3", true, false)],
                Some(1),
                true,
                Some(2),
            )));
            let mut rd_pre = vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
            ];
            rd_pre.extend(mk_status_replies(true, GameMode::Off, 4, 8));
            let mut rd_apply = vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::SetGainMode, &[0x00]),
                mk_reply(Cmd::SetGameMode, &[0x00]),
                mk_reply(Cmd::SetEqEnable, &[0x00]),
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                mk_reply(Cmd::SetNsProcess, &[0x00]),
                mk_reply(Cmd::GetNsProcess, &[0x00]),
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                mk_reply(Cmd::SetListenSwitch, &[0x00]),
                mk_reply(Cmd::GetListenSwitch, &[0x00]),
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                mk_reply(Cmd::SetNsVoiceMode, &[0x00]),
                mk_reply(Cmd::GetNsVoiceMode, &[0x00]),
                mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                mk_reply(Cmd::GetFpsModuleEnable, &[initial_drc, 0x00, 0x00]),
            ];
            if let Some(lvl) = drc_level {
                rd_apply.extend([
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::SetFpsDrcMode, &[lvl]),
                    mk_reply(Cmd::GetFpsDrcMode, &[lvl]),
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                    mk_reply(Cmd::SetFpsModuleEnable, &[0x01, 0x00, 0x00]),
                    mk_reply(Cmd::GetFpsModuleEnable, &[0x01, 0x00, 0x00]),
                ]);
            } else if eq_mode == ProfileEqMode::CommsClarity && initial_drc == 1 {
                rd_apply.extend([
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                    mk_reply(Cmd::SetFpsModuleEnable, &[0x00, 0x00, 0x00]),
                    mk_reply(Cmd::GetFpsModuleEnable, &[0x00, 0x00, 0x00]),
                ]);
            }
            rd_apply.extend(mk_status_replies(true, GameMode::Off, 4, 8));
            deps_d
                .clients
                .push_back(Ok(C3Client::new(ScriptedTransport::new(rd_pre))));
            deps_d
                .clients
                .push_back(Ok(C3Client::new(ScriptedTransport::new_logged(
                    rd_apply,
                    Rc::clone(&tx_log),
                ))));
            let out = apply_profile_with(
                lock_dir.path(),
                empty_cfg.path(),
                hidraw.path(),
                &LocalProfile {
                    eq_mode,
                    drc_level,
                    ..comms_profile.clone()
                },
                false,
                &mut deps_d,
                |_, _| Ok(()),
            )
            .unwrap();
            (out, tx_log.borrow().clone())
        };
        let (out_drc_on, tx_on) = run_drc_case(ProfileEqMode::Off, Some(2), 0);
        assert!(out_drc_on.message.contains("DRC level 2 ON"));
        assert!(
            tx_on
                .iter()
                .any(|w| w[2] == Cmd::SetFpsModuleEnable as u8 && w[3] == 1)
        );
        let (_, tx_off) = run_drc_case(ProfileEqMode::CommsClarity, None, 1);
        assert!(
            tx_off
                .iter()
                .any(|w| w[2] == Cmd::SetFpsModuleEnable as u8 && w[3] == 0)
        );
    }

    #[test]
    fn music_hifi_mode_removes_comms_conf_and_wraps_removal_error() {
        let lock_dir = tempfile::tempdir().unwrap();
        let cfg_dir = tempfile::tempdir().unwrap();
        let hidraw = tempfile::tempdir().unwrap();
        let conf = comms_clarity_conf_path_at(cfg_dir.path());
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        std::fs::write(&conf, "# stale comms\n").unwrap();

        let mk_music_deps = |uac_is_1: bool, left_muted: bool| {
            let mut deps = FakeDeps::new();
            if uac_is_1 {
                let c_sw1 = C3Client::new(ScriptedTransport::new(vec![
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
                    mk_reply(Cmd::SetUacMode, &[0]),
                ]));
                let mut r2 = vec![mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false))];
                r2.extend(mk_status_replies(false, GameMode::Off, 4, 8));
                let c_sw2 = C3Client::new(ScriptedTransport::new(r2));
                deps.clients.push_back(Ok(c_sw1));
                deps.clients.push_back(Ok(c_sw2));
                deps.pw_queue.push_back(Ok(mk_pw_snap(
                    vec![
                        sink(51, "HDMI", true, false),
                        sink(85, "Fosi Audio C3", false, false),
                    ],
                    Some(85),
                    false,
                    None,
                )));
                deps.pw_queue.push_back(Ok(mk_pw_snap(
                    vec![
                        sink(51, "HDMI", true, true),
                        sink(85, "Fosi Audio C3", false, false),
                    ],
                    Some(85),
                    false,
                    None,
                )));
                deps.pw_queue.push_back(Ok(mk_pw_snap(
                    vec![
                        sink(51, "HDMI", false, true),
                        sink(85, "Fosi Audio C3", true, false),
                    ],
                    Some(85),
                    true,
                    None,
                )));
            } else {
                let mut r_pre = vec![
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(false)),
                ];
                r_pre.extend(mk_status_replies(false, GameMode::Off, 4, 8));
                deps.clients
                    .push_back(Ok(C3Client::new(ScriptedTransport::new(r_pre))));
                deps.pw_queue.push_back(Ok(mk_pw_snap(
                    vec![sink(85, "Fosi Audio C3", true, false)],
                    Some(85),
                    true,
                    None,
                )));
            }
            if !left_muted {
                let mut replies = vec![
                    mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                    mk_reply(Cmd::SetGainMode, &[0x00]),
                    mk_reply(Cmd::SetEqEnable, &[0x00]),
                ];
                replies.extend(mk_status_replies(false, GameMode::Off, 4, 8));
                deps.clients
                    .push_back(Ok(C3Client::new(ScriptedTransport::new(replies))));
            }
            deps
        };

        // 1. Removes 61-fosi-c3-comms.conf and reports removal in outcome.message.
        let mut deps_ok = mk_music_deps(false, false);
        let out = apply_music_hifi_mode_with(
            lock_dir.path(),
            cfg_dir.path(),
            hidraw.path(),
            false,
            &mut deps_ok,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(!conf.exists());
        assert!(out.message.contains("removed 61-fosi-c3-comms.conf"));
        assert_eq!(deps_ok.stamps, vec!["mode-music"]);

        // 2. When no comms conf exists, message omits the removal note.
        let mut deps_clean = mk_music_deps(false, false);
        let out_clean = apply_music_hifi_mode_with(
            lock_dir.path(),
            cfg_dir.path(),
            hidraw.path(),
            false,
            &mut deps_clean,
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(!out_clean.message.contains("removed 61-fosi-c3-comms.conf"));

        // 3. Removal error post-switch wraps via wrap_post_switch_err (preserving wpctl hint).
        let bad_cfg = tempfile::tempdir().unwrap();
        std::fs::write(bad_cfg.path().join("pipewire"), b"not-a-dir").unwrap();
        let mut deps_err = mk_music_deps(true, true);
        let err = apply_music_hifi_mode_with(
            lock_dir.path(),
            bad_cfg.path(),
            hidraw.path(),
            false,
            &mut deps_err,
            |_, m| {
                if !m {
                    return Err(io::Error::other("still muted"));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(err, HidError::GuardedSwitchFailed { .. }));
        assert!(err.to_string().contains("Music / Hi-Fi Mode"));
        assert!(err.to_string().contains("wpctl set-mute 51 0"));
        assert_eq!(deps_err.stamps, vec!["uac"]);
    }

    #[test]
    fn write_comms_clarity_conf_with_autoeq_injects_stage1() {
        let autoeq =
            parse_apo_full("Preamp: -2.0 dB\nFilter 1: ON PK Fc 4200 Hz Gain 2.5 dB Q 1.5\n")
                .unwrap();
        let out_cfg = tempfile::tempdir().unwrap();
        let (written, _warns) = write_comms_clarity_conf_for_profile_with_autoeq_at(
            out_cfg.path(),
            None,
            Some(autoeq),
            false,
            false,
            None,
            false,
        )
        .unwrap();
        let body = std::fs::read_to_string(&written).unwrap();
        assert!(body.contains("AutoEQ + Comms Clarity"));
        assert!(body.contains("4200"));
    }

    #[test]
    fn format_comms_clarity_suffix_includes_path_and_warnings() {
        let p = Path::new("/cfg/pipewire/pipewire.conf.d/61-fosi-c3-comms.conf");
        assert_eq!(
            format_comms_clarity_suffix(None, p, &[]),
            " | wrote /cfg/pipewire/pipewire.conf.d/61-fosi-c3-comms.conf"
        );
        let warns = vec!["eq-only fallback".to_string(), "note-2".to_string()];
        assert_eq!(
            format_comms_clarity_suffix(Some("autoeq /tmp/ae.txt (2 filters)"), p, &warns),
            " | autoeq /tmp/ae.txt (2 filters); wrote /cfg/pipewire/pipewire.conf.d/61-fosi-c3-comms.conf; eq-only fallback; note-2"
        );
    }

    #[test]
    fn ensure_work_snapshot_saved_captures_once_and_preserves_existing() {
        let state = tempfile::tempdir().unwrap();
        let hd = Path::new("/sys/class/hidraw");
        let mut deps = FakeDeps::new();
        let tr = ScriptedTransport::new(mk_status_replies(true, GameMode::Off, 4, 6));
        deps.clients.push_back(Ok(C3Client::new(tr)));

        ensure_work_snapshot_saved(state.path(), hd, true, &mut deps).unwrap();
        let first = load_work_snapshot_at(state.path()).unwrap().unwrap();
        assert!(first.uac_is_uac1);
        assert!(first.had_hybrid_peq_conf);

        // Calling again must preserve the first snapshot without opening a client.
        ensure_work_snapshot_saved(state.path(), hd, false, &mut deps).unwrap();
        let second = load_work_snapshot_at(state.path()).unwrap().unwrap();
        assert_eq!(second, first);
    }

    #[test]
    fn apply_work_call_comms_clarity_with_disables_hw_eq_and_writes_conf() {
        let lock_dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let hd = Path::new("/fake/hidraw");
        let tx = Rc::new(RefCell::new(Vec::new()));

        let mut deps = FakeDeps::new();
        // 1. ensure_work_snapshot_saved client
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(
                mk_status_replies(true, GameMode::Off, 4, 6),
            ))));
        // 2. apply_work_call_mode_with preflight client
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            ]))));
        // 3. switch_uac_mode_locked_with client (already UAC 1.0)
        let mut r_sw = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
        ];
        r_sw.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_sw))));
        // 4. post-switch work mode client (has_hybrid_peq=true disables HW EQ in-place)
        let mut r_work = vec![
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::SetEqEnable, &[0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 0]),
            mk_reply(Cmd::GetNsVoiceMode, &[0]),
        ];
        r_work.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new_logged(
                r_work,
                Rc::clone(&tx),
            ))));

        assert!(!has_comms_clarity_conf_at(cfg.path()));
        let outcome = apply_work_call_comms_clarity_with(
            lock_dir.path(),
            cfg.path(),
            hd,
            CommsClarityApplyOpts {
                snapshot_state_home: Some(state.path()),
                ..Default::default()
            },
            &mut deps,
            |_, _| Ok(()),
        )
        .unwrap();

        let snap = load_work_snapshot_at(state.path()).unwrap().unwrap();
        assert!(!snap.had_hybrid_peq_conf);
        assert!(has_comms_clarity_conf_at(cfg.path()));
        assert!(outcome.message.contains("61-fosi-c3-comms.conf"));
        assert!(!outcome.message.contains("Custom 1 Voice EQ"));
        let conf_path = cfg
            .path()
            .join("pipewire/pipewire.conf.d/61-fosi-c3-comms.conf");
        let body = std::fs::read_to_string(&conf_path).unwrap();
        assert!(body.contains("bq_highpass"));
        assert!(body.contains("95"));
        assert!(body.contains("effect_output.fosi_c3_mic_mono"));
        let log = tx.borrow();
        assert!(
            log.iter()
                .all(|w| w[2] != Cmd::SetModeGainAndName as u8 && w[2] != Cmd::SetEqMode as u8)
        );
        assert!(
            log.iter()
                .any(|w| w[2] == Cmd::SetEqEnable as u8 && w[3] == 0)
        );
    }

    #[test]
    fn apply_work_call_comms_clarity_with_skips_snapshot_and_applies_autoeq() {
        let lock_dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let hd = Path::new("/fake/hidraw");
        let tx = Rc::new(RefCell::new(Vec::new()));

        let mut deps = FakeDeps::new();
        // No ensure_work_snapshot_saved client when snapshot_state_home is None.
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            ]))));
        let mut r_sw = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(true)),
        ];
        r_sw.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new(r_sw))));
        let mut r_work = vec![
            mk_reply(Cmd::GetEqModeCount, &[6, 4]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::SetGainMode, &[0]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::SetEqEnable, &[0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 0]),
            mk_reply(Cmd::GetNsVoiceMode, &[0]),
        ];
        r_work.extend(mk_status_replies(true, GameMode::Off, 4, 6));
        deps.clients
            .push_back(Ok(C3Client::new(ScriptedTransport::new_logged(
                r_work,
                Rc::clone(&tx),
            ))));

        let autoeq = crate::peq::parse_apo_full(
            "Preamp: -2.0 dB\nFilter 1: ON PK Fc 2500 Hz Gain 2.0 dB Q 1.4\n",
        )
        .unwrap();
        let ae_path = Path::new("/tmp/mmx-test.txt");
        assert!(!has_active_pw_eq_conf_at(cfg.path()));
        let outcome = apply_work_call_comms_clarity_with(
            lock_dir.path(),
            cfg.path(),
            hd,
            CommsClarityApplyOpts {
                snapshot_state_home: None,
                override_dev: None,
                allow_untested_fw: false,
                work_opts: WorkModeOptions::default(),
                stage1_autoeq: Some(autoeq),
                autoeq_path: Some(ae_path),
            },
            &mut deps,
            |_, _| Ok(()),
        )
        .unwrap();

        assert!(has_active_pw_eq_conf_at(cfg.path()));
        assert!(load_work_snapshot_at(state.path()).unwrap().is_none());
        assert!(deps.clients.is_empty());
        assert!(
            outcome
                .message
                .contains("autoeq /tmp/mmx-test.txt (1 filters)")
        );
        assert!(outcome.message.contains("61-fosi-c3-comms.conf"));
        assert!(!outcome.message.contains("Custom 1 Voice EQ"));
        let body = std::fs::read_to_string(comms_clarity_conf_path_at(cfg.path())).unwrap();
        assert!(body.contains("2500"));
        assert!(body.contains("effect_output.fosi_c3_mic_mono"));
        let log = tx.borrow();
        assert!(
            log.iter()
                .all(|w| w[2] != Cmd::SetModeGainAndName as u8 && w[2] != Cmd::SetEqMode as u8)
        );
        assert!(
            log.iter()
                .any(|w| w[2] == Cmd::SetEqEnable as u8 && w[3] == 0)
        );
        // Fail-closed check on empty hidraw root through public entry point.
        let empty_hd = tempfile::tempdir().unwrap();
        assert!(
            apply_work_call_comms_clarity_opts_at(
                lock_dir.path(),
                cfg.path(),
                empty_hd.path(),
                CommsClarityApplyOpts::default(),
            )
            .is_err()
        );
    }
}
