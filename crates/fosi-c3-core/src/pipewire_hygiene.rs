use crate::audio::{
    PipeWireSnapshot, is_fosi_hardware_sink_name, is_safe_pw_object_name,
    non_fosi_unmuted_sink_ids, parse_fosi_pw_card_name, parse_fosi_pw_sink_name,
    probe_pipewire_checked, resolve_config_home, set_pw_default, set_pw_sink_mute,
};
use crate::exec::{PW_CMD_TIMEOUT_SECS, run_capture_timeout};
use crate::hid::{
    C3Client, DeviceStatus, HidError, LinuxHidTransport, RuntimeLock, Transport, UacSwitchAck,
    current_euid, discover_devices_at, format_unmute_hint, select_single_device,
    write_stamp_atomic,
};
use crate::peq::ApoFullProfile;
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

fn write_file_atomic_nofollow(path: &Path, content: &str) -> io::Result<()> {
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
            .mode(0o644)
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
        if !f.freq_hz.is_finite() || !f.q.is_finite() || !f.gain_db.is_finite() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("non-finite filter parameter at band {}", i + 1),
            ));
        }
        let name = format!("eq_band_{}", i + 1);
        let _ = writeln!(
            nodes,
            "                    {{ type = builtin name = {name} label = {} control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} \"Gain\" = {:.2} }} }}",
            f.kind.pw_label(),
            f.freq_hz,
            f.q,
            f.gain_db
        );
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

struct RealSwitchDeps;

impl SwitchDeps<LinuxHidTransport> for RealSwitchDeps {
    fn open_client(&mut self, hidraw_root: &Path) -> Result<C3Client<LinuxHidTransport>, HidError> {
        let devs = discover_devices_at(hidraw_root);
        let chosen = select_single_device(&devs, None)?;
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
    let mut deps = RealSwitchDeps;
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
    let mut deps = RealSwitchDeps;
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
    let mut deps = RealSwitchDeps;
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
    let has_hybrid_peq = hybrid_peq_conf_path().is_some_and(|p| p.exists());
    let mut deps = RealSwitchDeps;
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

fn apply_music_hifi_mode_with<T, D, M>(
    lock_dir: &Path,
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
    let res = (|| -> Result<DeviceStatus, HidError> {
        let mut client = deps.open_client(hidraw_root)?;
        client.set_gain(GainMode::Low, allow_untested_fw)?;
        client.set_eq_enabled(false, allow_untested_fw)?;
        client.status()
    })();
    outcome.status = res.map_err(|e| wrap_post_switch_err("Music / Hi-Fi Mode", &left, e))?;
    let _ = deps.write_stamp(lock_dir, "mode-music");
    outcome.message = format!(
        "Music / Hi-Fi Mode active (UAC 2.0, Low Gain, EQ OFF){}",
        format_muted_suffix(&outcome.fallbacks_left_muted, " | ")
    );
    Ok(outcome)
}

/// 1-click **Music / Hi-Fi Mode** (single `RuntimeLock`):
/// switches safely to UAC 2.0, sets Low Gain, disables HW EQ (preserves user presets).
pub fn apply_music_hifi_mode_at(
    lock_dir: &Path,
    hidraw_root: &Path,
    allow_untested_fw: bool,
) -> Result<SwitchUacOutcome, HidError> {
    let _lock = RuntimeLock::acquire(lock_dir, UAC_LOCK_TIMEOUT)?;
    let mut deps = RealSwitchDeps;
    apply_music_hifi_mode_with(
        lock_dir,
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
    use crate::hid::HidDeviceInfo;
    use crate::peq::{PwFilterKind, PwFilterNode, parse_apo_full};
    use crate::proto::{self, Cmd, WIRE_LEN};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::os::unix::fs::symlink;
    use std::rc::Rc;

    fn mk_reply(cmd: Cmd, payload: &[u8]) -> [u8; WIRE_LEN] {
        let mut wire = [0u8; WIRE_LEN];
        wire[0] = proto::REPORT_ID;
        wire[1] = proto::SYNC_BYTE;
        wire[2] = cmd as u8;
        wire[3..3 + payload.len()].copy_from_slice(payload);
        wire
    }

    fn mk_uac_payload(uac1: bool) -> Vec<u8> {
        let mut p = vec![u8::from(uac1)];
        let name = if uac1 { b"UAC1.0\0\0" } else { b"UAC2.0\0\0" };
        p.extend_from_slice(name);
        p
    }

    fn mk_status_replies(
        uac1: bool,
        game_mode: GameMode,
        eq_predef: u8,
        eq_total: u8,
    ) -> Vec<[u8; WIRE_LEN]> {
        let mut preset = vec![0u8, 0, 0, 0, 0];
        preset.extend_from_slice(b"Flat");
        preset.resize(21, 0);
        vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(uac1)),
            mk_reply(Cmd::GetUacModeInfo, &[2, 0, b'2', 0, 0, 1, b'1', 0, 0]),
            mk_reply(Cmd::GetSampleFormat, &[0x80, 0xBB, 0x00, 0x00, 0x03]),
            mk_reply(Cmd::GetVolume, &[40]),
            mk_reply(Cmd::GetMuteSwitch, &[0]),
            mk_reply(Cmd::GetGainMode, &[0]),
            mk_reply(Cmd::GetGameMode, &[game_mode as u8]),
            mk_reply(Cmd::GetEqEnable, &[0]),
            mk_reply(Cmd::GetEqModeCount, &[eq_total, eq_predef]),
            mk_reply(Cmd::GetEqMode, &preset),
            mk_reply(Cmd::GetLedInfo, &[0, 0, 0, b'L', 0]),
            mk_reply(Cmd::GetLedSwitch, &[0, 1]),
            mk_reply(Cmd::GetLedStatus, &[0, 0, 0, 0, 0]),
        ]
    }

    struct ScriptedTransport {
        info: HidDeviceInfo,
        replies: VecDeque<Result<[u8; WIRE_LEN], HidError>>,
        written: Rc<RefCell<Vec<[u8; WIRE_LEN]>>>,
        fail_write_cmd: Option<(u8, fn() -> HidError)>,
    }

    impl ScriptedTransport {
        fn new(replies: Vec<[u8; WIRE_LEN]>) -> Self {
            Self::new_logged(replies, Rc::new(RefCell::new(Vec::new())))
        }

        fn new_logged(
            replies: Vec<[u8; WIRE_LEN]>,
            written: Rc<RefCell<Vec<[u8; WIRE_LEN]>>>,
        ) -> Self {
            Self {
                info: HidDeviceInfo {
                    dev_path: PathBuf::from("/dev/hidraw9"),
                    vendor_id: 0x35B2,
                    product_id: 0x0026,
                    hid_name: "Fosi Audio C3".into(),
                    has_vendor_ff83: true,
                    report_desc_len: 128,
                },
                replies: replies.into_iter().map(Ok).collect(),
                written,
                fail_write_cmd: None,
            }
        }
    }

    impl Transport for ScriptedTransport {
        fn info(&self) -> &HidDeviceInfo {
            &self.info
        }

        fn write_output(&mut self, wire: &[u8; WIRE_LEN]) -> Result<(), HidError> {
            self.written.borrow_mut().push(*wire);
            if let Some((cmd, make_err)) = self.fail_write_cmd
                && wire[2] == cmd
            {
                return Err(make_err());
            }
            Ok(())
        }

        fn get_feature(&mut self) -> Result<[u8; WIRE_LEN], HidError> {
            self.replies
                .pop_front()
                .unwrap_or(Err(HidError::Disconnected))
        }

        fn sleep(&mut self, _d: Duration) {}
    }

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
        let err = apply_music_hifi_mode_with(lock_dir, hd, false, &mut deps_m, |_, m| {
            if !m {
                return Err(io::Error::other("still muted"));
            }
            Ok(())
        })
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
        assert!(apply_music_hifi_mode_at(lock_dir.path(), hidraw_dir.path(), false).is_err());
    }
}
