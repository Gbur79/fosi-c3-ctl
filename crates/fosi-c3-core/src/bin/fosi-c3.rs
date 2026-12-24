use fosi_c3_core::audio::{probe_alsa_c3, probe_pipewire, resolve_config_home, resolve_state_home};
use fosi_c3_core::doctor::{DoctorInput, Severity, evaluate_doctor, udev_rule_exists};
use fosi_c3_core::hid::{
    C3Client, HidError, LinuxHidTransport, ProbeOutcome, RuntimeLock, Transport, check_not_root,
    current_euid, discover_devices_at, probe_holders_and_status_checked, read_bounded, runtime_dir,
    select_single_device, write_stamp_atomic,
};
use fosi_c3_core::mic::{
    analyze_pcm_s16le_stereo, playback_s16le_stereo_ram, record_s16le_stereo_ram,
};
use fosi_c3_core::peq::{
    ApoFullProfile, detect_audio_plugins, format_apo, parse_apo_full, parse_apo_hw,
    safe_hardware_preamp_db, safe_import_preamp_db, worst_case_peak_boost_db,
};
use fosi_c3_core::pipewire_hygiene::{
    CommsClarityApplyOpts, UacSwitchPreview, WorkModeOptions, apply_music_hifi_mode_at,
    apply_profile_at, apply_work_call_comms_clarity_opts_at, apply_work_call_mode_opts_at,
    apply_work_call_mode_with_snapshot_at, enable_fosi_duplex_profile, preview_uac_switch_at,
    remove_pw_hybrid_peq_conf, restore_work_snapshot_with_comms_cleanup_at,
    set_game_mode_locked_at, stage_pipewire_unity, switch_uac_mode_safe_at, tune_pw_allowed_rates,
    write_pw_hybrid_peq_conf,
};
use fosi_c3_core::profiles::{
    LocalProfile, ProfileEqMode, ProfileUacMode, capture_profile_from_status, delete_profile,
    find_profile, load_profiles_at, load_work_snapshot_at, rename_profile, sanitize_profile_name,
    save_profiles_at, upsert_profile, validate_profile,
};
use fosi_c3_core::proto::{
    FPS_EQ_BANDS, FpsEqBand, FpsEqFilterType, FpsModuleEnable, GAME_CONFIG_COUNT, GainMode,
    GameMode, InputSource, UacMode, VoiceMode, VolumeAtten, fps_eq_layout, preset_display_name,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_AUTOEQ_BYTES: u64 = 65_536;
const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/65-fosi-c3-uaccess.rules";

struct GlobalFlags {
    json: bool,
    force: bool,
    dry_run: bool,
    allow_untested_fw: bool,
    device: Option<PathBuf>,
    record_hid: Option<PathBuf>,
    target: Option<String>,
    rest: Vec<String>,
}

fn parse_globals(args: &[String]) -> Result<GlobalFlags, String> {
    let mut json = false;
    let mut force = false;
    let mut dry_run = false;
    let mut allow_untested_fw = false;
    let mut device = None;
    let mut record_hid = None;
    let mut target = None;
    let mut rest = Vec::new();
    let mut i = 0usize;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--" => {
                if let Some(tail) = args.get(i + 1..) {
                    rest.extend(tail.iter().cloned());
                }
                break;
            }
            "--json" => json = true,
            "--force" => force = true,
            "--dry-run" => dry_run = true,
            "--allow-untested-fw" => allow_untested_fw = true,
            "--device" => {
                let next = args.get(i + 1).ok_or("missing path after --device")?;
                device = Some(PathBuf::from(next));
                i += 1;
            }
            "--record-hid" => {
                let next = args.get(i + 1).ok_or("missing path after --record-hid")?;
                record_hid = Some(PathBuf::from(next));
                i += 1;
            }
            "--target" => {
                let next = args.get(i + 1).ok_or("missing value after --target")?;
                target = Some(next.to_string());
                i += 1;
            }
            other => rest.push(other.to_string()),
        }
        i += 1;
    }
    Ok(GlobalFlags {
        json,
        force,
        dry_run,
        allow_untested_fw,
        device,
        record_hid,
        target,
        rest,
    })
}

fn open_client(
    override_dev: Option<&Path>,
) -> Result<(RuntimeLock, C3Client<LinuxHidTransport>), HidError> {
    let lock = RuntimeLock::acquire(&runtime_dir(), LOCK_TIMEOUT)?;
    let devs = discover_devices_at(Path::new("/sys/class/hidraw"));
    let chosen = select_single_device(&devs, override_dev)?;
    let transport = LinuxHidTransport::open(chosen)?;
    Ok((lock, C3Client::new(transport)))
}

fn format_help_text() -> String {
    format!(
        "fosi-c3 {} — Offline Rust controller & Audio Quality Advisor for Fosi Audio C3\n\
         \n\
         USAGE:\n\
         \x20 fosi-c3 [--json] [--device /dev/hidrawN] [--record-hid trace.jsonl] [--force] [--dry-run] [--allow-untested-fw] <COMMAND>\n\
         \n\
         COMMANDS:\n\
         \x20 status                         Show full hardware status\n\
         \x20 doctor                         Calls/Mic + Music/Hi-Fi Audio Quality Advisor\n\
         \x20 mic-check [--secs N] [--hear]  Record to RAM (no disk!) & diagnose mic quality\n\
         \x20 pipewire tune-rates            Generate 50-fosi-c3-rates.conf (44.1..384 kHz)\n\
         \x20 pipewire enable-duplex         Unhide UAC 1.0 mic via Analog Stereo Duplex profile\n\
         \x20 pipewire stage-unity           Safe unity staging (lowers HW first + readback)\n\
         \x20 vol [raw|XdB|mute|+N|-N]       Get or set CS43131 0.5 dB attenuation (0x00..0xAA, mute; `--` ok before -N)\n\
         \x20 panic                          Instant safe drop: Low Gain + -50.0 dB\n\
         \x20 gain [low|high|toggle]         Get or set amplifier gain stage\n\
         \x20 mute [on|off|toggle]           Get or set hardware MIC mute switch (177/178; output mute is `vol mute`)\n\
         \x20 led [on|off|toggle]            Get or set main LED\n\
         \x20 game [off|fps|spatial] [--dry-run]  Get or set gaming DSP mode (mutually exclusive with EQ)\n\
         \x20 uac [get]                      Show current UAC mode & mic availability\n\
         \x20 uac set <1|2> [--dry-run]      Safe UAC 1.0/2.0 switch (NO-HDMI-BLAST-001 guard)\n\
         \x20 mode <work [--snapshot] [--comms-clarity [--autoeq <file.txt>]] [--monitor|--no-monitor] [--drc 0..4]|restore|music>\n\
         \x20                                1-click Work/Call, Restore Previous, or Music/Hi-Fi mode\n\
         \x20 profile <list|add|save|apply|rename|delete>  Manage ~/.config/fosi-c3/profiles.toml\n\
         \x20 nr [on|off|toggle]             AI Noise Reduction (FW 193/194, UAC 1.0 only)\n\
         \x20 monitor [on|off|toggle]        Mic Monitor / Sidetone (FW 179/180, UAC 1.0 only)\n\
         \x20 voice [original|cartoon|female|male|monster]  Voice Change (FW 195/196, UAC 1.0 only)\n\
         \x20 drc [off|0..4]                 Blast Suppression DRC (FW 181/189, UAC 1.0 only, exp.)\n\
         \x20 input <usb|opt|coax> --yes     Write-only input switch (FW 176; cuts USB audio!)\n\
         \x20 fps-eq list|show|select|name|preamp|set-band  10-band FPS PEQ (FW 183..188, 198/199; slot 0=live)\n\
         \x20 game-cfg list|show <slot>      Inspect saved FW 1.6+ Game Configs (FW 201)\n\
         \x20 eq list                        List all presets + exact f64 clipping headroom audit\n\
         \x20 eq show [slot]                 Show all 8 bands of a preset (default: current)\n\
         \x20 eq enable [on|off|toggle]      Enable/disable hardware EQ\n\
         \x20 eq use <slot>                  Select & save active EQ preset slot\n\
         \x20 eq copy-safe <src> <dst>       Copy preset to RW slot with non-clipping preamp\n\
         \x20 eq import <dst> <file.txt>     Fail-closed AutoEQ/APO PK-only import into RW slot\n\
         \x20 eq import --target pw-hybrid <file.txt>  Export 10-band LSC/HSC/PK to PipeWire filter-chain\n\
         \x20 eq pw-disable                  Remove PipeWire 60-fosi-c3-peq.conf\n\
         \x20 eq export [slot]               Export preset in Equalizer APO format\n\
         \x20 dump-trace <file.jsonl>        Inspect a recorded HID Flight Recorder trace",
        fosi_c3_core::VERSION
    )
}

fn parse_step_magnitude(step: &str, arg: &str) -> Result<i16, String> {
    if step.is_empty() || !step.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid step '{arg}'"));
    }
    step.parse::<i16>()
        .map_err(|_| format!("invalid step '{arg}'"))
}

fn parse_vol_arg(arg: &str, cur: VolumeAtten) -> Result<VolumeAtten, String> {
    let lower = arg.trim().to_ascii_lowercase();
    if lower == "mute" || lower == "off" {
        return Ok(VolumeAtten::Mute);
    }
    if let Some(hex) = lower.strip_prefix("0x") {
        let raw = u8::from_str_radix(hex, 16).map_err(|_| format!("invalid hex volume '{arg}'"))?;
        return VolumeAtten::from_half_db_raw(raw).map_err(|e| e.to_string());
    }
    if let Some(db_str) = lower.strip_suffix("db") {
        let db = db_str
            .parse::<f64>()
            .map_err(|_| format!("invalid dB value '{arg}'"))?;
        return VolumeAtten::from_db(db).map_err(|e| e.to_string());
    }
    if let Some(step) = lower.strip_prefix('+') {
        let n = parse_step_magnitude(step, arg)?;
        return Ok(cur.step_louder(n));
    }
    if let Some(step) = lower.strip_prefix('-') {
        let n = parse_step_magnitude(step, arg)?;
        return Ok(cur.step_louder(-n));
    }
    let raw = lower
        .parse::<u8>()
        .map_err(|_| format!("invalid volume '{arg}'"))?;
    VolumeAtten::from_half_db_raw(raw).map_err(|e| e.to_string())
}

#[derive(Debug)]
enum RunError {
    Plain(Box<dyn std::error::Error>),
    JsonReported(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain(err) => write!(f, "{err}"),
            Self::JsonReported(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Plain(err) => Some(err.as_ref()),
            Self::JsonReported(_) => None,
        }
    }
}

fn format_json_error(command: &str, message: &str) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(&serde_json::json!({
        "ok": false,
        "command": command,
        "error": message,
    }))
}

fn emit_command_result(
    command: &str,
    json: bool,
    res: Result<String, String>,
) -> Result<(), RunError> {
    match res {
        Ok(out) => {
            println!("{out}");
            Ok(())
        }
        Err(err) if json => match format_json_error(command, &err) {
            Ok(payload) => {
                println!("{payload}");
                Err(RunError::JsonReported(err))
            }
            Err(ser_err) => Err(RunError::Plain(ser_err.into())),
        },
        Err(err) => Err(RunError::Plain(err.into())),
    }
}

fn supports_dry_run(rest: &[String]) -> bool {
    let cmd = rest.first().map(String::as_str).unwrap_or("");
    let arg1 = rest.get(1).map(String::as_str);
    match cmd {
        "vol" | "gain" | "mute" | "led" | "nr" | "monitor" | "voice" | "drc" => arg1.is_none(),
        "eq" => match arg1.unwrap_or("list") {
            "enable" => rest.get(2).is_none(),
            "use" => false,
            _ => true,
        },
        "fps-eq" => !matches!(
            arg1.unwrap_or("list"),
            "select" | "name" | "preamp" | "set-band"
        ),
        "panic" | "input" | "mic-check" => false,
        _ => true,
    }
}

fn parse_game_action(rest: &[String]) -> Result<Option<GameMode>, String> {
    if let Some(extra) = rest.get(2) {
        return Err(format!(
            "unexpected extra argument '{extra}' (usage: fosi-c3 game [off|fps|spatial])"
        ));
    }
    match rest.get(1).map(String::as_str) {
        None => Ok(None),
        Some("off") => Ok(Some(GameMode::Off)),
        Some("fps") => Ok(Some(GameMode::FpsStepSense)),
        Some("spatial" | "7.1") => Ok(Some(GameMode::Spatial71)),
        Some(other) => Err(format!("invalid game mode '{other}' (off|fps|spatial)")),
    }
}

fn format_game_get_out(cur: GameMode, json: bool) -> Result<String, String> {
    if json {
        serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "action": "game_get",
            "mode": cur.label(),
            "reenumerates_usb": cur.reenumerates_usb(),
        }))
        .map_err(|e| e.to_string())
    } else {
        Ok(cur.label().to_string())
    }
}

fn format_game_dry_run_out(
    cur: GameMode,
    next: GameMode,
    force: bool,
    json: bool,
) -> Result<String, String> {
    let reenum = cur.reenumerates_usb() || next.reenumerates_usb();
    let requires_force = reenum && !force;
    let note = if requires_force {
        " (re-enumerates USB; pass --force)"
    } else if reenum {
        " (re-enumerates USB)"
    } else {
        ""
    };
    let msg = format!(
        "DRY-RUN: would set game mode {} -> {}{note}",
        cur.label(),
        next.label()
    );
    if json {
        serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "dry_run": true,
            "action": "game_set",
            "current_mode": cur.label(),
            "target_mode": next.label(),
            "reenumerates_usb": reenum,
            "requires_force": requires_force,
            "message": msg,
        }))
        .map_err(|e| e.to_string())
    } else {
        Ok(msg)
    }
}

fn format_game_set_out(
    next: GameMode,
    reenum: bool,
    switched: bool,
    fallbacks_left_muted: &[u32],
    message: &str,
    json: bool,
) -> Result<String, String> {
    if json {
        serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "action": "game_set",
            "mode": next.label(),
            "reenumerates_usb": reenum,
            "switched": switched,
            "fallbacks_left_muted": fallbacks_left_muted,
            "message": message,
        }))
        .map_err(|e| e.to_string())
    } else {
        Ok(message.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UacAction {
    Get,
    Set { target_uac1: bool },
}

fn parse_uac_action(rest: &[String]) -> Result<UacAction, String> {
    match rest.get(1).map(String::as_str) {
        None | Some("get" | "status") => {
            if let Some(extra) = rest.get(2) {
                return Err(format!(
                    "unexpected extra argument '{extra}' (usage: fosi-c3 uac [get|set <1|2>])"
                ));
            }
            Ok(UacAction::Get)
        }
        Some("set") => {
            if let Some(extra) = rest.get(3) {
                return Err(format!(
                    "unexpected extra argument '{extra}' (usage: fosi-c3 uac set <1|2> [--dry-run])"
                ));
            }
            let target_uac1 = match rest.get(2).map(String::as_str) {
                Some("1" | "uac1" | "1.0") => true,
                Some("2" | "uac2" | "2.0") => false,
                _ => return Err("usage: fosi-c3 uac set <1|2> [--dry-run]".into()),
            };
            Ok(UacAction::Set { target_uac1 })
        }
        Some(other) => Err(format!("unknown uac subcommand '{other}' (get|set <1|2>)")),
    }
}

fn format_uac_get_out(
    cur: &UacMode,
    uac1_24bit: bool,
    modes: &[UacMode],
    json: bool,
) -> Result<String, String> {
    let is_uac1 = cur.is_uac1();
    let playback_cap = if is_uac1 {
        if uac1_24bit {
            "24-bit/48 kHz"
        } else {
            "16-bit/48 kHz"
        }
    } else {
        "32-bit/384 kHz + DSD"
    };
    if json {
        let available: Vec<serde_json::Value> = modes
            .iter()
            .map(|m| {
                serde_json::json!({
                    "index": m.index,
                    "name": m.name,
                    "display_name": m.display_name(),
                    "is_uac1": m.is_uac1(),
                })
            })
            .collect();
        return serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "action": "uac_get",
            "active": {
                "index": cur.index,
                "name": cur.name,
                "display_name": cur.display_name(),
                "is_uac1": is_uac1,
            },
            "mic_enabled": is_uac1,
            "playback_cap": playback_cap,
            "ota_enabled": !is_uac1,
            "available_modes": available,
        }))
        .map_err(|e| e.to_string());
    }
    let mut lines = vec![format!(
        "Active: {} (idx {})",
        cur.display_name(),
        cur.index
    )];
    if is_uac1 {
        lines.push(format!(
            "Mic/Effects: ENABLED | Playback: capped {playback_cap} | OTA: OFF"
        ));
    } else {
        lines.push(format!(
            "Mic/Effects: DISABLED in UAC 2.0 | Playback: up to {playback_cap} | OTA: ON"
        ));
    }
    if !modes.is_empty() {
        lines.push(format!(
            "Available: {}",
            modes
                .iter()
                .map(|m| format!("{}={}", m.index, m.display_name()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(lines.join("\n"))
}

fn format_uac_preview_out(p: &UacSwitchPreview, json: bool) -> Result<String, String> {
    let current_uac = if p.current_uac1 { "1.0" } else { "2.0" };
    let target_uac = if p.target_uac1 { "1.0" } else { "2.0" };
    let header = format!("DRY-RUN: UAC {current_uac} -> UAC {target_uac}");
    if json {
        let sinks: Vec<serde_json::Value> = p
            .sinks_to_mute
            .iter()
            .map(|(id, name, vol)| {
                serde_json::json!({
                    "id": id,
                    "name": name,
                    "volume": vol,
                })
            })
            .collect();
        return serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "dry_run": true,
            "action": "uac_set",
            "current_uac": current_uac,
            "target_uac": target_uac,
            "pw_card_name": p.pw_card_name,
            "sinks_to_mute": sinks,
            "message": header,
        }))
        .map_err(|e| e.to_string());
    }
    let mut lines = vec![
        header,
        format!(
            "PipeWire card: {}",
            p.pw_card_name.as_deref().unwrap_or("(not detected)")
        ),
    ];
    if p.sinks_to_mute.is_empty() {
        lines.push("Sinks to mute temporarily: (none unmuted)".to_string());
    } else {
        for (id, name, vol) in &p.sinks_to_mute {
            let v = vol
                .map(|x| format!("{:.0}%", x * 100.0))
                .unwrap_or_else(|| "?".into());
            lines.push(format!("Would mute sink {id}: {name} (vol {v})"));
        }
    }
    Ok(lines.join("\n"))
}

fn format_uac_set_out(
    target_uac1: bool,
    switched: bool,
    fallbacks_left_muted: &[u32],
    message: &str,
    json: bool,
) -> Result<String, String> {
    if json {
        serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "action": "uac_set",
            "target_uac": if target_uac1 { "1.0" } else { "2.0" },
            "switched": switched,
            "fallbacks_left_muted": fallbacks_left_muted,
            "message": message,
        }))
        .map_err(|e| e.to_string())
    } else {
        Ok(message.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipewireAction {
    TuneRates,
    EnableDuplex,
    StageUnity,
}

fn parse_pipewire_action(rest: &[String]) -> Result<PipewireAction, String> {
    let action = match rest.get(1).map(String::as_str).unwrap_or("") {
        "tune-rates" => PipewireAction::TuneRates,
        "enable-duplex" => PipewireAction::EnableDuplex,
        "stage-unity" => PipewireAction::StageUnity,
        other => {
            return Err(format!(
                "unknown pipewire subcommand '{other}' (tune-rates|enable-duplex|stage-unity)"
            ));
        }
    };
    if let Some(extra) = rest.get(2) {
        return Err(format!(
            "unexpected extra argument '{extra}' (usage: fosi-c3 pipewire <tune-rates|enable-duplex|stage-unity>)"
        ));
    }
    Ok(action)
}

fn format_pw_tune_rates_out(
    path: &Path,
    applied_live: bool,
    dry_run: bool,
    json: bool,
) -> Result<String, String> {
    let msg = if dry_run {
        format!(
            "DRY-RUN: would write {} and apply clock.allowed-rates live via pw-metadata",
            path.display()
        )
    } else if applied_live {
        format!(
            "Wrote {} and applied clock.allowed-rates live via pw-metadata (no restart needed).",
            path.display()
        )
    } else {
        format!(
            "Wrote {} (live pw-metadata update failed — restart PipeWire with `systemctl --user restart pipewire wireplumber`).",
            path.display()
        )
    };
    if json {
        serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "dry_run": dry_run,
            "action": "pipewire_tune_rates",
            "path": path.display().to_string(),
            "applied_live": if dry_run { false } else { applied_live },
            "message": msg,
        }))
        .map_err(|e| e.to_string())
    } else {
        Ok(msg)
    }
}

fn format_pw_enable_duplex_out(dry_run: bool, json: bool) -> Result<String, String> {
    let msg = if dry_run {
        "DRY-RUN: would switch C3 to output:analog-stereo+input:analog-stereo"
    } else {
        "Switched C3 PipeWire profile to Analog Stereo Duplex (UAC 1.0 mic enabled)."
    };
    if json {
        serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "dry_run": dry_run,
            "action": "pipewire_enable_duplex",
            "message": msg,
        }))
        .map_err(|e| e.to_string())
    } else {
        Ok(msg.to_string())
    }
}

fn format_pw_stage_unity_out(
    safe_vol: VolumeAtten,
    sink_id: Option<u32>,
    dry_run: bool,
    json: bool,
) -> Result<String, String> {
    let msg = if dry_run {
        format!("DRY-RUN: would lower C3 to {safe_vol} and set PipeWire sink {sink_id:?} to 100%")
    } else {
        format!(
            "Safe unity staged: C3 lowered & verified at {safe_vol}, PipeWire sink {sink_id:?} set to 100%."
        )
    };
    if json {
        serde_json::to_string_pretty(&serde_json::json!({
            "ok": true,
            "dry_run": dry_run,
            "action": "pipewire_stage_unity",
            "volume": safe_vol.to_string(),
            "volume_raw": safe_vol.to_wire_byte(),
            "sink_id": sink_id,
            "message": msg,
        }))
        .map_err(|e| e.to_string())
    } else {
        Ok(msg)
    }
}

fn handle_game(flags: &GlobalFlags) -> Result<String, String> {
    let target = parse_game_action(&flags.rest)?;
    let (lock, mut client) = open_client(flags.device.as_deref()).map_err(|e| e.to_string())?;
    let cur = client.game_mode().map_err(|e| e.to_string())?;
    let Some(next) = target else {
        return format_game_get_out(cur, flags.json);
    };
    if flags.dry_run {
        return format_game_dry_run_out(cur, next, flags.force, flags.json);
    }
    let crosses_spatial71 = cur.reenumerates_usb() || next.reenumerates_usb();
    if crosses_spatial71 && !flags.force {
        return Err("switching to/from 7.1 Spatial re-enumerates USB (pass --force)".into());
    }
    if crosses_spatial71 {
        drop(client);
        let out = set_game_mode_locked_at(
            &lock,
            &runtime_dir(),
            Path::new("/sys/class/hidraw"),
            next,
            flags.allow_untested_fw,
        )
        .map_err(|e| e.to_string())?;
        format_game_set_out(
            next,
            true,
            out.switched,
            &out.fallbacks_left_muted,
            &out.message,
            flags.json,
        )
    } else {
        client
            .set_game_mode(next, flags.allow_untested_fw)
            .map_err(|e| e.to_string())?;
        let _ = write_stamp_atomic(&runtime_dir(), "game");
        format_game_set_out(next, false, cur != next, &[], next.label(), flags.json)
    }
}

fn handle_uac(flags: &GlobalFlags) -> Result<String, String> {
    match parse_uac_action(&flags.rest)? {
        UacAction::Set { target_uac1 } => {
            if flags.dry_run {
                let p = preview_uac_switch_at(
                    &runtime_dir(),
                    Path::new("/sys/class/hidraw"),
                    target_uac1,
                )
                .map_err(|e| e.to_string())?;
                return format_uac_preview_out(&p, flags.json);
            }
            let out = switch_uac_mode_safe_at(
                &runtime_dir(),
                Path::new("/sys/class/hidraw"),
                target_uac1,
                flags.allow_untested_fw,
            )
            .map_err(|e| e.to_string())?;
            format_uac_set_out(
                target_uac1,
                out.switched,
                &out.fallbacks_left_muted,
                &out.message,
                flags.json,
            )
        }
        UacAction::Get => {
            let (_lock, mut client) =
                open_client(flags.device.as_deref()).map_err(|e| e.to_string())?;
            let fw = client.firmware_version().map_err(|e| e.to_string())?;
            let cur = client.current_uac_mode().map_err(|e| e.to_string())?;
            let modes = client.uac_mode_info().unwrap_or_default();
            format_uac_get_out(&cur, fw.supports_uac1_24bit(), &modes, flags.json)
        }
    }
}

fn run_cli(args: &[String]) -> Result<(), RunError> {
    let flags = parse_globals(args).map_err(|e| RunError::Plain(e.into()))?;
    let Some(cmd) = flags.rest.first().map(String::as_str) else {
        println!("{}", format_help_text());
        return Ok(());
    };
    if flags.dry_run && !supports_dry_run(&flags.rest) {
        return emit_command_result(
            cmd,
            flags.json,
            Err(format!(
                "--dry-run is not supported for '{cmd}'; no changes were made"
            )),
        );
    }
    match cmd {
        "game" => emit_command_result("game", flags.json, handle_game(&flags)),
        "uac" => emit_command_result("uac", flags.json, handle_uac(&flags)),
        "pipewire" => emit_command_result("pipewire", flags.json, handle_pipewire(&flags)),
        _ => run_with_flags(&flags, cmd).map_err(RunError::Plain),
    }
}

#[cfg(test)]
fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    run_cli(args).map_err(|e| Box::new(e) as Box<dyn std::error::Error>)
}

fn run_with_flags(flags: &GlobalFlags, cmd: &str) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        "-h" | "--help" | "help" => {
            println!("{}", format_help_text());
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("fosi-c3 {}", fosi_c3_core::VERSION);
            Ok(())
        }
        "status" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            let st = client.status()?;
            if let Some(p) = &flags.record_hid {
                client.recorder.dump_jsonl(p)?;
            }
            let hw = probe_alsa_c3(Path::new("/proc/asound")).and_then(|a| a.hw_params);
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                println!(
                    "Fosi Audio C3  {}  ({:04x}:{:04x}, FW {}{})",
                    st.device_path.display(),
                    st.vendor_id,
                    st.product_id,
                    st.firmware,
                    if st.write_certified {
                        ""
                    } else {
                        " [RO-UNTESTED]"
                    }
                );
                println!(
                    "  UAC Mode    : {} (idx {})",
                    st.uac_mode.display_name(),
                    st.uac_mode.index
                );
                println!(
                    "  Sample Rate : {} Hz (fmt={}) | Live ALSA: {}",
                    st.sample_format.rate_hz,
                    st.sample_format.format_code,
                    hw.map(|h| format!("{} {} Hz", h.format, h.rate_hz))
                        .unwrap_or_else(|| "idle".into())
                );
                println!("  Volume      : {}", st.volume);
                println!(
                    "  Mic Mute / Gain : {} / {}",
                    if st.muted { "MIC MUTED" } else { "mic live" },
                    st.gain.label()
                );
                println!("  Game Mode   : {}", st.game_mode.label());
                println!(
                    "  EQ          : {} | slot {} '{}' (preamp {} dB) | {} RO + {} RW",
                    if st.eq_enabled { "ON" } else { "OFF" },
                    st.active_preset.index,
                    st.active_preset.display_name(),
                    st.active_preset.preamp_db,
                    st.eq_count.predefined,
                    st.eq_count.custom_count()
                );
                println!(
                    "  LED         : {} ({}) rgb={:02x?}",
                    if st.led_enabled { "ON" } else { "OFF" },
                    st.led_info.name,
                    st.led_status.raw_rgb
                );
                if let Some(on) = st.ns_process {
                    println!("  AI NR       : {}", if on { "ON" } else { "OFF" });
                }
                if let Some(on) = st.listen_switch {
                    println!("  Monitor     : {}", if on { "ON" } else { "OFF" });
                }
                if let Some(vm) = st.ns_voice_mode {
                    println!("  Voice       : {}", vm.label());
                }
                if let Some(mod_en) = st.fps_module_enable {
                    let lvl = st
                        .fps_drc_mode
                        .map(|l| format!(" (lvl {l})"))
                        .unwrap_or_default();
                    println!(
                        "  Blast DRC   : {}{lvl} | FPS={}/PEQ10={}",
                        if mod_en.drc { "ON" } else { "OFF" },
                        if mod_en.fps { "ON" } else { "OFF" },
                        if mod_en.eq { "ON" } else { "OFF" },
                    );
                }
            }
            Ok(())
        }
        "doctor" => {
            let udev_ok = udev_rule_exists(Path::new(UDEV_RULE_PATH));
            let alsa = probe_alsa_c3(Path::new("/proc/asound"));
            let pw = probe_pipewire();
            let (st, bands, holders) = match probe_holders_and_status_checked(
                &runtime_dir(),
                LOCK_TIMEOUT,
                Path::new("/sys/class/hidraw"),
                Path::new("/proc"),
                flags.device.as_deref(),
            ) {
                ProbeOutcome::Ok {
                    status,
                    bands,
                    holders,
                } => (status.map(|b| *b), bands, holders),
                ProbeOutcome::LockBusy => {
                    return Err(
                        "device lock busy — retry after the active fosi-c3 operation completes"
                            .into(),
                    );
                }
                ProbeOutcome::Error(msg) => {
                    return Err(format!("device probe error: {msg}").into());
                }
            };
            let plugins = detect_audio_plugins();
            let report = evaluate_doctor(&DoctorInput {
                udev_rule_present: udev_ok,
                device_status: st.as_ref(),
                active_preset_bands: if bands.is_empty() { None } else { Some(&bands) },
                holders: &holders,
                alsa: alsa.as_ref(),
                pipewire: &pw,
                audio_plugins: Some(&plugins),
            });
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "=== Fosi Audio C3 Advisor — Calls/Mic: {} | Music/Hi-Fi: {} | Overall: {} ===",
                    report.calls_grade, report.music_grade, report.grade
                );
                for item in &report.items {
                    let tag = match item.severity {
                        Severity::Ok => "[OK]      ",
                        Severity::Notice => "[INFO]    ",
                        Severity::Warn => "[WARN]    ",
                        Severity::Critical => "[CRIT]    ",
                    };
                    println!("{tag} {}: {}", item.title, item.detail);
                    if let Some(hint) = &item.fix_hint {
                        println!("           -> {hint}");
                    }
                }
            }
            Ok(())
        }
        "panic" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            client.panic_safe_drop(flags.allow_untested_fw)?;
            let _ = write_stamp_atomic(&runtime_dir(), "panic");
            println!("PANIC DROP: Low Gain + -50.0 dB (0x64)");
            Ok(())
        }
        "vol" => {
            if let Some(extra) = flags.rest.get(2) {
                return Err(format!(
                    "unexpected extra argument '{extra}' (usage: fosi-c3 vol [raw|XdB|mute|+N|-N])"
                )
                .into());
            }
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            let cur = client.volume()?;
            if let Some(arg) = flags.rest.get(1) {
                let target = parse_vol_arg(arg, cur)?;
                let applied =
                    client.set_volume_checked(target, flags.force, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "vol");
                println!("{applied}");
            } else {
                println!("{cur}");
            }
            Ok(())
        }
        "gain" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            let cur = client.gain()?;
            if let Some(arg) = flags.rest.get(1) {
                let next = match arg.as_str() {
                    "low" => GainMode::Low,
                    "high" => GainMode::High,
                    "toggle" => {
                        if cur == GainMode::Low {
                            GainMode::High
                        } else {
                            GainMode::Low
                        }
                    }
                    other => return Err(format!("invalid gain '{other}' (low|high|toggle)").into()),
                };
                client.set_gain(next, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "gain");
                println!("{}", next.label());
            } else {
                println!("{}", cur.label());
            }
            Ok(())
        }
        "mute" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            let cur = client.mute()?;
            if let Some(arg) = flags.rest.get(1) {
                let next = match arg.as_str() {
                    "on" => true,
                    "off" => false,
                    "toggle" => !cur,
                    other => return Err(format!("invalid mute '{other}' (on|off|toggle)").into()),
                };
                client.set_mute(next, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "mute");
                println!("{}", if next { "on" } else { "off" });
            } else {
                println!("{}", if cur { "on" } else { "off" });
            }
            Ok(())
        }
        "led" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            let cur = client.led_enabled()?;
            if let Some(arg) = flags.rest.get(1) {
                let next = match arg.as_str() {
                    "on" => true,
                    "off" => false,
                    "toggle" => !cur,
                    other => return Err(format!("invalid led '{other}' (on|off|toggle)").into()),
                };
                client.set_led_enabled(next, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "led");
                println!("{}", if next { "on" } else { "off" });
            } else {
                println!("{}", if cur { "on" } else { "off" });
            }
            Ok(())
        }
        "mode" => match parse_mode_action(&flags.rest[1..])? {
            ModeAction::Work {
                opts,
                snapshot,
                comms_clarity,
                autoeq,
            } => {
                let stage1_autoeq = autoeq.as_deref().map(load_autoeq_profile).transpose()?;
                let autoeq_filters = stage1_autoeq.as_ref().map(|p| p.filters.len());
                let autoeq_preamp_db = stage1_autoeq.as_ref().and_then(|p| p.preamp_db);
                if flags.dry_run {
                    let msg = format_work_dry_run_msg(
                        snapshot,
                        comms_clarity,
                        opts,
                        autoeq.as_deref(),
                        stage1_autoeq.as_ref(),
                    );
                    if flags.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "dry_run": true,
                                "action": "mode_work",
                                "snapshot": snapshot,
                                "comms_clarity": comms_clarity,
                                "autoeq_file": autoeq.as_ref().map(|p| p.display().to_string()),
                                "autoeq_filters": autoeq_filters,
                                "autoeq_preamp_db": autoeq_preamp_db,
                                "message": msg,
                            }))?
                        );
                    } else {
                        println!("{msg}");
                    }
                    return Ok(());
                }
                let out = if comms_clarity {
                    let cfg_home = resolve_config_home()
                        .ok_or("no absolute XDG_CONFIG_HOME/HOME for 61-fosi-c3-comms.conf")?;
                    let state_home = if snapshot {
                        Some(
                            resolve_state_home()
                                .ok_or("no absolute XDG_STATE_HOME/HOME for work_snapshot.json")?,
                        )
                    } else {
                        None
                    };
                    apply_work_call_comms_clarity_opts_at(
                        &runtime_dir(),
                        &cfg_home,
                        Path::new("/sys/class/hidraw"),
                        CommsClarityApplyOpts {
                            snapshot_state_home: state_home.as_deref(),
                            override_dev: flags.device.as_deref(),
                            allow_untested_fw: flags.allow_untested_fw,
                            work_opts: opts,
                            stage1_autoeq,
                            autoeq_path: autoeq.as_deref(),
                        },
                    )?
                } else if snapshot {
                    let state_home = resolve_state_home()
                        .ok_or("no absolute XDG_STATE_HOME/HOME for work_snapshot.json")?;
                    apply_work_call_mode_with_snapshot_at(
                        &runtime_dir(),
                        &state_home,
                        Path::new("/sys/class/hidraw"),
                        flags.allow_untested_fw,
                        opts,
                    )?
                } else {
                    apply_work_call_mode_opts_at(
                        &runtime_dir(),
                        Path::new("/sys/class/hidraw"),
                        flags.allow_untested_fw,
                        opts,
                    )?
                };
                let full_msg = out.message.clone();
                if flags.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "action": "mode_work",
                            "switched": out.switched,
                            "fallbacks_left_muted": out.fallbacks_left_muted,
                            "autoeq_file": autoeq.as_ref().map(|p| p.display().to_string()),
                            "autoeq_filters": autoeq_filters,
                            "autoeq_preamp_db": autoeq_preamp_db,
                            "message": full_msg,
                        }))?
                    );
                } else {
                    println!("{full_msg}");
                }
                Ok(())
            }
            ModeAction::Restore => {
                let state_home = resolve_state_home()
                    .ok_or("no absolute XDG_STATE_HOME/HOME for work_snapshot.json")?;
                let cfg_home = resolve_config_home()
                    .ok_or("no absolute XDG_CONFIG_HOME/HOME for 61-fosi-c3-comms.conf")?;
                if flags.dry_run {
                    let has_snap = load_work_snapshot_at(&state_home)?.is_some();
                    let msg = if has_snap {
                        "DRY-RUN: would remove 61-fosi-c3-comms.conf before restoring work_snapshot.json (preserving Custom 1)"
                    } else {
                        "DRY-RUN: no work_snapshot.json found to restore"
                    };
                    if flags.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "dry_run": true,
                                "action": "mode_restore",
                                "has_snapshot": has_snap,
                                "message": msg,
                            }))?
                        );
                    } else {
                        println!("{msg}");
                    }
                    return Ok(());
                }
                let out = restore_work_snapshot_with_comms_cleanup_at(
                    &runtime_dir(),
                    &state_home,
                    &cfg_home,
                    Path::new("/sys/class/hidraw"),
                    flags.allow_untested_fw,
                )?;
                if flags.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "action": "mode_restore",
                            "switched": out.switched,
                            "fallbacks_left_muted": out.fallbacks_left_muted,
                            "message": out.message,
                        }))?
                    );
                } else {
                    println!("{}", out.message);
                }
                Ok(())
            }
            ModeAction::Music => {
                if flags.dry_run {
                    let msg = "DRY-RUN: mode music (UAC 2.0, Low Gain, HW EQ OFF; removes 61-fosi-c3-comms.conf if present)";
                    if flags.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "dry_run": true,
                                "action": "mode_music",
                                "message": msg,
                            }))?
                        );
                    } else {
                        println!("{msg}");
                    }
                    return Ok(());
                }
                let cfg_home = resolve_config_home()
                    .ok_or("no absolute XDG_CONFIG_HOME/HOME for 61-fosi-c3-comms.conf")?;
                let out = apply_music_hifi_mode_at(
                    &runtime_dir(),
                    &cfg_home,
                    Path::new("/sys/class/hidraw"),
                    flags.allow_untested_fw,
                )?;
                if flags.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "action": "mode_music",
                            "switched": out.switched,
                            "fallbacks_left_muted": out.fallbacks_left_muted,
                            "message": out.message,
                        }))?
                    );
                } else {
                    println!("{}", out.message);
                }
                Ok(())
            }
        },
        "profile" => {
            let cfg_home = resolve_config_home()
                .ok_or("no absolute XDG_CONFIG_HOME/HOME for profiles.toml")?;
            let output = handle_profile_cmd(flags, &cfg_home)?;
            println!("{output}");
            Ok(())
        }
        "nr" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            if let Some(arg) = flags.rest.get(1) {
                let next = match arg.as_str() {
                    "on" => true,
                    "off" => false,
                    "toggle" => !client.ns_process()?,
                    _ => return Err("usage: fosi-c3 nr [on|off|toggle]".into()),
                };
                let applied = client.set_ns_process(next, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "nr");
                println!("{}", if applied { "on" } else { "off" });
            } else {
                let cur = client.ns_process()?;
                println!("{}", if cur { "on" } else { "off" });
            }
            Ok(())
        }
        "monitor" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            if let Some(arg) = flags.rest.get(1) {
                let cur = client.listen_switch()?;
                let next = resolve_toggle_arg(arg, cur, "usage: fosi-c3 monitor [on|off|toggle]")?;
                let applied = client.set_listen_switch(next, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "monitor");
                println!("{}", if applied { "on" } else { "off" });
            } else {
                let cur = client.listen_switch()?;
                println!("{}", if cur { "on" } else { "off" });
            }
            Ok(())
        }
        "voice" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            if let Some(arg) = flags.rest.get(1) {
                let mode = parse_voice_mode(arg)?;
                let applied = client.set_ns_voice_mode(mode, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "voice");
                println!("{}", applied.label());
            } else {
                let cur = client.ns_voice_mode()?;
                println!("{}", cur.label());
            }
            Ok(())
        }
        "drc" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            match flags.rest.get(1).map(String::as_str) {
                None => {
                    let mod_en = client.fps_module_enable()?;
                    let lvl = client.fps_drc_mode()?;
                    println!(
                        "drc={} level={lvl} (fps={} peq10={})",
                        if mod_en.drc { "on" } else { "off" },
                        if mod_en.fps { "on" } else { "off" },
                        if mod_en.eq { "on" } else { "off" },
                    );
                }
                Some("off") => {
                    let cur = client.fps_module_enable()?;
                    let next = drc_module_state(cur, false);
                    let applied = client.set_fps_module_enable(next, flags.allow_untested_fw)?;
                    let _ = write_stamp_atomic(&runtime_dir(), "drc");
                    println!("drc={}", if applied.drc { "on" } else { "off" });
                }
                Some(raw) => {
                    let lvl: u8 = raw.parse().map_err(|_| "usage: fosi-c3 drc [off|0..4]")?;
                    let cur = client.fps_module_enable()?;
                    let applied_lvl = client.set_fps_drc_mode(lvl, flags.allow_untested_fw)?;
                    let applied = client.set_fps_module_enable(
                        drc_module_state(cur, true),
                        flags.allow_untested_fw,
                    )?;
                    let _ = write_stamp_atomic(&runtime_dir(), "drc");
                    println!(
                        "drc={} level={applied_lvl} (exp.)",
                        if applied.drc { "on" } else { "off" }
                    );
                }
            }
            Ok(())
        }
        "input" => {
            let src_arg = flags
                .rest
                .get(1)
                .ok_or("usage: fosi-c3 input <usb|opt|coax> --yes")?;
            let src = parse_input_source(src_arg)?;
            require_input_confirm(&flags.rest[2..])?;
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            client.set_input_source(src, flags.allow_untested_fw)?;
            println!("sent input={}", src.label());
            Ok(())
        }
        "fps-eq" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            let out = handle_fps_eq_with(&mut client, &flags.rest[1..], flags.allow_untested_fw)?;
            print!("{out}");
            Ok(())
        }
        "game-cfg" => {
            let (_lock, mut client) = open_client(flags.device.as_deref())?;
            let out = handle_game_cfg_with(&mut client, &flags.rest[1..])?;
            print!("{out}");
            Ok(())
        }
        "eq" => handle_eq(flags),
        "mic-check" => handle_mic_check(flags),
        "dump-trace" => {
            use std::io::Write as _;
            let path = flags.rest.get(1).ok_or("missing <file.jsonl> path")?;
            let events = fosi_c3_core::flight::load_trace_jsonl(Path::new(path))?;
            let mut out = std::io::stdout().lock();
            if flags.json {
                let json = serde_json::to_string_pretty(&events)?;
                if let Err(e) = writeln!(out, "{json}")
                    && e.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(e.into());
                }
            } else {
                for ev in &events {
                    if let Err(e) = writeln!(
                        out,
                        "#{:04} {:?} cmd={:?} [{}] {}",
                        ev.seq, ev.kind, ev.cmd, ev.hex, ev.note
                    ) {
                        if e.kind() == std::io::ErrorKind::BrokenPipe {
                            break;
                        }
                        return Err(e.into());
                    }
                }
            }
            Ok(())
        }
        other => Err(format!("unknown command '{other}' (try `fosi-c3 --help`)").into()),
    }
}

fn handle_mic_check(flags: &GlobalFlags) -> Result<(), Box<dyn std::error::Error>> {
    let mut secs = 3u64;
    let mut hear = false;
    let mut i = 1usize;
    while i < flags.rest.len() {
        match flags.rest[i].as_str() {
            "--hear" => hear = true,
            "--secs" => {
                let v = flags
                    .rest
                    .get(i + 1)
                    .ok_or("missing seconds after --secs")?;
                secs = v.parse::<u64>()?;
                i += 1;
            }
            other => return Err(format!("unknown mic-check arg '{other}'").into()),
        }
        i += 1;
    }
    if !flags.json {
        eprintln!("Recording {secs}s from default PipeWire mic into RAM (speak normally)...");
    }
    let samples = record_s16le_stereo_ram(secs, 48_000)?;
    let report = analyze_pcm_s16le_stereo(&samples, 48_000);
    if flags.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Mic Check Verdict: {:?} — {}",
            report.verdict, report.summary
        );
        println!(
            "  Left  : peak {:5.1} dBFS | rms {:5.1} dBFS",
            report.peak_dbfs_left, report.rms_dbfs_left
        );
        println!(
            "  Right : peak {:5.1} dBFS | rms {:5.1} dBFS | imbalance {:.1} dB | clips {}",
            report.peak_dbfs_right,
            report.rms_dbfs_right,
            report.channel_imbalance_db,
            report.clip_samples
        );
        if let Some(adv) = &report.advice {
            println!("  -> {adv}");
        }
    }
    if hear && !samples.is_empty() {
        if !flags.json {
            eprintln!("Playing back recording so you hear what meeting participants hear...");
        }
        playback_s16le_stereo_ram(&samples, 48_000)?;
    }
    Ok(())
}

fn handle_pipewire(flags: &GlobalFlags) -> Result<String, String> {
    match parse_pipewire_action(&flags.rest)? {
        PipewireAction::TuneRates => {
            let (path, applied_live) =
                tune_pw_allowed_rates(flags.dry_run).map_err(|e| e.to_string())?;
            format_pw_tune_rates_out(&path, applied_live, flags.dry_run, flags.json)
        }
        PipewireAction::EnableDuplex => {
            if !flags.dry_run {
                enable_fosi_duplex_profile().map_err(|e| e.to_string())?;
                let _ = write_stamp_atomic(&runtime_dir(), "pw_duplex");
            }
            format_pw_enable_duplex_out(flags.dry_run, flags.json)
        }
        PipewireAction::StageUnity => {
            let (_lock, mut client) =
                open_client(flags.device.as_deref()).map_err(|e| e.to_string())?;
            let (safe_vol, sink_id) =
                stage_pipewire_unity(&mut client, flags.dry_run, flags.allow_untested_fw)
                    .map_err(|e| e.to_string())?;
            if !flags.dry_run {
                let _ = write_stamp_atomic(&runtime_dir(), "stage_unity");
            }
            format_pw_stage_unity_out(safe_vol, sink_id, flags.dry_run, flags.json)
        }
    }
}

fn parse_voice_mode(raw: &str) -> Result<VoiceMode, String> {
    match raw.to_ascii_lowercase().as_str() {
        "0" | "original" | "orig" | "off" => Ok(VoiceMode::Original),
        "1" | "cartoon" => Ok(VoiceMode::Cartoon),
        "2" | "female" => Ok(VoiceMode::Female),
        "3" | "male" => Ok(VoiceMode::Male),
        "4" | "monster" => Ok(VoiceMode::Monster),
        other => Err(format!(
            "invalid voice mode '{other}' (original|cartoon|female|male|monster)"
        )),
    }
}

fn parse_input_source(raw: &str) -> Result<InputSource, String> {
    match raw.to_ascii_lowercase().as_str() {
        "usb" | "0" => Ok(InputSource::Usb),
        "opt" | "optical" | "1" => Ok(InputSource::Opt),
        "coax" | "coa" | "coaxial" | "2" => Ok(InputSource::Coax),
        other => Err(format!("invalid input source '{other}' (usb|opt|coax)")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkCliArgs {
    opts: WorkModeOptions,
    snapshot: bool,
    comms_clarity: bool,
    autoeq: Option<PathBuf>,
}

fn read_apo_file_bounded(path: &Path, label: &str) -> Result<String, String> {
    let raw = read_bounded(path, MAX_AUTOEQ_BYTES + 1)
        .map_err(|e| format!("failed to read {label} '{}': {e}", path.display()))?;
    if raw.len() as u64 > MAX_AUTOEQ_BYTES {
        return Err(format!(
            "{label} '{}' exceeds max size ({MAX_AUTOEQ_BYTES} bytes)",
            path.display()
        ));
    }
    Ok(raw)
}

fn load_autoeq_profile(path: &Path) -> Result<ApoFullProfile, String> {
    let raw = read_apo_file_bounded(path, "--autoeq")?;
    let prof =
        parse_apo_full(&raw).map_err(|e| format!("invalid --autoeq '{}': {e}", path.display()))?;
    if prof.filters.is_empty() {
        return Err(format!(
            "invalid --autoeq '{}': no active filters found",
            path.display()
        ));
    }
    Ok(prof)
}

fn format_work_dry_run_msg(
    snapshot: bool,
    comms_clarity: bool,
    opts: WorkModeOptions,
    autoeq_path: Option<&Path>,
    stage1_autoeq: Option<&ApoFullProfile>,
) -> String {
    let autoeq_note = match (autoeq_path, stage1_autoeq) {
        (Some(path), Some(prof)) => {
            let preamp = prof
                .preamp_db
                .map(|v| format!("{v:.2} dB"))
                .unwrap_or_else(|| "auto".to_string());
            format!(
                ", autoeq={} [{} filters, preamp {preamp}]",
                path.display(),
                prof.filters.len()
            )
        }
        _ => String::new(),
    };
    format!(
        "DRY-RUN: mode work (snapshot={snapshot}, comms_clarity={comms_clarity}, monitor={:?}, drc={:?}{autoeq_note})",
        opts.monitor, opts.drc_level
    )
}

fn parse_work_mode_args_ext(args: &[String]) -> Result<WorkCliArgs, String> {
    let mut parsed = WorkCliArgs {
        opts: WorkModeOptions::default(),
        snapshot: false,
        comms_clarity: false,
        autoeq: None,
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--monitor" => parsed.opts.monitor = Some(true),
            "--no-monitor" => parsed.opts.monitor = Some(false),
            "--snapshot" => parsed.snapshot = true,
            "--comms-clarity" => parsed.comms_clarity = true,
            "--autoeq" => {
                let val = it.next().ok_or("missing path for --autoeq <file.txt>")?;
                if val.trim().is_empty() {
                    return Err("empty path for --autoeq <file.txt>".to_string());
                }
                parsed.autoeq = Some(PathBuf::from(val));
            }
            "--drc" => {
                let val = it.next().ok_or("missing level for --drc (expected 0..4)")?;
                let lvl: u8 = val
                    .parse()
                    .map_err(|_| format!("invalid --drc level '{val}' (expected 0..4)"))?;
                if lvl > 4 {
                    return Err(format!("invalid --drc level '{val}' (expected 0..4)"));
                }
                parsed.opts.drc_level = Some(lvl);
            }
            other => {
                return Err(format!(
                    "unknown mode work option '{other}' (--snapshot|--comms-clarity|--autoeq <file.txt>|--monitor|--no-monitor|--drc <0..4>)"
                ));
            }
        }
    }
    if parsed.autoeq.is_some() && !parsed.comms_clarity {
        return Err("--autoeq requires --comms-clarity".to_string());
    }
    Ok(parsed)
}

#[cfg(test)]
fn parse_work_mode_args(args: &[String]) -> Result<WorkModeOptions, String> {
    Ok(parse_work_mode_args_ext(args)?.opts)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModeAction {
    Work {
        opts: WorkModeOptions,
        snapshot: bool,
        comms_clarity: bool,
        autoeq: Option<PathBuf>,
    },
    Restore,
    Music,
}

fn parse_mode_action(args: &[String]) -> Result<ModeAction, String> {
    match args.first().map(String::as_str) {
        Some("work" | "call" | "calls") => {
            let w = parse_work_mode_args_ext(&args[1..])?;
            Ok(ModeAction::Work {
                opts: w.opts,
                snapshot: w.snapshot,
                comms_clarity: w.comms_clarity,
                autoeq: w.autoeq,
            })
        }
        Some("restore") => Ok(ModeAction::Restore),
        Some("music" | "hifi" | "hi-fi") => Ok(ModeAction::Music),
        _ => Err(
            "usage: fosi-c3 mode <work [--snapshot] [--comms-clarity [--autoeq <file.txt>]] [--monitor|--no-monitor] [--drc 0..4]|restore|music>"
                .into(),
        ),
    }
}

fn parse_profile_eq_mode(raw: &str) -> Result<ProfileEqMode, String> {
    match raw.to_ascii_lowercase().as_str() {
        "off" | "none" => Ok(ProfileEqMode::Off),
        "hw" | "hw_preset" | "preset" => Ok(ProfileEqMode::HwPreset),
        "pw" | "pw-hybrid" | "pw_hybrid" | "hybrid" => Ok(ProfileEqMode::PwHybrid),
        "comms" | "comms-clarity" | "comms_clarity" => Ok(ProfileEqMode::CommsClarity),
        other => Err(format!(
            "invalid --eq mode '{other}' (off|hw|pw-hybrid|comms)"
        )),
    }
}

fn parse_profile_add_args(name: &str, args: &[String]) -> Result<LocalProfile, String> {
    let clean_name = sanitize_profile_name(name).map_err(|e| e.to_string())?;
    let mut profile = LocalProfile {
        name: clean_name,
        uac_mode: ProfileUacMode::Uac2,
        gain: GainMode::Low,
        eq_mode: ProfileEqMode::Off,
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
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--uac" => {
                let v = it.next().ok_or("missing value after --uac (1|2)")?;
                profile.uac_mode = match v.as_str() {
                    "1" | "1.0" => ProfileUacMode::Uac1,
                    "2" | "2.0" => ProfileUacMode::Uac2,
                    other => return Err(format!("invalid --uac '{other}' (1|2)")),
                };
            }
            "--gain" => {
                let v = it.next().ok_or("missing value after --gain (low|high)")?;
                profile.gain = match v.to_ascii_lowercase().as_str() {
                    "low" => GainMode::Low,
                    "high" => GainMode::High,
                    other => return Err(format!("invalid --gain '{other}' (low|high)")),
                };
            }
            "--eq" => {
                let v = it
                    .next()
                    .ok_or("missing value after --eq (off|hw|pw-hybrid|comms)")?;
                profile.eq_mode = parse_profile_eq_mode(v)?;
            }
            "--slot" => {
                let v = it.next().ok_or("missing value after --slot")?;
                profile.eq_slot = Some(
                    v.parse::<u8>()
                        .map_err(|_| format!("invalid --slot '{v}'"))?,
                );
            }
            "--headphone" => {
                let v = it.next().ok_or("missing query after --headphone")?;
                profile.headphone_model = Some(v.to_string());
            }
            "--ai-nr" => profile.ai_nr = true,
            "--monitor" => profile.monitor_opt_in = true,
            "--drc" => {
                let v = it.next().ok_or("missing level after --drc (0..4)")?;
                profile.drc_level = Some(
                    v.parse::<u8>()
                        .map_err(|_| format!("invalid --drc '{v}' (0..4)"))?,
                );
            }
            "--voice" => {
                let v = it.next().ok_or("missing mode after --voice")?;
                profile.voice_mode = parse_voice_mode(v)?;
            }
            "--compressor" => profile.comms_compressor = true,
            "--mic-mono" => profile.mic_mono = true,
            "--mic-hpf" => {
                let v = it.next().ok_or("missing Hz after --mic-hpf (80..100)")?;
                profile.mic_hpf_hz = Some(
                    v.parse::<u16>()
                        .map_err(|_| format!("invalid --mic-hpf '{v}' (80..100)"))?,
                );
            }
            other => return Err(format!("unknown profile add option '{other}'")),
        }
    }
    validate_profile(&profile).map_err(|e| e.to_string())?;
    Ok(profile)
}

fn format_profile_summary(p: &LocalProfile) -> String {
    let uac = if p.uac_mode.is_uac1() {
        "UAC 1.0"
    } else {
        "UAC 2.0"
    };
    let eq = match p.eq_mode {
        ProfileEqMode::Off => "EQ Off".to_string(),
        ProfileEqMode::HwPreset => format!(
            "HW EQ slot {}",
            p.eq_slot
                .map(|s| s.to_string())
                .unwrap_or_else(|| "current".into())
        ),
        ProfileEqMode::PwHybrid => "PW Hybrid".to_string(),
        ProfileEqMode::CommsClarity => "Comms Clarity".to_string(),
    };
    format!("{} — {uac}, {} Gain, {eq}", p.name, p.gain.label())
}

fn handle_profile_cmd_at(
    rest: &[String],
    cfg_home: &Path,
    json: bool,
    dry_run: bool,
) -> Result<String, String> {
    let mut file = load_profiles_at(cfg_home).map_err(|e| e.to_string())?;
    match rest.first().map(String::as_str) {
        Some("list") | None => {
            if json {
                return serde_json::to_string_pretty(&file).map_err(|e| e.to_string());
            }
            if file.profiles.is_empty() {
                return Ok("No saved profiles yet (use `fosi-c3 profile add|save <name>`).".into());
            }
            Ok(file
                .profiles
                .iter()
                .map(format_profile_summary)
                .collect::<Vec<_>>()
                .join("\n"))
        }
        Some("add") => {
            let name = rest
                .get(1)
                .ok_or("usage: fosi-c3 profile add <name> [flags]")?;
            let profile = parse_profile_add_args(name, &rest[2..])?;
            upsert_profile(&mut file, profile.clone()).map_err(|e| e.to_string())?;
            if !dry_run {
                save_profiles_at(cfg_home, &file).map_err(|e| e.to_string())?;
            }
            if json {
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": dry_run,
                    "action": "add",
                    "profile": profile,
                }))
                .map_err(|e| e.to_string())
            } else {
                let prefix = if dry_run {
                    "DRY-RUN: would save"
                } else {
                    "Saved"
                };
                Ok(format!(
                    "{prefix} profile: {}",
                    format_profile_summary(&profile)
                ))
            }
        }
        Some("rename") => {
            let old_name = rest
                .get(1)
                .ok_or("usage: fosi-c3 profile rename <old> <new>")?;
            let new_name = rest
                .get(2)
                .ok_or("usage: fosi-c3 profile rename <old> <new>")?;
            let clean_new =
                rename_profile(&mut file, old_name, new_name).map_err(|e| e.to_string())?;
            if !dry_run {
                save_profiles_at(cfg_home, &file).map_err(|e| e.to_string())?;
            }
            if json {
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": dry_run,
                    "action": "rename",
                    "old": old_name,
                    "new": clean_new,
                }))
                .map_err(|e| e.to_string())
            } else {
                let prefix = if dry_run {
                    "DRY-RUN: would rename"
                } else {
                    "Renamed"
                };
                Ok(format!("{prefix} '{old_name}' -> '{clean_new}'"))
            }
        }
        Some("delete" | "rm") => {
            let name = rest.get(1).ok_or("usage: fosi-c3 profile delete <name>")?;
            if !delete_profile(&mut file, name) {
                return Err(format!("profile '{name}' not found"));
            }
            if !dry_run {
                save_profiles_at(cfg_home, &file).map_err(|e| e.to_string())?;
            }
            if json {
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": dry_run,
                    "action": "delete",
                    "name": name,
                }))
                .map_err(|e| e.to_string())
            } else {
                let prefix = if dry_run {
                    "DRY-RUN: would delete"
                } else {
                    "Deleted"
                };
                Ok(format!("{prefix} profile '{name}'"))
            }
        }
        Some(other) => Err(format!(
            "unknown profile subcommand '{other}' (list|add|save|apply|rename|delete)"
        )),
    }
}

fn handle_profile_cmd(flags: &GlobalFlags, cfg_home: &Path) -> Result<String, String> {
    let rest = &flags.rest[1..];
    match rest.first().map(String::as_str) {
        Some("save") => {
            let name = rest.get(1).ok_or("usage: fosi-c3 profile save <name>")?;
            let (_lock, mut client) =
                open_client(flags.device.as_deref()).map_err(|e| e.to_string())?;
            let st = client.status().map_err(|e| e.to_string())?;
            let profile = capture_profile_from_status(name, &st).map_err(|e| e.to_string())?;
            let mut file = load_profiles_at(cfg_home).map_err(|e| e.to_string())?;
            upsert_profile(&mut file, profile.clone()).map_err(|e| e.to_string())?;
            if !flags.dry_run {
                save_profiles_at(cfg_home, &file).map_err(|e| e.to_string())?;
            }
            if flags.json {
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": flags.dry_run,
                    "action": "save",
                    "profile": profile,
                }))
                .map_err(|e| e.to_string())
            } else {
                let prefix = if flags.dry_run {
                    "DRY-RUN: would save"
                } else {
                    "Saved"
                };
                Ok(format!("{prefix} current state as '{}'", profile.name))
            }
        }
        Some("apply") => {
            let name = rest.get(1).ok_or("usage: fosi-c3 profile apply <name>")?;
            let file = load_profiles_at(cfg_home).map_err(|e| e.to_string())?;
            let profile = find_profile(&file, name)
                .ok_or_else(|| format!("profile '{name}' not found"))?
                .clone();
            if flags.dry_run {
                let msg = format!("DRY-RUN: would apply {}", format_profile_summary(&profile));
                if flags.json {
                    return serde_json::to_string_pretty(&serde_json::json!({
                        "dry_run": true,
                        "action": "apply",
                        "profile": profile,
                        "message": msg,
                    }))
                    .map_err(|e| e.to_string());
                }
                return Ok(msg);
            }
            let out = apply_profile_at(
                &runtime_dir(),
                cfg_home,
                Path::new("/sys/class/hidraw"),
                &profile,
                flags.allow_untested_fw,
            )
            .map_err(|e| e.to_string())?;
            if flags.json {
                serde_json::to_string_pretty(&serde_json::json!({
                    "action": "apply",
                    "switched": out.switched,
                    "fallbacks_left_muted": out.fallbacks_left_muted,
                    "message": out.message,
                }))
                .map_err(|e| e.to_string())
            } else {
                Ok(out.message)
            }
        }
        _ => handle_profile_cmd_at(rest, cfg_home, flags.json, flags.dry_run),
    }
}

fn resolve_toggle_arg(arg: &str, cur: bool, usage: &str) -> Result<bool, String> {
    match arg {
        "on" => Ok(true),
        "off" => Ok(false),
        "toggle" => Ok(!cur),
        _ => Err(usage.into()),
    }
}

const fn drc_module_state(cur: FpsModuleEnable, enable: bool) -> FpsModuleEnable {
    FpsModuleEnable { drc: enable, ..cur }
}

fn has_yes_flag(args: &[String]) -> bool {
    args.iter().any(|a| a == "--yes")
}

fn require_input_confirm(args: &[String]) -> Result<(), &'static str> {
    if has_yes_flag(args) {
        Ok(())
    } else {
        Err("input switch (FW 176) is write-only and may cut USB audio; re-run with --yes")
    }
}

fn format_fps_eq_list_line(
    slot: u8,
    active: u8,
    predefined_start: u8,
    raw_name: &str,
    pre_gain: f32,
) -> String {
    let kind = if slot < predefined_start { "RW" } else { "RO" };
    let mark = if slot == active { "*" } else { " " };
    format!(
        "{mark}[{slot:2}] ({kind}) {:<20} pre_gain={pre_gain:+.2} dB",
        preset_display_name(raw_name)
    )
}

fn parse_fps_filter_type(raw: &str) -> Result<FpsEqFilterType, String> {
    match raw.to_ascii_lowercase().as_str() {
        "0" | "pk" | "peaking" => Ok(FpsEqFilterType::Peaking),
        "1" | "ls" | "lowshelf" => Ok(FpsEqFilterType::LowShelf),
        "2" | "hs" | "highshelf" => Ok(FpsEqFilterType::HighShelf),
        "3" | "t3" => Ok(FpsEqFilterType::Other(3)),
        "4" | "t4" => Ok(FpsEqFilterType::Other(4)),
        "5" | "t5" => Ok(FpsEqFilterType::Other(5)),
        "6" | "t6" => Ok(FpsEqFilterType::Other(6)),
        other => Err(format!(
            "invalid FPS filter type '{other}' (pk|ls|hs|3|4|5|6)"
        )),
    }
}

fn handle_game_cfg_with<T: Transport>(
    client: &mut C3Client<T>,
    args: &[String],
) -> Result<String, Box<dyn std::error::Error>> {
    use std::fmt::Write as _;
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let fw = client.firmware_version()?;
    if !fw.supports_game_config_v16() {
        return Err(format!("Game Configs require FW >= 1.6 (found {fw})").into());
    }
    let uac = client.current_uac_mode()?;
    if !uac.is_uac1() {
        return Err("Game Config reads require UAC 1.0; switch to UAC 1.0 first".into());
    }
    let mut out = String::new();
    match sub {
        "list" => {
            for slot in 0..GAME_CONFIG_COUNT {
                let cfg = client.game_config(slot)?;
                if !cfg.is_empty() {
                    let _ = writeln!(
                        out,
                        "[{slot:2}] mode={} fps={} drc={}(lvl {}) eq={} tag='{}' desc='{}'",
                        cfg.game_mode_raw,
                        if cfg.fps_en { "ON" } else { "OFF" },
                        if cfg.drc_en { "ON" } else { "OFF" },
                        cfg.drc_level,
                        if cfg.eq_en { "ON" } else { "OFF" },
                        cfg.tag,
                        cfg.desc
                    );
                }
            }
            if out.is_empty() {
                let _ = writeln!(out, "(all {GAME_CONFIG_COUNT} Game Config slots empty)");
            }
            Ok(out)
        }
        "show" => {
            let slot: u8 = args
                .get(1)
                .ok_or("usage: fosi-c3 game-cfg show <slot>")?
                .parse()
                .map_err(|_| "usage: fosi-c3 game-cfg show <slot>")?;
            let cfg = client.game_config(slot)?;
            let _ = writeln!(
                out,
                "Game Config [{slot}]: mode={} rsvd={} fps={} drc={}(lvl {}) eq={} tag='{}' desc='{}'",
                cfg.game_mode_raw,
                cfg.reserved,
                if cfg.fps_en { "ON" } else { "OFF" },
                if cfg.drc_en { "ON" } else { "OFF" },
                cfg.drc_level,
                if cfg.eq_en { "ON" } else { "OFF" },
                cfg.tag,
                cfg.desc
            );
            Ok(out)
        }
        _ => Err("usage: fosi-c3 game-cfg <list|show <slot>>".into()),
    }
}

fn handle_fps_eq_with<T: Transport>(
    client: &mut C3Client<T>,
    args: &[String],
    allow_untested_fw: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    use std::fmt::Write as _;
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let fw = client.firmware_version()?;
    let layout = fps_eq_layout(fw)
        .ok_or_else(|| format!("10-band FPS PEQ requires FW >= 1.5 (found {fw})"))?;
    let uac = client.current_uac_mode()?;
    if !uac.is_uac1() {
        return Err(
            "10-band FPS PEQ reads return zeros in UAC 2.0; switch to UAC 1.0 first".into(),
        );
    }
    let mut out = String::new();
    match sub {
        "list" => {
            let active = client.fps_eq_mode()?;
            let _ = writeln!(
                out,
                "FPS PEQ active slot: {active} | Slots: {} ({} RW + {} RO)",
                layout.total_count,
                layout.custom_count,
                layout.total_count - layout.custom_count
            );
            for slot in 0..layout.total_count {
                let raw = client.fps_eq_mode_name(slot)?;
                let pg = client.fps_eq_pre_gain(slot)?;
                let _ = writeln!(
                    out,
                    "{}",
                    format_fps_eq_list_line(slot, active, layout.predefined_start, &raw, pg)
                );
            }
            Ok(out)
        }
        "show" => {
            let slot: u8 = args
                .get(1)
                .ok_or("usage: fosi-c3 fps-eq show <slot>")?
                .parse()
                .map_err(|_| "usage: fosi-c3 fps-eq show <slot>")?;
            let raw = client.fps_eq_mode_name(slot)?;
            let pg = client.fps_eq_pre_gain(slot)?;
            let _ = writeln!(
                out,
                "FPS Slot {slot} '{}' | pre_gain={pg:+.2} dB",
                preset_display_name(&raw)
            );
            for b in 0..FPS_EQ_BANDS {
                let band = client.fps_eq_band(b as u8, slot)?;
                let _ = writeln!(
                    out,
                    "  b{b}: {} {:<2} fc={:8.1} Hz  q={:5.2}  gain={:+6.2} dB",
                    if band.enabled { "ON " } else { "OFF" },
                    band.filter_type.label(),
                    band.freq_hz,
                    band.q,
                    band.gain_db
                );
            }
            Ok(out)
        }
        "select" => {
            let slot: u8 = args
                .get(1)
                .ok_or("usage: fosi-c3 fps-eq select <slot>")?
                .parse()
                .map_err(|_| "usage: fosi-c3 fps-eq select <slot>")?;
            let applied = client.set_fps_eq_mode(slot, allow_untested_fw)?;
            let _ = write_stamp_atomic(&runtime_dir(), "fps-eq");
            let _ = writeln!(out, "fps_eq_slot={applied}");
            Ok(out)
        }
        "name" => {
            let slot: u8 = args
                .get(1)
                .ok_or("usage: fosi-c3 fps-eq name <slot> <text>")?
                .parse()
                .map_err(|_| "usage: fosi-c3 fps-eq name <slot> <text>")?;
            let name = args
                .get(2)
                .ok_or("usage: fosi-c3 fps-eq name <slot> <text>")?;
            let applied = client.set_fps_eq_mode_name(slot, name, allow_untested_fw)?;
            let _ = write_stamp_atomic(&runtime_dir(), "fps-eq");
            let _ = writeln!(out, "fps_eq_slot={slot} name='{applied}'");
            Ok(out)
        }
        "preamp" => {
            let slot: u8 = args
                .get(1)
                .ok_or("usage: fosi-c3 fps-eq preamp <slot> <dB>")?
                .parse()
                .map_err(|_| "usage: fosi-c3 fps-eq preamp <slot> <dB>")?;
            let db: f32 = args
                .get(2)
                .ok_or("usage: fosi-c3 fps-eq preamp <slot> <dB>")?
                .parse()
                .map_err(|_| "usage: fosi-c3 fps-eq preamp <slot> <dB>")?;
            let applied = client.set_fps_eq_pre_gain(slot, db, allow_untested_fw)?;
            let _ = write_stamp_atomic(&runtime_dir(), "fps-eq");
            let _ = writeln!(out, "fps_eq_slot={slot} pre_gain={applied:+.2} dB");
            Ok(out)
        }
        "set-band" => {
            let usage =
                "usage: fosi-c3 fps-eq set-band <slot> <band> <on|off> <pk|ls|hs|3..6> <fc> <q> <gain>";
            if args.len() < 8 {
                return Err(usage.into());
            }
            let slot: u8 = args[1].parse().map_err(|_| usage)?;
            let band_idx: u8 = args[2].parse().map_err(|_| usage)?;
            let enabled = match args[3].as_str() {
                "on" | "1" | "true" => true,
                "off" | "0" | "false" => false,
                _ => return Err(usage.into()),
            };
            let filter_type = parse_fps_filter_type(&args[4])?;
            let freq_hz: f32 = args[5].parse().map_err(|_| usage)?;
            let q: f32 = args[6].parse().map_err(|_| usage)?;
            let gain_db: f32 = args[7].parse().map_err(|_| usage)?;
            let band = FpsEqBand {
                band: band_idx,
                mode: slot,
                enabled,
                filter_type,
                freq_hz,
                q,
                gain_db,
            };
            let applied = client.set_fps_eq_band(&band, allow_untested_fw)?;
            let _ = write_stamp_atomic(&runtime_dir(), "fps-eq");
            let _ = writeln!(
                out,
                "fps_eq_slot={slot} b{}: {} {} fc={:.1} q={:.2} gain={:+.2} dB",
                applied.band,
                if applied.enabled { "ON" } else { "OFF" },
                applied.filter_type.label(),
                applied.freq_hz,
                applied.q,
                applied.gain_db
            );
            Ok(out)
        }
        _ => Err(
            "usage: fosi-c3 fps-eq <list|show <slot>|select <slot>|name <slot> <text>|preamp <slot> <dB>|set-band ...>"
                .into(),
        ),
    }
}

fn handle_eq(flags: &GlobalFlags) -> Result<(), Box<dyn std::error::Error>> {
    let sub = flags.rest.get(1).map(String::as_str).unwrap_or("list");
    if sub == "pw-disable" {
        match remove_pw_hybrid_peq_conf(flags.dry_run)? {
            Some(p) if flags.dry_run => println!("DRY-RUN: would remove {}", p.display()),
            Some(p) => {
                let _ = write_stamp_atomic(&runtime_dir(), "pw_disable");
                println!("Removed {}. Restart PipeWire to apply.", p.display());
            }
            None => println!("No 60-fosi-c3-peq.conf present."),
        }
        return Ok(());
    }
    if sub == "import" && flags.target.as_deref() == Some("pw-hybrid") {
        let path = flags.rest.get(2).ok_or("missing AutoEQ file path")?;
        let text = read_apo_file_bounded(Path::new(path), "eq import")?;
        let prof = parse_apo_full(&text)?;
        let stem = Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("AutoEQ");
        if flags.dry_run {
            let out_path = write_pw_hybrid_peq_conf(&prof, stem, true)?;
            println!(
                "DRY-RUN: would write {} ({} parameterized bq_* filters) and disable C3 HW EQ",
                out_path.display(),
                prof.filters.len()
            );
            return Ok(());
        }
        let (_lock, mut client) = open_client(flags.device.as_deref())?;
        // NO-DOUBLE-EQ-001: disable hardware EQ before writing PipeWire filter-chain
        // so open_client()/HID/untested-FW failures never leave double EQ on disk.
        client
            .set_eq_enabled(false, flags.allow_untested_fw)
            .map_err(|e| {
                format!(
                    "failed to disable C3 HW EQ before writing PipeWire PEQ (NO-DOUBLE-EQ-001): {e}"
                )
            })?;
        let out_path = write_pw_hybrid_peq_conf(&prof, stem, false)?;
        let _ = write_stamp_atomic(&runtime_dir(), "pw_hybrid");
        println!(
            "Wrote {} ({} bq_* filters) and disabled C3 HW EQ (NO-DOUBLE-EQ-001). Restart PipeWire to apply.",
            out_path.display(),
            prof.filters.len()
        );
        return Ok(());
    }
    let (_lock, mut client) = open_client(flags.device.as_deref())?;
    let count = client.eq_count()?;

    match sub {
        "list" => {
            let active = client.eq_preset_meta(None, count.predefined)?.index;
            let enabled = client.eq_enabled()?;
            println!(
                "EQ: {} | Slots: {} ({} RO + {} RW)",
                if enabled { "ON" } else { "OFF" },
                count.total,
                count.predefined,
                count.custom_count()
            );
            for slot in 0..count.total {
                let meta = client.eq_preset_meta(Some(slot), count.predefined)?;
                let bands = client.eq_bands(slot)?;
                let peak = worst_case_peak_boost_db(&bands, &[48_000.0]);
                let net = f64::from(meta.preamp_db) + peak;
                let mark = if slot == active { "*" } else { " " };
                let kind = if meta.readonly { "RO" } else { "RW" };
                let flag = if net > 0.05 { " [CLIP!]" } else { "" };
                println!(
                    "{mark}[{slot:2}] ({kind}) {:18} preamp={:3} dB  peak={:+5.2} dB  net={:+5.2} dB{flag}",
                    meta.display_name(),
                    meta.preamp_db,
                    peak,
                    net
                );
            }
            Ok(())
        }
        "show" => {
            let slot = match flags.rest.get(2) {
                Some(s) => s.parse::<u8>()?,
                None => client.eq_preset_meta(None, count.predefined)?.index,
            };
            let meta = client.eq_preset_meta(Some(slot), count.predefined)?;
            let bands = client.eq_bands(slot)?;
            println!(
                "Slot {} '{}' ({}) preamp={} dB",
                slot,
                meta.name,
                if meta.readonly { "RO" } else { "RW" },
                meta.preamp_db
            );
            for b in &bands {
                println!(
                    "  b{}: {:?}  {:8.2} Hz  Q={:4.2}  gain={:+6.2} dB",
                    b.index, b.filter_type, b.freq_hz, b.q, b.gain_db
                );
            }
            Ok(())
        }
        "enable" => {
            let cur = client.eq_enabled()?;
            if let Some(arg) = flags.rest.get(2) {
                let next = match arg.as_str() {
                    "on" => true,
                    "off" => false,
                    "toggle" => !cur,
                    other => {
                        return Err(format!("invalid eq enable '{other}' (on|off|toggle)").into());
                    }
                };
                client.set_eq_enabled(next, flags.allow_untested_fw)?;
                let _ = write_stamp_atomic(&runtime_dir(), "eq_enable");
                println!("{}", if next { "on" } else { "off" });
            } else {
                println!("{}", if cur { "on" } else { "off" });
            }
            Ok(())
        }
        "use" => {
            let slot = flags
                .rest
                .get(2)
                .ok_or("missing slot index")?
                .parse::<u8>()?;
            client.set_eq_preset(slot, true, flags.allow_untested_fw)?;
            let _ = write_stamp_atomic(&runtime_dir(), "eq_use");
            println!("selected slot {slot}");
            Ok(())
        }
        "copy-safe" => {
            let src = flags
                .rest
                .get(2)
                .ok_or("missing <src> slot")?
                .parse::<u8>()?;
            let dst = flags
                .rest
                .get(3)
                .ok_or("missing <dst> slot")?
                .parse::<u8>()?;
            let meta = client.eq_preset_meta(Some(src), count.predefined)?;
            let bands = client.eq_bands(src)?;
            let peak = worst_case_peak_boost_db(&bands, &[44_100.0, 48_000.0, 96_000.0]);
            let safe_pre = safe_hardware_preamp_db(peak).min(meta.preamp_db);
            let name = format!("{} Safe", meta.name);
            if flags.dry_run {
                println!(
                    "DRY-RUN: copy slot {src} ('{}') -> slot {dst} ('{name}') with safe preamp {safe_pre} dB (peak +{peak:.2} dB)",
                    meta.name
                );
                return Ok(());
            }
            client.write_custom_eq(dst, &name, safe_pre, &bands, true, flags.allow_untested_fw)?;
            let _ = write_stamp_atomic(&runtime_dir(), "eq_copy_safe");
            println!("Copied slot {src} -> slot {dst} with safe preamp {safe_pre} dB");
            Ok(())
        }
        "import" => {
            let dst = flags
                .rest
                .get(2)
                .ok_or("missing <dst> slot")?
                .parse::<u8>()?;
            let path = flags.rest.get(3).ok_or("missing AutoEQ file path")?;
            let text = read_apo_file_bounded(Path::new(path), "eq import")?;
            let prof = parse_apo_hw(&text)?;
            let safe_pre = safe_import_preamp_db(prof.preamp_db, &prof.bands);
            let stem = Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("AutoEQ");
            if flags.dry_run {
                println!(
                    "DRY-RUN: import '{stem}' -> slot {dst} with safe preamp {safe_pre} dB ({} active bands)",
                    prof.bands.iter().filter(|b| b.is_active()).count()
                );
                return Ok(());
            }
            client.write_custom_eq(
                dst,
                stem,
                safe_pre,
                &prof.bands,
                true,
                flags.allow_untested_fw,
            )?;
            let _ = write_stamp_atomic(&runtime_dir(), "eq_import");
            println!("Imported '{stem}' -> slot {dst} (preamp {safe_pre} dB)");
            Ok(())
        }
        "export" => {
            let slot = match flags.rest.get(2) {
                Some(s) => s.parse::<u8>()?,
                None => client.eq_preset_meta(None, count.predefined)?.index,
            };
            let meta = client.eq_preset_meta(Some(slot), count.predefined)?;
            let bands = client.eq_bands(slot)?;
            print!("{}", format_apo(meta.preamp_db, &bands, Some(&meta.name)));
            Ok(())
        }
        other => Err(format!("unknown eq subcommand '{other}'").into()),
    }
}

fn format_root_warning(euid: u32) -> Option<String> {
    check_not_root(euid)
        .err()
        .map(|msg| format!("warning: fosi-c3: {msg}"))
}

fn main() {
    if let Some(warn) = format_root_warning(current_euid()) {
        eprintln!("{warn}");
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = run_cli(&args) {
        if let RunError::Plain(inner) = err {
            eprintln!("error: {inner}");
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fosi_c3_core::flight::{FlightRecorder, TraceKind};

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_globals_defaults_and_boolean_flags() {
        let empty = parse_globals(&args(&[])).unwrap();
        assert!(!empty.json);
        assert!(!empty.force);
        assert!(!empty.dry_run);
        assert!(!empty.allow_untested_fw);
        assert!(empty.device.is_none());
        assert!(empty.record_hid.is_none());
        assert!(empty.target.is_none());
        assert!(empty.rest.is_empty());

        let parsed = parse_globals(&args(&[
            "--json",
            "--force",
            "--dry-run",
            "--allow-untested-fw",
            "status",
        ]))
        .unwrap();
        assert!(parsed.json);
        assert!(parsed.force);
        assert!(parsed.dry_run);
        assert!(parsed.allow_untested_fw);
        assert_eq!(parsed.rest, vec!["status"]);
    }

    #[test]
    fn parse_globals_parses_value_flags_and_preserves_rest() {
        let parsed = parse_globals(&args(&[
            "--device",
            "/dev/hidraw9",
            "--record-hid",
            "trace.jsonl",
            "eq",
            "import",
            "--target",
            "pw-hybrid",
            "profile.txt",
        ]))
        .unwrap();
        assert_eq!(parsed.device.as_deref(), Some(Path::new("/dev/hidraw9")));
        assert_eq!(parsed.record_hid.as_deref(), Some(Path::new("trace.jsonl")));
        assert_eq!(parsed.target.as_deref(), Some("pw-hybrid"));
        assert_eq!(parsed.rest, vec!["eq", "import", "profile.txt"]);
    }

    #[test]
    fn parse_globals_errors_on_missing_flag_values() {
        assert!(parse_globals(&args(&["--device"])).is_err());
        assert!(parse_globals(&args(&["--record-hid"])).is_err());
        assert!(parse_globals(&args(&["--target"])).is_err());
        assert!(
            parse_globals(&args(&["--device"]))
                .err()
                .unwrap()
                .contains("--device")
        );
        assert!(
            parse_globals(&args(&["--record-hid"]))
                .err()
                .unwrap()
                .contains("--record-hid")
        );
        assert!(
            parse_globals(&args(&["--target"]))
                .err()
                .unwrap()
                .contains("--target")
        );
    }

    #[test]
    fn parse_vol_arg_handles_mute_and_off_case_insensitive() {
        let cur = VolumeAtten::HalfDb(40);
        assert_eq!(parse_vol_arg("mute", cur), Ok(VolumeAtten::Mute));
        assert_eq!(parse_vol_arg(" MUTE ", cur), Ok(VolumeAtten::Mute));
        assert_eq!(parse_vol_arg("off", cur), Ok(VolumeAtten::Mute));
        assert_eq!(parse_vol_arg("Off", cur), Ok(VolumeAtten::Mute));
    }

    #[test]
    fn parse_vol_arg_parses_hex_and_rejects_invalid_or_out_of_range() {
        let cur = VolumeAtten::HalfDb(40);
        assert_eq!(parse_vol_arg("0x00", cur), Ok(VolumeAtten::HalfDb(0)));
        assert_eq!(parse_vol_arg("0x64", cur), Ok(VolumeAtten::HalfDb(0x64)));
        assert_eq!(parse_vol_arg("0xaa", cur), Ok(VolumeAtten::HalfDb(0xAA)));
        assert_eq!(parse_vol_arg("0XFF", cur), Ok(VolumeAtten::Mute));
        assert!(parse_vol_arg("0xab", cur).is_err());
        assert!(parse_vol_arg("0xzz", cur).is_err());
    }

    #[test]
    fn parse_vol_arg_parses_db_and_rejects_invalid_or_out_of_range() {
        let cur = VolumeAtten::HalfDb(40);
        assert_eq!(parse_vol_arg("0dB", cur), Ok(VolumeAtten::HalfDb(0)));
        assert_eq!(parse_vol_arg("-12.5db", cur), Ok(VolumeAtten::HalfDb(25)));
        assert_eq!(parse_vol_arg("-85.0dB", cur), Ok(VolumeAtten::HalfDb(0xAA)));
        assert!(parse_vol_arg("0.5db", cur).is_err());
        assert!(parse_vol_arg("-85.5db", cur).is_err());
        assert!(parse_vol_arg("NaNdb", cur).is_err());
        assert!(parse_vol_arg("badDB", cur).is_err());
    }

    #[test]
    fn parse_vol_arg_parses_relative_steps_from_value_and_mute() {
        let cur = VolumeAtten::HalfDb(40);
        assert_eq!(parse_vol_arg("+4", cur), Ok(VolumeAtten::HalfDb(36)));
        assert_eq!(parse_vol_arg("-4", cur), Ok(VolumeAtten::HalfDb(44)));
        assert_eq!(
            parse_vol_arg("+1", VolumeAtten::Mute),
            Ok(VolumeAtten::HalfDb(0xAA))
        );
        assert_eq!(
            parse_vol_arg("-10", VolumeAtten::HalfDb(0xA8)),
            Ok(VolumeAtten::Mute)
        );
        assert!(parse_vol_arg("+bad", cur).is_err());
        assert!(parse_vol_arg("-bad", cur).is_err());
        assert_eq!(parse_vol_arg("+", cur), Err("invalid step '+'".to_string()));
        assert_eq!(parse_vol_arg("-", cur), Err("invalid step '-'".to_string()));
        assert_eq!(
            parse_vol_arg("--10", cur),
            Err("invalid step '--10'".to_string())
        );
        assert_eq!(
            parse_vol_arg("+-10", cur),
            Err("invalid step '+-10'".to_string())
        );
        assert_eq!(
            parse_vol_arg("--32768", cur),
            Err("invalid step '--32768'".to_string())
        );
        assert_eq!(
            parse_vol_arg("-32768", cur),
            Err("invalid step '-32768'".to_string())
        );
        assert_eq!(parse_vol_arg("-32767", cur), Ok(VolumeAtten::Mute));
        assert_eq!(parse_vol_arg("+32767", cur), Ok(VolumeAtten::HalfDb(0)));
    }

    #[test]
    fn parse_vol_arg_parses_decimal_raw_and_boundaries() {
        let cur = VolumeAtten::HalfDb(40);
        assert_eq!(parse_vol_arg("0", cur), Ok(VolumeAtten::HalfDb(0)));
        assert_eq!(parse_vol_arg("170", cur), Ok(VolumeAtten::HalfDb(170)));
        assert_eq!(parse_vol_arg("255", cur), Ok(VolumeAtten::Mute));
        assert!(parse_vol_arg("171", cur).is_err());
        assert!(parse_vol_arg("256", cur).is_err());
        assert!(parse_vol_arg("abc", cur).is_err());
    }

    #[test]
    fn format_root_warning_warns_only_for_euid_zero() {
        let warn = format_root_warning(0).expect("euid=0 must warn");
        assert!(warn.starts_with("warning: fosi-c3:"));
        assert!(warn.contains("euid=0"));
        assert!(format_root_warning(1000).is_none());
    }

    #[test]
    fn run_help_variants_and_empty_args_succeed() {
        for argv in [&[][..], &["-h"][..], &["--help"][..], &["help"][..]] {
            assert!(run(&args(argv)).is_ok(), "help failed for {argv:?}");
        }
    }

    #[test]
    fn run_rejects_unknown_command_and_missing_required_args() {
        assert!(run(&args(&["no-such-cmd"])).is_err());
        assert!(run(&args(&["uac", "set"])).is_err());
        assert!(run(&args(&["--version"])).is_ok());
        assert!(run(&args(&["-V"])).is_ok());
        assert!(run(&args(&["uac", "set", "3"])).is_err());
        assert!(run(&args(&["mode"])).is_err());
        assert!(run(&args(&["mode", "invalid"])).is_err());
        assert!(run(&args(&["pipewire", "invalid"])).is_err());
        assert!(run(&args(&["dump-trace"])).is_err());
        assert!(run(&args(&["mic-check", "--secs"])).is_err());
        assert!(run(&args(&["mic-check", "--bogus"])).is_err());
        assert!(run(&args(&["input", "opt"])).is_err());
        assert!(run(&args(&["input", "bogus", "--yes"])).is_err());
        assert!(run(&args(&["mode", "work", "--bogus"])).is_err());
        assert!(run(&args(&["mode", "work", "--drc"])).is_err());
        assert!(run(&args(&["mode", "work", "--drc", "5"])).is_err());
    }

    #[test]
    fn fw162_cli_parsers_validate_voice_input_and_work_options() {
        assert_eq!(parse_voice_mode("original").unwrap(), VoiceMode::Original);
        assert_eq!(parse_voice_mode("Cartoon").unwrap(), VoiceMode::Cartoon);
        assert_eq!(parse_voice_mode("2").unwrap(), VoiceMode::Female);
        assert_eq!(parse_voice_mode("male").unwrap(), VoiceMode::Male);
        assert_eq!(parse_voice_mode("monster").unwrap(), VoiceMode::Monster);
        assert!(parse_voice_mode("alien").is_err());

        assert_eq!(parse_input_source("usb").unwrap(), InputSource::Usb);
        assert_eq!(parse_input_source("OPT").unwrap(), InputSource::Opt);
        assert_eq!(parse_input_source("coa").unwrap(), InputSource::Coax);
        assert!(parse_input_source("hdmi").is_err());

        assert_eq!(
            parse_work_mode_args(&[]).unwrap(),
            WorkModeOptions::default()
        );
        assert_eq!(
            parse_work_mode_args(&args(&["--monitor", "--drc", "2"])).unwrap(),
            WorkModeOptions {
                monitor: Some(true),
                drc_level: Some(2),
            }
        );
        assert_eq!(
            parse_work_mode_args(&args(&["--no-monitor"])).unwrap(),
            WorkModeOptions {
                monitor: Some(false),
                drc_level: None,
            }
        );
        assert!(
            parse_work_mode_args(&args(&["--drc", "4"]))
                .unwrap()
                .drc_level
                == Some(4)
        );
        assert!(parse_work_mode_args(&args(&["--drc", "5"])).is_err());
        assert!(parse_work_mode_args(&args(&["--drc", "abc"])).is_err());
        assert!(parse_work_mode_args(&args(&["--drc"])).is_err());
        assert!(parse_work_mode_args(&args(&["--bad"])).is_err());

        let help = format_help_text();
        assert!(
            help.contains("monitor")
                && help.contains("drc")
                && help.contains("fps-eq")
                && help.contains("--autoeq")
        );

        assert_eq!(
            parse_mode_action(&args(&[
                "work",
                "--monitor",
                "--snapshot",
                "--comms-clarity",
                "--autoeq",
                "/tmp/mmx.txt"
            ]))
            .unwrap(),
            ModeAction::Work {
                opts: WorkModeOptions {
                    monitor: Some(true),
                    drc_level: None,
                },
                snapshot: true,
                comms_clarity: true,
                autoeq: Some(PathBuf::from("/tmp/mmx.txt")),
            }
        );
        // Flag order independence: --autoeq before --comms-clarity succeeds.
        assert!(
            parse_mode_action(&args(&[
                "work",
                "--autoeq",
                "/tmp/mmx.txt",
                "--comms-clarity",
            ]))
            .is_ok()
        );
        // Fail-closed: --autoeq without --comms-clarity, missing path, empty path.
        assert!(parse_mode_action(&args(&["work", "--autoeq", "/tmp/mmx.txt"])).is_err());
        assert!(parse_mode_action(&args(&["work", "--comms-clarity", "--autoeq"])).is_err());
        assert!(parse_mode_action(&args(&["work", "--comms-clarity", "--autoeq", "  "])).is_err());
        assert_eq!(
            parse_mode_action(&args(&["call"])).unwrap(),
            ModeAction::Work {
                opts: WorkModeOptions::default(),
                snapshot: false,
                comms_clarity: false,
                autoeq: None,
            }
        );

        // load_autoeq_profile boundaries & dry-run formatting.
        let tmp_ae = tempfile::tempdir().unwrap();
        let ae_valid = tmp_ae.path().join("valid.txt");
        let base_apo = "Preamp: -3.5 dB\nFilter 1: ON PK Fc 2500 Hz Gain 2.0 dB Q 1.4\n";
        std::fs::write(&ae_valid, base_apo).unwrap();
        let loaded = load_autoeq_profile(&ae_valid).unwrap();
        assert_eq!(loaded.filters.len(), 1);
        assert_eq!(loaded.preamp_db, Some(-3.5));
        let dry_msg = format_work_dry_run_msg(
            true,
            true,
            WorkModeOptions::default(),
            Some(&ae_valid),
            Some(&loaded),
        );
        assert!(dry_msg.contains("1 filters") && dry_msg.contains("-3.50 dB"));
        let ae_no_pre = tmp_ae.path().join("no_pre.txt");
        std::fs::write(
            &ae_no_pre,
            "Filter 1: ON PK Fc 1000 Hz Gain -1.5 dB Q 1.0\n",
        )
        .unwrap();
        let loaded_no_pre = load_autoeq_profile(&ae_no_pre).unwrap();
        let dry_no_pre = format_work_dry_run_msg(
            false,
            true,
            WorkModeOptions::default(),
            Some(&ae_no_pre),
            Some(&loaded_no_pre),
        );
        assert!(dry_no_pre.contains("preamp auto"));
        let dry_plain =
            format_work_dry_run_msg(false, false, WorkModeOptions::default(), None, None);
        assert!(!dry_plain.contains("autoeq="));

        // Missing, empty/comment-only, invalid filter, exact cap vs cap+1 (padded AFTER valid APO).
        assert!(load_autoeq_profile(&tmp_ae.path().join("missing.txt")).is_err());
        let ae_empty = tmp_ae.path().join("empty.txt");
        std::fs::write(&ae_empty, "# only comments\n\n").unwrap();
        assert!(load_autoeq_profile(&ae_empty).is_err());
        let ae_bad = tmp_ae.path().join("bad.txt");
        std::fs::write(&ae_bad, "Filter 1: MAYBE PK Fc 100 Hz Gain 1 dB Q 1\n").unwrap();
        assert!(load_autoeq_profile(&ae_bad).is_err());
        let ae_exact = tmp_ae.path().join("exact.txt");
        let pad_exact = " ".repeat(MAX_AUTOEQ_BYTES as usize - base_apo.len());
        std::fs::write(&ae_exact, format!("{base_apo}{pad_exact}")).unwrap();
        assert!(load_autoeq_profile(&ae_exact).is_ok());
        let ae_over = tmp_ae.path().join("over.txt");
        let pad_over = " ".repeat(MAX_AUTOEQ_BYTES as usize - base_apo.len() + 1);
        std::fs::write(&ae_over, format!("{base_apo}{pad_over}")).unwrap();
        assert!(load_autoeq_profile(&ae_over).is_err());
        assert_eq!(
            parse_mode_action(&args(&["restore"])).unwrap(),
            ModeAction::Restore
        );
        assert_eq!(
            parse_mode_action(&args(&["music"])).unwrap(),
            ModeAction::Music
        );
        assert_eq!(
            parse_mode_action(&args(&["hifi"])).unwrap(),
            ModeAction::Music
        );
        assert!(parse_mode_action(&args(&["bad"])).is_err());

        let tmp_cfg = tempfile::tempdir().unwrap();
        let added = handle_profile_cmd_at(
            &args(&[
                "add",
                "Work MMX",
                "--uac",
                "1",
                "--gain",
                "low",
                "--eq",
                "comms",
                "--headphone",
                "mmx 330 pro",
                "--compressor",
                "--mic-mono",
                "--mic-hpf",
                "95",
            ]),
            tmp_cfg.path(),
            false,
            false,
        )
        .unwrap();
        assert!(added.contains("Work MMX"));
        assert!(
            handle_profile_cmd_at(&args(&["list"]), tmp_cfg.path(), true, false)
                .unwrap()
                .contains("\"Work MMX\"")
        );
        let renamed_txt = handle_profile_cmd_at(
            &args(&["rename", "Work MMX", "  Calls/Desk\t"]),
            tmp_cfg.path(),
            false,
            false,
        )
        .unwrap();
        assert!(renamed_txt.contains("'CallsDesk'"));
        let renamed_json = handle_profile_cmd_at(
            &args(&["rename", "CallsDesk", "  Calls/Main "]),
            tmp_cfg.path(),
            true,
            true,
        )
        .unwrap();
        let renamed_val: serde_json::Value = serde_json::from_str(&renamed_json).unwrap();
        assert_eq!(renamed_val["new"], "CallsMain");
        assert!(
            handle_profile_cmd_at(
                &args(&["rename", "CallsDesk", "Calls"]),
                tmp_cfg.path(),
                false,
                true
            )
            .unwrap()
            .contains("DRY-RUN")
        );
        handle_profile_cmd_at(
            &args(&["rename", "CallsDesk", "Calls"]),
            tmp_cfg.path(),
            false,
            false,
        )
        .unwrap();
        assert!(
            handle_profile_cmd_at(&args(&["list"]), tmp_cfg.path(), false, false)
                .unwrap()
                .contains("Calls")
        );
        handle_profile_cmd_at(&args(&["delete", "Calls"]), tmp_cfg.path(), false, false).unwrap();
        assert!(
            handle_profile_cmd_at(&args(&["delete", "Calls"]), tmp_cfg.path(), false, false)
                .is_err()
        );
        assert!(parse_profile_eq_mode("bad").is_err());

        assert!(resolve_toggle_arg("on", false, "u").unwrap());
        assert!(!resolve_toggle_arg("off", true, "u").unwrap());
        assert!(resolve_toggle_arg("toggle", false, "u").unwrap());
        assert!(!resolve_toggle_arg("toggle", true, "u").unwrap());
        assert!(resolve_toggle_arg("bad", false, "u").is_err());

        let cur = FpsModuleEnable {
            drc: false,
            fps: true,
            eq: true,
        };
        assert_eq!(
            drc_module_state(cur, true),
            FpsModuleEnable {
                drc: true,
                fps: true,
                eq: true,
            }
        );
        assert_eq!(
            drc_module_state(
                FpsModuleEnable {
                    drc: true,
                    fps: true,
                    eq: false,
                },
                false,
            ),
            FpsModuleEnable {
                drc: false,
                fps: true,
                eq: false,
            }
        );

        assert!(!has_yes_flag(&[]));
        assert!(!has_yes_flag(&args(&["--no"])));
        assert!(has_yes_flag(&args(&["--yes"])));
        assert!(require_input_confirm(&[]).is_err());
        assert!(require_input_confirm(&args(&["--yes"])).is_ok());

        let rw_line = format_fps_eq_list_line(19, 19, 20, "custom", -1.5);
        assert!(rw_line.starts_with('*') && rw_line.contains("(RW)"));
        let ro_line = format_fps_eq_list_line(20, 19, 20, "voice", -3.0);
        assert!(ro_line.starts_with(' ') && ro_line.contains("(RO)"));

        struct SeqTransport {
            info: fosi_c3_core::hid::HidDeviceInfo,
            replies: std::collections::VecDeque<[u8; 64]>,
        }
        impl SeqTransport {
            fn new(replies: Vec<[u8; 64]>) -> Self {
                Self {
                    info: fosi_c3_core::hid::HidDeviceInfo {
                        dev_path: PathBuf::from("/dev/hidraw9"),
                        vendor_id: 0x152B,
                        product_id: 0x21C1,
                        hid_name: "Fosi Test".into(),
                        has_vendor_ff83: true,
                        report_desc_len: 83,
                    },
                    replies: replies.into(),
                }
            }
        }
        impl Transport for SeqTransport {
            fn info(&self) -> &fosi_c3_core::hid::HidDeviceInfo {
                &self.info
            }
            fn write_output(&mut self, _pkt: &[u8; 64]) -> Result<(), HidError> {
                Ok(())
            }
            fn get_feature(&mut self) -> Result<[u8; 64], HidError> {
                self.replies.pop_front().ok_or(HidError::Disconnected)
            }
            fn sleep(&mut self, _dur: Duration) {}
        }
        let mk = |cmd: fosi_c3_core::proto::Cmd, payload: &[u8]| -> [u8; 64] {
            let mut b = [0u8; 64];
            b[0] = 0x01;
            b[1] = 0x77;
            b[2] = cmd as u8;
            b[3..3 + payload.len()].copy_from_slice(payload);
            b
        };
        use fosi_c3_core::proto::Cmd;
        // UAC 2.0 rejects handle_fps_eq_with.
        let mut uac2 = vec![0u8];
        uac2.extend_from_slice(b"UAC2.0\0\0");
        let mut c_u2 = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac2),
        ]));
        assert!(handle_fps_eq_with(&mut c_u2, &args(&["list"]), false).is_err());

        // list succeeds on FW 1.5 (25 slots) and prints * active & RW/RO boundaries.
        let mut uac1 = vec![1u8];
        uac1.extend_from_slice(b"UAC1.0\0\0");
        let mut list_r = vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x05, 0x13]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetFpsEqMode, &[9]),
        ];
        for s in 0..25u8 {
            let mut nm = vec![s];
            nm.extend_from_slice(b"slot\0");
            list_r.push(mk(Cmd::GetFpsEqModeName, &nm));
            let mut pg = vec![s];
            pg.extend_from_slice(&0.0_f32.to_le_bytes());
            list_r.push(mk(Cmd::GetFpsPreGain, &pg));
        }
        let mut c_list = C3Client::new(SeqTransport::new(list_r));
        let list_txt = handle_fps_eq_with(&mut c_list, &args(&["list"]), false).unwrap();
        assert!(list_txt.contains("*[ 9] (RW)"));
        assert!(list_txt.contains(" [10] (RO)"));

        // show succeeds on slot 24.
        let mut nm24 = vec![24u8];
        nm24.extend_from_slice(b"voice\0");
        let mut pg24 = vec![24u8];
        pg24.extend_from_slice(&(-3.0_f32).to_le_bytes());
        let mut show_r = vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x05, 0x13]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetFpsEqModeName, &nm24),
            mk(Cmd::GetFpsPreGain, &pg24),
        ];
        for b in 0..10u8 {
            let mut bp = vec![b, 24u8, 1u8, 0u8];
            bp.extend_from_slice(&1000.0_f32.to_le_bytes());
            bp.extend_from_slice(&1.0_f32.to_le_bytes());
            bp.extend_from_slice(&0.0_f32.to_le_bytes());
            show_r.push(mk(Cmd::GetFpsEqBand, &bp));
        }
        let mut c_show = C3Client::new(SeqTransport::new(show_r));
        let show_txt = handle_fps_eq_with(&mut c_show, &args(&["show", "24"]), false).unwrap();
        assert!(show_txt.contains("FPS Slot 24 'voice'"));
        assert!(show_txt.contains("b9: ON  PK"));

        // parse_fps_filter_type covers all valid & invalid values.
        assert_eq!(
            parse_fps_filter_type("pk").unwrap(),
            FpsEqFilterType::Peaking
        );
        assert_eq!(
            parse_fps_filter_type("LS").unwrap(),
            FpsEqFilterType::LowShelf
        );
        assert_eq!(
            parse_fps_filter_type("2").unwrap(),
            FpsEqFilterType::HighShelf
        );
        assert_eq!(
            parse_fps_filter_type("t3").unwrap(),
            FpsEqFilterType::Other(3)
        );
        assert_eq!(
            parse_fps_filter_type("6").unwrap(),
            FpsEqFilterType::Other(6)
        );
        assert!(parse_fps_filter_type("7").is_err());

        // game-cfg list/show happy path + empty + FW 1.5 reject.
        let mut c_gc_old = C3Client::new(SeqTransport::new(vec![mk(
            Cmd::GetFirmwareVersion,
            &[0x01, 0x05, 0x13],
        )]));
        assert!(handle_game_cfg_with(&mut c_gc_old, &args(&["list"])).is_err());

        let mut c_gc_u2 = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac2),
        ]));
        assert!(handle_game_cfg_with(&mut c_gc_u2, &args(&["list"])).is_err());

        let mut cfg15 = vec![0u8; 57];
        cfg15[0] = 15;
        cfg15[1] = 1;
        cfg15[3] = 1;
        cfg15[4] = 1;
        cfg15[5] = 3;
        cfg15[6] = 1;
        cfg15[7..15].copy_from_slice(b"Test TAG");
        cfg15[27..36].copy_from_slice(b"Test Desc");
        let mut c_gc_show = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetGameConfig, &cfg15),
        ]));
        let gc_txt = handle_game_cfg_with(&mut c_gc_show, &args(&["show", "15"])).unwrap();
        assert!(gc_txt.contains("Game Config [15]: mode=1"));
        assert!(gc_txt.contains("drc=ON(lvl 3)"));
        assert!(gc_txt.contains("tag='Test TAG'"));

        let mut list_gc_nonempty = vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
        ];
        for s in 0..20u8 {
            if s == 15 {
                list_gc_nonempty.push(mk(Cmd::GetGameConfig, &cfg15));
            } else {
                let mut z = vec![0u8; 57];
                z[0] = s;
                list_gc_nonempty.push(mk(Cmd::GetGameConfig, &z));
            }
        }
        let mut c_gc_ne = C3Client::new(SeqTransport::new(list_gc_nonempty));
        let ne_txt = handle_game_cfg_with(&mut c_gc_ne, &args(&["list"])).unwrap();
        assert!(ne_txt.contains("[15] mode=1"));
        assert!(ne_txt.contains("tag='Test TAG'"));

        let mut list_gc = vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
        ];
        for s in 0..20u8 {
            let mut z = vec![0u8; 57];
            z[0] = s;
            list_gc.push(mk(Cmd::GetGameConfig, &z));
        }
        let mut c_gc_empty = C3Client::new(SeqTransport::new(list_gc));
        let empty_txt = handle_game_cfg_with(&mut c_gc_empty, &args(&["list"])).unwrap();
        assert!(empty_txt.contains("all 20 Game Config slots empty"));

        // Write subcommands select / name / preamp / set-band on FW 1.6.2 UAC 1.0.
        let mut nm0 = vec![0u8];
        nm0.extend_from_slice(b"MYFPS\0");
        let mut pg0 = vec![0u8];
        pg0.extend_from_slice(&(-3.5_f32).to_le_bytes());
        let mut b0 = vec![0u8, 0u8, 1u8, 0u8];
        b0.extend_from_slice(&120.0_f32.to_le_bytes());
        b0.extend_from_slice(&1.5_f32.to_le_bytes());
        b0.extend_from_slice(&2.0_f32.to_le_bytes());
        let mut c_sel = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::SetFpsEqMode, &[0]),
            mk(Cmd::GetFpsEqMode, &[0]),
        ]));
        assert!(
            handle_fps_eq_with(&mut c_sel, &args(&["select", "0"]), false)
                .unwrap()
                .contains("fps_eq_slot=0")
        );
        let mut c_nm = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::SetFpsEqModeName, &[0]),
            mk(Cmd::GetFpsEqModeName, &nm0),
        ]));
        assert!(
            handle_fps_eq_with(&mut c_nm, &args(&["name", "0", "MYFPS"]), false)
                .unwrap()
                .contains("name='MYFPS'")
        );
        let mut c_pg = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::SetFpsPreGain, &[0]),
            mk(Cmd::GetFpsPreGain, &pg0),
        ]));
        assert!(
            handle_fps_eq_with(&mut c_pg, &args(&["preamp", "0", "-3.5"]), false)
                .unwrap()
                .contains("pre_gain=-3.50 dB")
        );
        let mut c_bd = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::SetFpsEqBand, &[0]),
            mk(Cmd::GetFpsEqBand, &b0),
        ]));
        assert!(
            handle_fps_eq_with(
                &mut c_bd,
                &args(&["set-band", "0", "0", "on", "pk", "120", "1.5", "2.0"]),
                false
            )
            .unwrap()
            .contains("fc=120.0")
        );
        let mut b0_off = vec![0u8, 0u8, 0u8, 0u8];
        b0_off.extend_from_slice(&120.0_f32.to_le_bytes());
        b0_off.extend_from_slice(&1.5_f32.to_le_bytes());
        b0_off.extend_from_slice(&2.0_f32.to_le_bytes());
        let mut c_bd_off = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::GetCurrentUacMode, &uac1),
            mk(Cmd::SetFpsEqBand, &[0]),
            mk(Cmd::GetFpsEqBand, &b0_off),
        ]));
        assert!(
            handle_fps_eq_with(
                &mut c_bd_off,
                &args(&["set-band", "0", "0", "off", "pk", "120", "1.5", "2.0"]),
                false
            )
            .unwrap()
            .contains("OFF PK")
        );
        let mut c_bd_short = C3Client::new(SeqTransport::new(vec![
            mk(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk(Cmd::GetCurrentUacMode, &uac1),
        ]));
        assert!(
            handle_fps_eq_with(&mut c_bd_short, &args(&["set-band", "0", "0", "on"]), false)
                .is_err()
        );
    }

    #[test]
    fn parse_globals_handles_end_of_options_separator() {
        let vol_neg = parse_globals(&args(&["vol", "--", "-10"])).unwrap();
        assert_eq!(vol_neg.rest, vec!["vol", "-10"]);
        assert_eq!(
            parse_vol_arg(&vol_neg.rest[1], VolumeAtten::HalfDb(40)),
            Ok(VolumeAtten::HalfDb(50))
        );

        let vol_json = parse_globals(&args(&["--json", "vol", "--", "-10db"])).unwrap();
        assert!(vol_json.json);
        assert_eq!(vol_json.rest, vec!["vol", "-10db"]);

        let stop_flags = parse_globals(&args(&["--", "--json", "--force"])).unwrap();
        assert!(!stop_flags.json);
        assert!(!stop_flags.force);
        assert_eq!(stop_flags.rest, vec!["--json", "--force"]);

        let trailing_after_sep = parse_globals(&args(&["vol", "--", "-10", "--force"])).unwrap();
        assert!(!trailing_after_sep.force);
        assert_eq!(trailing_after_sep.rest, vec!["vol", "-10", "--force"]);

        let bare_sep = parse_globals(&args(&["vol", "--"])).unwrap();
        assert_eq!(bare_sep.rest, vec!["vol"]);

        let err = run(&args(&["vol", "--", "-10", "extra"])).unwrap_err();
        assert!(
            err.to_string()
                .contains("unexpected extra argument 'extra'")
        );
    }

    #[test]
    fn supports_dry_run_fails_closed_for_unsupported_mutations() {
        for ok_case in [
            args(&[]),
            args(&["--help"]),
            args(&["--version"]),
            args(&["status"]),
            args(&["doctor"]),
            args(&["dump-trace", "x.jsonl"]),
            args(&["game-cfg", "list"]),
            args(&["mode", "work"]),
            args(&["profile", "add", "p"]),
            args(&["pipewire", "enable-duplex"]),
            args(&["uac", "set", "1"]),
            args(&["game", "spatial"]),
            args(&["vol"]),
            args(&["gain"]),
            args(&["mute"]),
            args(&["led"]),
            args(&["nr"]),
            args(&["monitor"]),
            args(&["voice"]),
            args(&["drc"]),
            args(&["eq"]),
            args(&["eq", "list"]),
            args(&["eq", "show", "0"]),
            args(&["eq", "export", "0"]),
            args(&["eq", "copy-safe", "0", "8"]),
            args(&["eq", "import", "8", "f.txt"]),
            args(&["eq", "pw-disable"]),
            args(&["eq", "enable"]),
            args(&["eq", "unknown-sub"]),
            args(&["fps-eq"]),
            args(&["fps-eq", "list"]),
            args(&["fps-eq", "show", "0"]),
            args(&["unknown-cmd"]),
        ] {
            assert!(supports_dry_run(&ok_case), "expected true for {ok_case:?}");
        }

        for bad_case in [
            args(&["panic"]),
            args(&["input", "opt", "--yes"]),
            args(&["mic-check"]),
            args(&["vol", "-10"]),
            args(&["gain", "high"]),
            args(&["mute", "on"]),
            args(&["led", "off"]),
            args(&["nr", "on"]),
            args(&["monitor", "on"]),
            args(&["voice", "male"]),
            args(&["drc", "2"]),
            args(&["eq", "use", "1"]),
            args(&["eq", "enable", "on"]),
            args(&["fps-eq", "select", "0"]),
            args(&["fps-eq", "name", "0", "x"]),
            args(&["fps-eq", "preamp", "0", "-1"]),
            args(&["fps-eq", "set-band", "0", "0", "on"]),
        ] {
            assert!(
                !supports_dry_run(&bad_case),
                "expected false for {bad_case:?}"
            );
        }

        let err = run(&args(&["--dry-run", "panic"])).unwrap_err();
        assert!(
            err.to_string()
                .contains("--dry-run is not supported for 'panic'")
        );
        let err = run(&args(&["--dry-run", "input", "opt", "--yes"])).unwrap_err();
        assert!(
            err.to_string()
                .contains("--dry-run is not supported for 'input'")
        );
        let err = run(&args(&["--dry-run", "vol", "-10"])).unwrap_err();
        assert!(
            err.to_string()
                .contains("--dry-run is not supported for 'vol'")
        );
        let err = run(&args(&["--dry-run", "eq", "use", "0"])).unwrap_err();
        assert!(
            err.to_string()
                .contains("--dry-run is not supported for 'eq'")
        );
    }

    #[test]
    fn json_helpers_cover_game_uac_pipewire_and_errors() {
        let err_json: serde_json::Value =
            serde_json::from_str(&format_json_error("uac", "bad value").unwrap()).unwrap();
        assert_eq!(err_json["ok"], false);
        assert_eq!(err_json["command"], "uac");
        assert_eq!(err_json["error"], "bad value");

        let json_err = emit_command_result("game", true, Err("boom".into())).unwrap_err();
        assert!(matches!(json_err, RunError::JsonReported(ref m) if m == "boom"));
        assert_eq!(json_err.to_string(), "boom");
        assert!(std::error::Error::source(&json_err).is_none());

        let plain_err = emit_command_result("game", false, Err("boom".into())).unwrap_err();
        assert!(matches!(plain_err, RunError::Plain(ref e) if e.to_string() == "boom"));
        assert_eq!(plain_err.to_string(), "boom");
        assert!(std::error::Error::source(&plain_err).is_some());

        assert!(emit_command_result("game", true, Ok("{\"ok\":true}".into())).is_ok());

        assert!(matches!(
            run_cli(&args(&["--json", "--dry-run", "panic"])),
            Err(RunError::JsonReported(ref m))
                if m.contains("--dry-run is not supported for 'panic'")
        ));

        // run_cli emits JsonReported on --json errors for game/uac/pipewire.
        assert!(matches!(
            run_cli(&args(&["--json", "game", "bogus"])),
            Err(RunError::JsonReported(ref m)) if m.contains("invalid game mode 'bogus'")
        ));
        assert!(matches!(
            run_cli(&args(&["--json", "uac", "bogus"])),
            Err(RunError::JsonReported(ref m)) if m.contains("unknown uac subcommand 'bogus'")
        ));
        assert!(matches!(
            run_cli(&args(&["--json", "pipewire", "bogus"])),
            Err(RunError::JsonReported(ref m)) if m.contains("unknown pipewire subcommand 'bogus'")
        ));
        assert!(matches!(
            run_cli(&args(&["uac", "bogus"])),
            Err(RunError::Plain(ref e)) if e.to_string().contains("unknown uac subcommand 'bogus'")
        ));

        // game parser + formatters.
        assert_eq!(parse_game_action(&args(&["game"])).unwrap(), None);
        assert_eq!(
            parse_game_action(&args(&["game", "off"])).unwrap(),
            Some(GameMode::Off)
        );
        assert_eq!(
            parse_game_action(&args(&["game", "fps"])).unwrap(),
            Some(GameMode::FpsStepSense)
        );
        assert_eq!(
            parse_game_action(&args(&["game", "spatial"])).unwrap(),
            Some(GameMode::Spatial71)
        );
        assert_eq!(
            parse_game_action(&args(&["game", "7.1"])).unwrap(),
            Some(GameMode::Spatial71)
        );
        assert!(
            parse_game_action(&args(&["game", "off", "extra"]))
                .unwrap_err()
                .contains("unexpected extra argument 'extra'")
        );
        assert!(
            parse_game_action(&args(&["game", "invalid"]))
                .unwrap_err()
                .contains("invalid game mode 'invalid'")
        );

        assert_eq!(
            format_game_get_out(GameMode::FpsStepSense, false).unwrap(),
            "fps"
        );
        let g_get: serde_json::Value =
            serde_json::from_str(&format_game_get_out(GameMode::Spatial71, true).unwrap()).unwrap();
        assert_eq!(g_get["ok"], true);
        assert_eq!(g_get["action"], "game_get");
        assert_eq!(g_get["mode"], "spatial");
        assert_eq!(g_get["reenumerates_usb"], true);

        let g_dry_need_force: serde_json::Value = serde_json::from_str(
            &format_game_dry_run_out(GameMode::Off, GameMode::Spatial71, false, true).unwrap(),
        )
        .unwrap();
        assert_eq!(g_dry_need_force["dry_run"], true);
        assert_eq!(g_dry_need_force["current_mode"], "off");
        assert_eq!(g_dry_need_force["target_mode"], "spatial");
        assert_eq!(g_dry_need_force["reenumerates_usb"], true);
        assert_eq!(g_dry_need_force["requires_force"], true);
        assert!(
            g_dry_need_force["message"]
                .as_str()
                .unwrap()
                .contains("pass --force")
        );

        let g_dry_forced_txt =
            format_game_dry_run_out(GameMode::Spatial71, GameMode::Off, true, false).unwrap();
        assert!(g_dry_forced_txt.contains("re-enumerates USB"));
        assert!(!g_dry_forced_txt.contains("pass --force"));

        let g_dry_plain: serde_json::Value = serde_json::from_str(
            &format_game_dry_run_out(GameMode::Off, GameMode::FpsStepSense, false, true).unwrap(),
        )
        .unwrap();
        assert_eq!(g_dry_plain["reenumerates_usb"], false);
        assert_eq!(g_dry_plain["requires_force"], false);
        assert!(!g_dry_plain["message"].as_str().unwrap().contains("USB"));

        let g_set: serde_json::Value = serde_json::from_str(
            &format_game_set_out(GameMode::Spatial71, true, true, &[42], "switched", true).unwrap(),
        )
        .unwrap();
        assert_eq!(g_set["ok"], true);
        assert_eq!(g_set["action"], "game_set");
        assert_eq!(g_set["mode"], "spatial");
        assert_eq!(g_set["reenumerates_usb"], true);
        assert_eq!(g_set["switched"], true);
        assert_eq!(g_set["fallbacks_left_muted"], serde_json::json!([42]));
        assert_eq!(g_set["message"], "switched");
        assert_eq!(
            format_game_set_out(GameMode::Off, false, false, &[], "off", false).unwrap(),
            "off"
        );

        // uac parser + formatters.
        assert_eq!(parse_uac_action(&args(&["uac"])).unwrap(), UacAction::Get);
        assert_eq!(
            parse_uac_action(&args(&["uac", "get"])).unwrap(),
            UacAction::Get
        );
        assert_eq!(
            parse_uac_action(&args(&["uac", "status"])).unwrap(),
            UacAction::Get
        );
        assert_eq!(
            parse_uac_action(&args(&["uac", "set", "1"])).unwrap(),
            UacAction::Set { target_uac1: true }
        );
        assert_eq!(
            parse_uac_action(&args(&["uac", "set", "uac1"])).unwrap(),
            UacAction::Set { target_uac1: true }
        );
        assert_eq!(
            parse_uac_action(&args(&["uac", "set", "2.0"])).unwrap(),
            UacAction::Set { target_uac1: false }
        );
        assert!(
            parse_uac_action(&args(&["uac", "get", "extra"]))
                .unwrap_err()
                .contains("unexpected extra argument 'extra'")
        );
        assert!(
            parse_uac_action(&args(&["uac", "set", "1", "extra"]))
                .unwrap_err()
                .contains("unexpected extra argument 'extra'")
        );
        assert!(
            parse_uac_action(&args(&["uac", "set", "3"]))
                .unwrap_err()
                .contains("usage: fosi-c3 uac set")
        );
        assert!(
            parse_uac_action(&args(&["uac", "foo"]))
                .unwrap_err()
                .contains("unknown uac subcommand 'foo'")
        );

        let uac1 = UacMode {
            index: 1,
            name: "UAC1.0".into(),
        };
        let uac2 = UacMode {
            index: 0,
            name: "UAC2.0".into(),
        };
        let u_get1: serde_json::Value = serde_json::from_str(
            &format_uac_get_out(&uac1, true, &[uac2.clone(), uac1.clone()], true).unwrap(),
        )
        .unwrap();
        assert_eq!(u_get1["ok"], true);
        assert_eq!(u_get1["action"], "uac_get");
        assert_eq!(u_get1["active"]["display_name"], "UAC 1.0");
        assert_eq!(u_get1["mic_enabled"], true);
        assert_eq!(u_get1["playback_cap"], "24-bit/48 kHz");
        assert_eq!(u_get1["ota_enabled"], false);
        assert_eq!(u_get1["available_modes"].as_array().unwrap().len(), 2);

        let u_get1_16 = format_uac_get_out(&uac1, false, &[], false).unwrap();
        assert!(u_get1_16.contains("16-bit/48 kHz"));
        assert!(!u_get1_16.contains("Available:"));

        let u_get2: serde_json::Value =
            serde_json::from_str(&format_uac_get_out(&uac2, true, &[], true).unwrap()).unwrap();
        assert_eq!(u_get2["mic_enabled"], false);
        assert_eq!(u_get2["playback_cap"], "32-bit/384 kHz + DSD");
        assert_eq!(u_get2["ota_enabled"], true);
        let u_get2_txt =
            format_uac_get_out(&uac2, true, std::slice::from_ref(&uac2), false).unwrap();
        assert!(u_get2_txt.contains("OTA: ON") && u_get2_txt.contains("Available: 0=UAC 2.0"));

        let prev_empty = UacSwitchPreview {
            current_uac1: false,
            target_uac1: true,
            pw_card_name: None,
            sinks_to_mute: vec![],
        };
        let p_empty_txt = format_uac_preview_out(&prev_empty, false).unwrap();
        assert!(p_empty_txt.contains("UAC 2.0 -> UAC 1.0"));
        assert!(p_empty_txt.contains("(not detected)"));
        assert!(p_empty_txt.contains("(none unmuted)"));

        let prev_full = UacSwitchPreview {
            current_uac1: true,
            target_uac1: false,
            pw_card_name: Some("alsa_card.test".into()),
            sinks_to_mute: vec![(10, "HDMI".into(), Some(0.5)), (11, "BT".into(), None)],
        };
        let p_full_json: serde_json::Value =
            serde_json::from_str(&format_uac_preview_out(&prev_full, true).unwrap()).unwrap();
        assert_eq!(p_full_json["ok"], true);
        assert_eq!(p_full_json["dry_run"], true);
        assert_eq!(p_full_json["current_uac"], "1.0");
        assert_eq!(p_full_json["target_uac"], "2.0");
        assert_eq!(p_full_json["pw_card_name"], "alsa_card.test");
        assert_eq!(p_full_json["sinks_to_mute"][0]["id"], 10);
        assert_eq!(p_full_json["sinks_to_mute"][0]["volume"], 0.5);
        assert!(p_full_json["sinks_to_mute"][1]["volume"].is_null());
        let p_full_txt = format_uac_preview_out(&prev_full, false).unwrap();
        assert!(p_full_txt.contains("vol 50%") && p_full_txt.contains("vol ?"));

        let u_set: serde_json::Value = serde_json::from_str(
            &format_uac_set_out(true, true, &[7], "switched uac", true).unwrap(),
        )
        .unwrap();
        assert_eq!(u_set["ok"], true);
        assert_eq!(u_set["action"], "uac_set");
        assert_eq!(u_set["target_uac"], "1.0");
        assert_eq!(u_set["switched"], true);
        assert_eq!(u_set["fallbacks_left_muted"], serde_json::json!([7]));
        assert_eq!(u_set["message"], "switched uac");
        assert_eq!(
            format_uac_set_out(false, true, &[7], "switched uac", false).unwrap(),
            "switched uac"
        );
        let u_set2: serde_json::Value = serde_json::from_str(
            &format_uac_set_out(false, false, &[], "already uac2", true).unwrap(),
        )
        .unwrap();
        assert_eq!(u_set2["target_uac"], "2.0");
        assert_eq!(u_set2["switched"], false);

        // pipewire parser + formatters.
        assert_eq!(
            parse_pipewire_action(&args(&["pipewire", "tune-rates"])).unwrap(),
            PipewireAction::TuneRates
        );
        assert_eq!(
            parse_pipewire_action(&args(&["pipewire", "enable-duplex"])).unwrap(),
            PipewireAction::EnableDuplex
        );
        assert_eq!(
            parse_pipewire_action(&args(&["pipewire", "stage-unity"])).unwrap(),
            PipewireAction::StageUnity
        );
        assert!(
            parse_pipewire_action(&args(&["pipewire", "tune-rates", "extra"]))
                .unwrap_err()
                .contains("unexpected extra argument 'extra'")
        );
        assert!(
            parse_pipewire_action(&args(&["pipewire", "bad"]))
                .unwrap_err()
                .contains("unknown pipewire subcommand 'bad'")
        );

        let pw_p = Path::new("/cfg/50-fosi-c3-rates.conf");
        let pw_dry: serde_json::Value =
            serde_json::from_str(&format_pw_tune_rates_out(pw_p, true, true, true).unwrap())
                .unwrap();
        assert_eq!(pw_dry["ok"], true);
        assert_eq!(pw_dry["dry_run"], true);
        assert_eq!(pw_dry["applied_live"], false);
        assert_eq!(pw_dry["path"], "/cfg/50-fosi-c3-rates.conf");
        assert!(pw_dry["message"].as_str().unwrap().contains("DRY-RUN"));

        let pw_live: serde_json::Value =
            serde_json::from_str(&format_pw_tune_rates_out(pw_p, true, false, true).unwrap())
                .unwrap();
        assert_eq!(pw_live["dry_run"], false);
        assert_eq!(pw_live["applied_live"], true);
        assert!(
            pw_live["message"]
                .as_str()
                .unwrap()
                .contains("no restart needed")
        );

        let pw_fallback = format_pw_tune_rates_out(pw_p, false, false, false).unwrap();
        assert!(pw_fallback.contains("restart PipeWire"));

        let dup_dry: serde_json::Value =
            serde_json::from_str(&format_pw_enable_duplex_out(true, true).unwrap()).unwrap();
        assert_eq!(dup_dry["ok"], true);
        assert_eq!(dup_dry["dry_run"], true);
        assert_eq!(dup_dry["action"], "pipewire_enable_duplex");
        assert!(dup_dry["message"].as_str().unwrap().contains("DRY-RUN"));
        assert!(
            format_pw_enable_duplex_out(false, false)
                .unwrap()
                .contains("Analog Stereo Duplex")
        );

        let stg_dry: serde_json::Value = serde_json::from_str(
            &format_pw_stage_unity_out(VolumeAtten::HalfDb(0x64), Some(42), true, true).unwrap(),
        )
        .unwrap();
        assert_eq!(stg_dry["ok"], true);
        assert_eq!(stg_dry["dry_run"], true);
        assert_eq!(stg_dry["action"], "pipewire_stage_unity");
        assert_eq!(stg_dry["volume_raw"], 0x64);
        assert_eq!(stg_dry["sink_id"], 42);
        assert!(stg_dry["message"].as_str().unwrap().contains("DRY-RUN"));
        let stg_live_txt =
            format_pw_stage_unity_out(VolumeAtten::HalfDb(0x64), None, false, false).unwrap();
        assert!(stg_live_txt.contains("Safe unity staged"));
    }

    #[test]
    fn read_apo_file_bounded_rejects_symlink_and_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("ok.txt");
        let content = "Preamp: -1.0 dB\n";
        std::fs::write(&real, content).unwrap();
        assert_eq!(read_apo_file_bounded(&real, "eq import").unwrap(), content);

        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let sym_err = read_apo_file_bounded(&link, "eq import").unwrap_err();
        assert!(sym_err.contains("failed to read eq import"));

        let over = dir.path().join("over.txt");
        std::fs::write(&over, " ".repeat(MAX_AUTOEQ_BYTES as usize + 1)).unwrap();
        let over_err = read_apo_file_bounded(&over, "eq import").unwrap_err();
        assert!(over_err.contains("exceeds max size"));
    }

    #[test]
    fn run_dump_trace_reads_jsonl_fixture_in_text_and_json_modes() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut rec = FlightRecorder::new(4);
        rec.record(TraceKind::HidTx, Some(0x01), &[0x01, 0x02], "probe");
        rec.dump_jsonl(tmp.path()).unwrap();
        let path_str = tmp.path().to_str().unwrap();
        assert!(run(&args(&["dump-trace", path_str])).is_ok());
        assert!(run(&args(&["--json", "dump-trace", path_str])).is_ok());
    }
}
