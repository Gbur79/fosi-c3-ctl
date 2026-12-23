use crate::audio::{resolve_config_home, resolve_state_home};
use crate::hid::{DeviceStatus, read_bounded};
use crate::peq::find_headphone_spec;
use crate::pipewire_hygiene::write_file_atomic_nofollow_mode;
use crate::proto::{FpsModuleEnable, GAME_CONFIG_COUNT, GainMode, GameMode, VoiceMode};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

pub const PROFILES_SCHEMA_VERSION: u32 = 1;
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;
pub const MAX_PROFILES: usize = 64;
pub const MAX_PROFILE_NAME_CHARS: usize = 48;
pub const MAX_PROFILES_BYTES: u64 = 131_072;
pub const MAX_SNAPSHOT_BYTES: u64 = 16_384;
pub const MAX_PROFILE_EQ_SLOT: u8 = 63;
pub const MAX_PROFILE_DRC_LEVEL: u8 = 4;

/// Target USB Audio Class mode for a saved profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileUacMode {
    Uac1,
    Uac2,
}

impl ProfileUacMode {
    pub fn is_uac1(self) -> bool {
        self == Self::Uac1
    }
}

/// EQ / DSP routing strategy for a saved profile (`NO-DOUBLE-EQ` enforced by callers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileEqMode {
    Off,
    HwPreset,
    PwHybrid,
    CommsClarity,
}

/// User-editable local profile stored in `~/.config/fosi-c3/profiles.toml`.
/// Works across both UAC 1.0 and UAC 2.0 (UAC 1.0-only options are gated at apply time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalProfile {
    pub name: String,
    pub uac_mode: ProfileUacMode,
    pub gain: GainMode,
    pub eq_mode: ProfileEqMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eq_slot: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headphone_model: Option<String>,
    #[serde(default)]
    pub ai_nr: bool,
    #[serde(default)]
    pub monitor_opt_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drc_level: Option<u8>,
    #[serde(default = "default_voice_mode")]
    pub voice_mode: VoiceMode,
    #[serde(default = "default_game_mode")]
    pub game_mode: GameMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stepsense_preset: Option<u8>,
    #[serde(default)]
    pub comms_compressor: bool,
    #[serde(default)]
    pub mic_mono: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_hpf_hz: Option<u16>,
}

fn default_voice_mode() -> VoiceMode {
    VoiceMode::Original
}

fn default_game_mode() -> GameMode {
    GameMode::Off
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilesFile {
    pub schema_version: u32,
    #[serde(default)]
    pub profiles: Vec<LocalProfile>,
}

impl Default for ProfilesFile {
    fn default() -> Self {
        Self {
            schema_version: PROFILES_SCHEMA_VERSION,
            profiles: Vec::new(),
        }
    }
}

/// Snapshot of the pre-Work/Call listening state stored in `~/.local/state/fosi-c3/work_snapshot.json`
/// so leaving Work/Call restores the user's exact prior state without overwriting `Custom 1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCallSnapshot {
    pub schema_version: u32,
    pub uac_is_uac1: bool,
    pub gain: GainMode,
    pub game_mode: GameMode,
    pub eq_enabled: bool,
    pub active_preset_index: u8,
    pub active_preset_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns_process: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_switch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns_voice_mode: Option<VoiceMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_module_enable: Option<FpsModuleEnable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_drc_mode: Option<u8>,
    #[serde(default)]
    pub had_hybrid_peq_conf: bool,
}

pub fn profiles_path_at(config_home: &Path) -> PathBuf {
    config_home.join("fosi-c3/profiles.toml")
}

pub fn profiles_path() -> Option<PathBuf> {
    Some(profiles_path_at(&resolve_config_home()?))
}

pub fn work_snapshot_path_at(state_home: &Path) -> PathBuf {
    state_home.join("fosi-c3/work_snapshot.json")
}

pub fn work_snapshot_path() -> Option<PathBuf> {
    Some(work_snapshot_path_at(&resolve_state_home()?))
}

/// Strips control chars and path separators, trims whitespace, and enforces non-empty length cap.
pub fn sanitize_profile_name(raw: &str) -> io::Result<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "profile name cannot be empty",
        ));
    }
    let capped: String = trimmed.chars().take(MAX_PROFILE_NAME_CHARS).collect();
    Ok(capped.trim().to_string())
}

/// Validates a `LocalProfile` against range and Work/Call safety invariants.
pub fn validate_profile(profile: &LocalProfile) -> io::Result<()> {
    let clean = sanitize_profile_name(&profile.name)?;
    if clean != profile.name {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "profile name '{}' contains unsafe chars or padding",
                profile.name
            ),
        ));
    }
    if let Some(slot) = profile.eq_slot
        && slot > MAX_PROFILE_EQ_SLOT
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("eq_slot {slot} exceeds max {MAX_PROFILE_EQ_SLOT}"),
        ));
    }
    if let Some(lvl) = profile.drc_level
        && lvl > MAX_PROFILE_DRC_LEVEL
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("drc_level {lvl} exceeds max {MAX_PROFILE_DRC_LEVEL}"),
        ));
    }
    if let Some(preset) = profile.stepsense_preset
        && preset >= GAME_CONFIG_COUNT
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("stepsense_preset {preset} must be < {GAME_CONFIG_COUNT}"),
        ));
    }
    if let Some(hz) = profile.mic_hpf_hz
        && !(80..=100).contains(&hz)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("mic_hpf_hz {hz} must be in 80..=100 Hz"),
        ));
    }
    // Work/Call Comms Clarity invariant: Spatial 7.1 and StepSense must stay OFF.
    if profile.eq_mode == ProfileEqMode::CommsClarity && profile.game_mode != GameMode::Off {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Comms Clarity profile forbids Spatial 7.1 / StepSense (game_mode must be Off)",
        ));
    }
    Ok(())
}

fn validate_profiles_file(file: &ProfilesFile, err_kind: io::ErrorKind) -> io::Result<()> {
    if file.schema_version != PROFILES_SCHEMA_VERSION {
        return Err(io::Error::new(
            err_kind,
            format!(
                "unsupported profiles.toml schema_version {} (expected {PROFILES_SCHEMA_VERSION})",
                file.schema_version
            ),
        ));
    }
    if file.profiles.len() > MAX_PROFILES {
        return Err(io::Error::new(
            err_kind,
            format!("profiles.toml exceeds max {MAX_PROFILES} profiles"),
        ));
    }
    let mut seen = HashSet::with_capacity(file.profiles.len());
    for p in &file.profiles {
        validate_profile(p)?;
        if !seen.insert(p.name.to_ascii_lowercase()) {
            return Err(io::Error::new(
                err_kind,
                format!("duplicate profile name '{}'", p.name),
            ));
        }
    }
    Ok(())
}

/// Loads `profiles.toml` safely (`O_NOFOLLOW | O_NONBLOCK`, bounded read, fail-closed schema check).
/// Returns an empty default `ProfilesFile` if the file does not exist yet.
pub fn load_profiles_at(config_home: &Path) -> io::Result<ProfilesFile> {
    let path = profiles_path_at(config_home);
    let raw = match read_bounded(&path, MAX_PROFILES_BYTES) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ProfilesFile::default()),
        Err(e) => return Err(e),
    };
    let parsed: ProfilesFile = toml::from_str(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad profiles.toml: {e}"),
        )
    })?;
    validate_profiles_file(&parsed, io::ErrorKind::InvalidData)?;
    Ok(parsed)
}

/// Validates and atomically writes `profiles.toml` (`O_NOFOLLOW`, `0o600`, `sync_data`, `rename`).
pub fn save_profiles_at(config_home: &Path, file: &ProfilesFile) -> io::Result<PathBuf> {
    validate_profiles_file(file, io::ErrorKind::InvalidInput)?;
    let rendered = toml::to_string_pretty(file).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("serialize profiles: {e}"),
        )
    })?;
    let path = profiles_path_at(config_home);
    write_file_atomic_nofollow_mode(&path, &rendered, 0o600)?;
    Ok(path)
}

/// Finds a profile by case-insensitive name.
pub fn find_profile<'a>(file: &'a ProfilesFile, name: &str) -> Option<&'a LocalProfile> {
    let needle = name.trim();
    file.profiles
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(needle))
}

/// Inserts a new profile or replaces an existing profile with the same case-insensitive name.
pub fn upsert_profile(file: &mut ProfilesFile, mut profile: LocalProfile) -> io::Result<()> {
    profile.name = sanitize_profile_name(&profile.name)?;
    validate_profile(&profile)?;
    if let Some(existing) = file
        .profiles
        .iter_mut()
        .find(|p| p.name.eq_ignore_ascii_case(&profile.name))
    {
        *existing = profile;
        return Ok(());
    }
    if file.profiles.len() >= MAX_PROFILES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("profile limit reached ({MAX_PROFILES})"),
        ));
    }
    file.profiles.push(profile);
    Ok(())
}

/// Renames a profile (case-insensitive source lookup; rejects collision with another profile).
/// Returns the sanitized name actually persisted to `profiles.toml`.
pub fn rename_profile(
    file: &mut ProfilesFile,
    old_name: &str,
    new_name: &str,
) -> io::Result<String> {
    let clean_new = sanitize_profile_name(new_name)?;
    let Some(idx) = file
        .profiles
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(old_name.trim()))
    else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("profile '{old_name}' not found"),
        ));
    };
    if file
        .profiles
        .iter()
        .enumerate()
        .any(|(i, p)| i != idx && p.name.eq_ignore_ascii_case(&clean_new))
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("profile '{clean_new}' already exists"),
        ));
    }
    file.profiles[idx].name = clean_new.clone();
    Ok(clean_new)
}

/// Deletes a profile by case-insensitive name; returns `true` if removed.
pub fn delete_profile(file: &mut ProfilesFile, name: &str) -> bool {
    let needle = name.trim();
    if let Some(idx) = file
        .profiles
        .iter()
        .position(|p| p.name.eq_ignore_ascii_case(needle))
    {
        file.profiles.remove(idx);
        true
    } else {
        false
    }
}

/// Reference Work/Call profile for `beyerdynamic MMX 330 PRO` (alias `DT 900 PRO X`, 48 Ω, Low Gain).
pub fn mmx_330_pro_work_profile() -> LocalProfile {
    let spec = find_headphone_spec("mmx 330 pro");
    let model = spec.map(|s| s.display_name.to_string());
    let gain = spec.map(|s| s.recommended_gain).unwrap_or(GainMode::Low);
    LocalProfile {
        name: "Work-Call (MMX 330 PRO)".to_string(),
        uac_mode: ProfileUacMode::Uac1,
        gain,
        eq_mode: ProfileEqMode::CommsClarity,
        eq_slot: None,
        headphone_model: model,
        ai_nr: false,
        monitor_opt_in: false,
        drc_level: None,
        voice_mode: VoiceMode::Original,
        game_mode: GameMode::Off,
        stepsense_preset: None,
        comms_compressor: true,
        mic_mono: true,
        mic_hpf_hz: Some(95),
    }
}

/// Builds a `LocalProfile` capturing the device's current live state (safe default for `profile save`).
pub fn capture_profile_from_status(name: &str, status: &DeviceStatus) -> io::Result<LocalProfile> {
    let clean_name = sanitize_profile_name(name)?;
    let eq_mode = if status.eq_enabled {
        ProfileEqMode::HwPreset
    } else {
        ProfileEqMode::Off
    };
    let eq_slot = if status.eq_enabled {
        Some(status.active_preset.index)
    } else {
        None
    };
    let drc_level = match (status.fps_module_enable, status.fps_drc_mode) {
        (Some(m), Some(lvl)) if m.drc && lvl <= MAX_PROFILE_DRC_LEVEL => Some(lvl),
        _ => None,
    };
    let profile = LocalProfile {
        name: clean_name,
        uac_mode: if status.uac_mode.is_uac1() {
            ProfileUacMode::Uac1
        } else {
            ProfileUacMode::Uac2
        },
        gain: status.gain,
        eq_mode,
        eq_slot,
        headphone_model: None,
        ai_nr: status.ns_process.unwrap_or(false),
        monitor_opt_in: status.listen_switch.unwrap_or(false),
        drc_level,
        voice_mode: status.ns_voice_mode.unwrap_or(VoiceMode::Original),
        game_mode: status.game_mode,
        stepsense_preset: None,
        comms_compressor: false,
        mic_mono: false,
        mic_hpf_hz: None,
    };
    validate_profile(&profile)?;
    Ok(profile)
}

/// Builds a serializable pre-Work/Call snapshot from the active hardware status.
pub fn capture_work_snapshot(status: &DeviceStatus, had_hybrid_peq_conf: bool) -> WorkCallSnapshot {
    WorkCallSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        uac_is_uac1: status.uac_mode.is_uac1(),
        gain: status.gain,
        game_mode: status.game_mode,
        eq_enabled: status.eq_enabled,
        active_preset_index: status.active_preset.index,
        active_preset_name: status.active_preset.display_name().to_string(),
        ns_process: status.ns_process,
        listen_switch: status.listen_switch,
        ns_voice_mode: status.ns_voice_mode,
        fps_module_enable: status.fps_module_enable,
        fps_drc_mode: status.fps_drc_mode,
        had_hybrid_peq_conf,
    }
}

/// Atomically persists the pre-Work/Call snapshot (`0o600`, `O_NOFOLLOW`, `sync_data`, `rename`).
pub fn save_work_snapshot_at(state_home: &Path, snap: &WorkCallSnapshot) -> io::Result<PathBuf> {
    if snap.schema_version != SNAPSHOT_SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unsupported snapshot schema_version {}",
                snap.schema_version
            ),
        ));
    }
    let json = serde_json::to_string_pretty(snap).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("serialize snapshot: {e}"),
        )
    })?;
    let path = work_snapshot_path_at(state_home);
    write_file_atomic_nofollow_mode(&path, &json, 0o600)?;
    Ok(path)
}

/// Loads the pre-Work/Call snapshot safely; returns `Ok(None)` if no snapshot exists.
pub fn load_work_snapshot_at(state_home: &Path) -> io::Result<Option<WorkCallSnapshot>> {
    let path = work_snapshot_path_at(state_home);
    let raw = match read_bounded(&path, MAX_SNAPSHOT_BYTES) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let snap: WorkCallSnapshot = serde_json::from_str(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad work snapshot: {e}"),
        )
    })?;
    if snap.schema_version != SNAPSHOT_SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unsupported snapshot schema_version {} (expected {SNAPSHOT_SCHEMA_VERSION})",
                snap.schema_version
            ),
        ));
    }
    Ok(Some(snap))
}

/// Removes the pre-Work/Call snapshot if present (does not follow symlinks).
pub fn clear_work_snapshot_at(state_home: &Path) -> io::Result<bool> {
    let path = work_snapshot_path_at(state_home);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::sample_device_status;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn sanitize_and_validate_profile_enforce_boundaries_and_comms_invariant() {
        assert_eq!(
            sanitize_profile_name("  Work/\x07Call\\Test  ").unwrap(),
            "WorkCallTest"
        );
        assert!(sanitize_profile_name("   \n\t / \\ ").is_err());
        let long = "a".repeat(MAX_PROFILE_NAME_CHARS + 12);
        assert_eq!(
            sanitize_profile_name(&long).unwrap().len(),
            MAX_PROFILE_NAME_CHARS
        );

        let mmx = mmx_330_pro_work_profile();
        assert_eq!(mmx.uac_mode, ProfileUacMode::Uac1);
        assert!(mmx.uac_mode.is_uac1());
        assert!(!ProfileUacMode::Uac2.is_uac1());
        assert_eq!(mmx.gain, GainMode::Low);
        assert_eq!(mmx.eq_mode, ProfileEqMode::CommsClarity);
        assert_eq!(mmx.game_mode, GameMode::Off);
        assert_eq!(mmx.mic_hpf_hz, Some(95));
        assert!(mmx.mic_mono);
        assert!(!mmx.monitor_opt_in);
        assert!(validate_profile(&mmx).is_ok());

        // Rejects Spatial 7.1 / StepSense in Comms Clarity mode.
        assert!(
            validate_profile(&LocalProfile {
                game_mode: GameMode::Spatial71,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_profile(&LocalProfile {
                game_mode: GameMode::FpsStepSense,
                ..mmx.clone()
            })
            .is_err()
        );
        // Bounds checks (inclusive max valid, max+1 rejected).
        assert!(
            validate_profile(&LocalProfile {
                eq_slot: Some(MAX_PROFILE_EQ_SLOT),
                drc_level: Some(MAX_PROFILE_DRC_LEVEL),
                stepsense_preset: Some(GAME_CONFIG_COUNT - 1),
                mic_hpf_hz: Some(80),
                ..mmx.clone()
            })
            .is_ok()
        );
        assert!(
            validate_profile(&LocalProfile {
                mic_hpf_hz: Some(100),
                ..mmx.clone()
            })
            .is_ok()
        );
        assert!(
            validate_profile(&LocalProfile {
                eq_slot: Some(64),
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_profile(&LocalProfile {
                drc_level: Some(5),
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_profile(&LocalProfile {
                stepsense_preset: Some(GAME_CONFIG_COUNT),
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_profile(&LocalProfile {
                mic_hpf_hz: Some(79),
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_profile(&LocalProfile {
                mic_hpf_hz: Some(101),
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_profile(&LocalProfile {
                name: "bad/name".into(),
                ..mmx
            })
            .is_err()
        );
    }

    #[test]
    fn profiles_toml_crud_roundtrip_symlink_guard_and_schema_check() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path();

        // Missing file -> empty default.
        let mut store = load_profiles_at(cfg).unwrap();
        assert_eq!(store.schema_version, PROFILES_SCHEMA_VERSION);
        assert!(store.profiles.is_empty());

        let mmx = mmx_330_pro_work_profile();
        upsert_profile(&mut store, mmx.clone()).unwrap();
        let music = LocalProfile {
            name: "Music Hi-Fi".into(),
            uac_mode: ProfileUacMode::Uac2,
            gain: GainMode::Low,
            eq_mode: ProfileEqMode::Off,
            eq_slot: None,
            headphone_model: Some("beyerdynamic MMX 330 PRO".into()),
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
        upsert_profile(&mut store, music).unwrap();
        assert_eq!(store.profiles.len(), 2);

        // Case-insensitive replace keeps count = 2.
        upsert_profile(
            &mut store,
            LocalProfile {
                ai_nr: true,
                ..mmx.clone()
            },
        )
        .unwrap();
        assert_eq!(store.profiles.len(), 2);
        assert!(
            find_profile(&store, "work-call (mmx 330 pro)")
                .unwrap()
                .ai_nr
        );

        // Rename & collision check (returns exact sanitized name).
        assert!(rename_profile(&mut store, "Music Hi-Fi", "work-call (mmx 330 pro)").is_err());
        assert!(rename_profile(&mut store, "missing", "New").is_err());
        let saved_name = rename_profile(&mut store, "Music Hi-Fi", "  Evening/Music\t ").unwrap();
        assert_eq!(saved_name, "EveningMusic");
        assert!(find_profile(&store, "EveningMusic").is_some());
        let saved_name = rename_profile(&mut store, "EveningMusic", "Evening Music").unwrap();
        assert_eq!(saved_name, "Evening Music");
        assert!(find_profile(&store, "Evening Music").is_some());

        // Atomic save with 0o600 permissions + TOML roundtrip.
        let saved = save_profiles_at(cfg, &store).unwrap();
        let mode = std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let reloaded = load_profiles_at(cfg).unwrap();
        assert_eq!(reloaded, store);

        // Delete present / absent.
        let mut del_store = reloaded;
        assert!(delete_profile(&mut del_store, "evening music"));
        assert!(!delete_profile(&mut del_store, "evening music"));
        assert_eq!(del_store.profiles.len(), 1);

        // Reject unsupported schema version.
        std::fs::write(&saved, "schema_version = 99\nprofiles = []\n").unwrap();
        assert_eq!(
            load_profiles_at(cfg).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Reject case-insensitive duplicate names on both save and hand-edited load (Delta 1).
        let dup_file = ProfilesFile {
            schema_version: PROFILES_SCHEMA_VERSION,
            profiles: vec![
                mmx.clone(),
                LocalProfile {
                    name: mmx.name.to_ascii_lowercase(),
                    ..mmx.clone()
                },
            ],
        };
        assert_eq!(
            save_profiles_at(cfg, &dup_file).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let dup_toml = toml::to_string_pretty(&dup_file).unwrap();
        std::fs::write(&saved, dup_toml).unwrap();
        assert_eq!(
            load_profiles_at(cfg).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Boundary: MAX_PROFILES (64) succeeds, MAX_PROFILES + 1 (65) fails closed.
        let make_n = |n: usize| ProfilesFile {
            schema_version: PROFILES_SCHEMA_VERSION,
            profiles: (0..n)
                .map(|i| LocalProfile {
                    name: format!("P{i}"),
                    ..mmx.clone()
                })
                .collect(),
        };
        assert!(save_profiles_at(cfg, &make_n(MAX_PROFILES)).is_ok());
        assert_eq!(
            save_profiles_at(cfg, &make_n(MAX_PROFILES + 1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(
            save_profiles_at(
                cfg,
                &ProfilesFile {
                    schema_version: 2,
                    profiles: vec![],
                }
            )
            .is_err()
        );

        // Symlink refusal (O_NOFOLLOW).
        let target = cfg.join("real.toml");
        std::fs::write(&target, "schema_version = 1\nprofiles = []\n").unwrap();
        std::fs::remove_file(&saved).unwrap();
        symlink(&target, &saved).unwrap();
        assert!(load_profiles_at(cfg).is_err());
        assert!(save_profiles_at(cfg, &ProfilesFile::default()).is_err());
    }

    #[test]
    fn work_snapshot_roundtrip_clear_and_schema_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path();
        assert_eq!(load_work_snapshot_at(state).unwrap(), None);
        assert!(!clear_work_snapshot_at(state).unwrap());

        let snap =
            capture_work_snapshot(&sample_device_status(false, GainMode::High, true, 10), true);
        assert!(!snap.uac_is_uac1);
        assert_eq!(snap.active_preset_index, 10);
        assert_eq!(snap.active_preset_name, "My Custom Tune");
        assert!(snap.had_hybrid_peq_conf);

        let path = save_work_snapshot_at(state, &snap).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(load_work_snapshot_at(state).unwrap(), Some(snap));
        assert!(clear_work_snapshot_at(state).unwrap());
        assert_eq!(load_work_snapshot_at(state).unwrap(), None);

        std::fs::write(&path, "{\"schema_version\": 42, \"uac_is_uac1\": false, \"gain\": \"Low\", \"game_mode\": \"Off\", \"eq_enabled\": false, \"active_preset_index\": 0, \"active_preset_name\": \"\"}").unwrap();
        assert_eq!(
            load_work_snapshot_at(state).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn capture_profile_from_status_maps_uac_eq_and_drc() {
        let mut st = sample_device_status(true, GainMode::High, true, 5);
        st.game_mode = GameMode::FpsStepSense;
        st.ns_process = Some(true);
        st.listen_switch = Some(false);
        st.ns_voice_mode = Some(VoiceMode::Male);
        st.fps_module_enable = Some(FpsModuleEnable {
            drc: true,
            fps: false,
            eq: false,
        });
        st.fps_drc_mode = Some(3);

        let p = capture_profile_from_status("  My/Gaming  ", &st).unwrap();
        assert_eq!(p.name, "MyGaming");
        assert_eq!(p.uac_mode, ProfileUacMode::Uac1);
        assert_eq!(p.gain, GainMode::High);
        assert_eq!(p.eq_mode, ProfileEqMode::HwPreset);
        assert_eq!(p.eq_slot, Some(5));
        assert!(p.ai_nr);
        assert!(!p.monitor_opt_in);
        assert_eq!(p.drc_level, Some(3));
        assert_eq!(p.voice_mode, VoiceMode::Male);
        assert_eq!(p.game_mode, GameMode::FpsStepSense);

        let st_uac2 = sample_device_status(false, GainMode::Low, false, 0);
        let p2 = capture_profile_from_status("Music", &st_uac2).unwrap();
        assert_eq!(p2.uac_mode, ProfileUacMode::Uac2);
        assert_eq!(p2.eq_mode, ProfileEqMode::Off);
        assert_eq!(p2.eq_slot, None);
        assert_eq!(p2.drc_level, None);
    }
}
