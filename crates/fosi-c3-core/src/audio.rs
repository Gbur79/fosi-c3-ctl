use crate::exec::{PW_CMD_TIMEOUT_SECS, run_capture_timeout};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HwParamsSnapshot {
    pub format: String,
    pub rate_hz: u32,
    pub channels: u32,
    pub period_size: Option<u32>,
    pub buffer_size: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlsaStreamInfo {
    pub running: bool,
    pub formats: Vec<String>,
    pub supported_rates: Vec<u32>,
    pub has_capture_stream: bool,
    pub clock_valid: Option<bool>,
    pub hw_params: Option<HwParamsSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SinkSummary {
    pub id: u32,
    pub name: String,
    pub is_default: bool,
    pub volume_linear: Option<f64>,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipeWireSnapshot {
    pub clock_rate: Option<u32>,
    pub allowed_rates: Vec<u32>,
    pub quantum: Option<u32>,
    pub sinks: Vec<SinkSummary>,
    pub fosi_sink_id: Option<u32>,
    pub default_sink_is_fosi: bool,
    pub default_source_present: bool,
    pub fosi_source_present: bool,
    pub fosi_source_id: Option<u32>,
    pub fosi_source_volume: Option<f64>,
    pub fosi_source_muted: bool,
    pub has_user_peq_conf: bool,
    #[serde(default)]
    pub has_user_comms_conf: bool,
    pub has_user_rates_conf: bool,
}

/// Parses `/proc/asound/C3/stream0` (pure file I/O, zero subprocesses).
pub fn parse_alsa_stream0(text: &str) -> AlsaStreamInfo {
    let mut running = false;
    let mut formats = Vec::new();
    let mut supported_rates = Vec::new();
    let mut has_capture_stream = false;

    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("Capture:") {
            has_capture_stream = true;
        }
        if let Some(status) = line.strip_prefix("Status:") {
            if status.trim().eq_ignore_ascii_case("Running") {
                running = true;
            }
        } else if let Some(fmt) = line.strip_prefix("Format:") {
            let f = fmt.trim().to_string();
            if !formats.contains(&f) {
                formats.push(f);
            }
        } else if let Some(rates_str) = line.strip_prefix("Rates:") {
            for tok in rates_str.split(',') {
                if let Ok(r) = tok.trim().parse::<u32>()
                    && !supported_rates.contains(&r)
                {
                    supported_rates.push(r);
                }
            }
        }
    }
    supported_rates.sort_unstable();
    AlsaStreamInfo {
        running,
        formats,
        supported_rates,
        has_capture_stream,
        clock_valid: None,
        hw_params: None,
    }
}

/// Parses `/proc/asound/C3/pcm0p/sub0/hw_params` (returns `None` when stream is `"closed"`).
pub fn parse_alsa_hw_params(text: &str) -> Option<HwParamsSnapshot> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("closed") {
        return None;
    }
    let mut format = None;
    let mut rate_hz = None;
    let mut channels = None;
    let mut period_size = None;
    let mut buffer_size = None;
    for raw in trimmed.lines() {
        let Some((k, v)) = raw.split_once(':') else {
            continue;
        };
        let val = v.trim();
        match k.trim() {
            "format" => format = Some(val.to_string()),
            "rate" => {
                rate_hz = val
                    .split_whitespace()
                    .next()
                    .and_then(|t| t.parse::<u32>().ok());
            }
            "channels" => channels = val.parse::<u32>().ok(),
            "period_size" => period_size = val.parse::<u32>().ok(),
            "buffer_size" => buffer_size = val.parse::<u32>().ok(),
            _ => {}
        }
    }
    Some(HwParamsSnapshot {
        format: format?,
        rate_hz: rate_hz?,
        channels: channels.unwrap_or(2),
        period_size,
        buffer_size,
    })
}

/// Pure `/proc/asound/C3/pcm0p/sub0/hw_params` reader (zero subprocesses; safe for 1 Hz polling).
pub fn probe_alsa_hw_params(asound_root: &Path) -> Option<HwParamsSnapshot> {
    fs::read_to_string(asound_root.join("C3/pcm0p/sub0/hw_params"))
        .ok()
        .and_then(|t| parse_alsa_hw_params(&t))
}

pub fn probe_alsa_c3(asound_root: &Path) -> Option<AlsaStreamInfo> {
    let stream_path = asound_root.join("C3/stream0");
    let text = fs::read_to_string(stream_path).ok()?;
    let mut info = parse_alsa_stream0(&text);
    info.hw_params = probe_alsa_hw_params(asound_root);
    if let Ok(out) = run_capture_timeout(
        "amixer",
        &["-c", "C3", "cget", "name='Fosi Internal Clock Validity'"],
        PW_CMD_TIMEOUT_SECS,
    ) {
        if out.contains("values=on") {
            info.clock_valid = Some(true);
        } else if out.contains("values=off") {
            info.clock_valid = Some(false);
        }
    }
    Some(info)
}

pub fn parse_pw_metadata_settings(text: &str) -> (Option<u32>, Vec<u32>, Option<u32>) {
    let mut clock_rate = None;
    let mut allowed_rates = Vec::new();
    let mut quantum = None;
    for line in text.lines() {
        if line.contains("key:'clock.rate'") {
            clock_rate = extract_quoted_value(line).and_then(|v| v.parse().ok());
        } else if line.contains("key:'clock.allowed-rates'") {
            if let Some(val) = extract_quoted_value(line) {
                let inner = val.trim_matches(|c| c == '[' || c == ']');
                for tok in inner.split(|c: char| c == ',' || c.is_whitespace()) {
                    if let Ok(r) = tok.parse::<u32>() {
                        allowed_rates.push(r);
                    }
                }
            }
        } else if line.contains("key:'clock.quantum'") {
            quantum = extract_quoted_value(line).and_then(|v| v.parse().ok());
        }
    }
    allowed_rates.sort_unstable();
    (clock_rate, allowed_rates, quantum)
}

fn extract_quoted_value(line: &str) -> Option<&str> {
    let (_, after) = line.split_once("value:'")?;
    let (val, _) = after.split_once('\'')?;
    Some(val)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedWpctlStatus {
    pub sinks: Vec<SinkSummary>,
    pub default_source_present: bool,
    pub fosi_source_present: bool,
    pub fosi_source_id: Option<u32>,
    pub fosi_source_volume: Option<f64>,
    pub fosi_source_muted: bool,
}

/// Parses `wpctl status` Audio Sinks/Sources blocks cleanly.
pub fn parse_wpctl_status_full(text: &str) -> ParsedWpctlStatus {
    let mut out = ParsedWpctlStatus::default();
    let mut section = "";

    for raw in text.lines() {
        let line = raw.trim_start_matches(['│', '├', '└', '─', ' ']).trim();
        if line.starts_with("Sinks:") {
            section = "sinks";
            continue;
        } else if line.starts_with("Sources:") {
            section = "sources";
            continue;
        } else if line.starts_with("Filters:") || line.starts_with("Video") {
            section = "";
            continue;
        }
        if section == "sinks" && !line.is_empty() {
            let (is_default, rest) = if let Some(r) = line.strip_prefix('*') {
                (true, r.trim())
            } else {
                (false, line)
            };
            if let Some((id_str, desc)) = rest.split_once('.')
                && let Ok(id) = id_str.trim().parse::<u32>()
            {
                let (name, vol, muted) = parse_wpctl_entry(desc.trim());
                out.sinks.push(SinkSummary {
                    id,
                    name,
                    is_default,
                    volume_linear: vol,
                    muted,
                });
            }
        } else if section == "sources" && !line.is_empty() {
            let rest = if let Some(r) = line.strip_prefix('*') {
                out.default_source_present = true;
                r.trim()
            } else {
                line
            };
            if is_fosi_hardware_source_name(rest) {
                out.fosi_source_present = true;
                if out.fosi_source_id.is_none()
                    && let Some((id_str, desc)) = rest.split_once('.')
                    && let Ok(id) = id_str.trim().parse::<u32>()
                {
                    let (_name, vol, muted) = parse_wpctl_entry(desc.trim());
                    out.fosi_source_id = Some(id);
                    out.fosi_source_volume = vol;
                    out.fosi_source_muted = muted;
                }
            }
        }
    }
    out
}

/// Parses `wpctl status` Audio Sinks/Sources blocks cleanly.
pub fn parse_wpctl_status(text: &str) -> (Vec<SinkSummary>, bool, bool) {
    let parsed = parse_wpctl_status_full(text);
    (
        parsed.sinks,
        parsed.default_source_present,
        parsed.fosi_source_present,
    )
}

/// Returns `true` if a PipeWire sink description or object name refers to a Fosi C3
/// `filter-chain` virtual sink (Hybrid PEQ or Comms Clarity) rather than the physical hardware sink.
pub fn is_fosi_filter_chain_sink_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("hybrid peq")
        || lower.contains("effect_input.fosi_c3_peq")
        || lower.contains("fosi c3 comms")
        || lower.contains("effect_input.fosi_c3_comms")
}

/// Returns `true` if a PipeWire sink description or object name refers to the physical
/// Fosi Audio C3 hardware sink (excluding the `Fosi C3 Hybrid PEQ (...)` filter-chain).
pub fn is_fosi_hardware_sink_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("fosi") && !is_fosi_filter_chain_sink_name(name)
}

/// Returns `true` if a PipeWire source description or object name refers to a Fosi C3
/// `filter-chain` virtual microphone source (e.g. `effect_output.fosi_c3_mic_mono`)
/// rather than the physical hardware microphone (`alsa_input.usb-XMOS_Fosi_Audio_C3-*`).
pub fn is_fosi_filter_chain_source_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("effect_output.fosi_c3_mic")
        || lower.contains("fosi c3 mic")
        || lower.contains("fosi c3 comms mic")
}

/// Returns `true` if a PipeWire source description or object name refers to the physical
/// Fosi Audio C3 hardware microphone (excluding `filter-chain` mono hygiene sources).
pub fn is_fosi_hardware_source_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("fosi") && !is_fosi_filter_chain_source_name(name)
}

/// Validates a PipeWire card/sink object name against safe ASCII identifier characters.
pub fn is_safe_pw_object_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Resolves the XDG config directory, ignoring empty or relative `XDG_CONFIG_HOME` / `HOME`.
pub(crate) fn resolve_config_home_from(
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(raw) = xdg {
        let p = PathBuf::from(raw);
        if !raw.is_empty() && p.is_absolute() {
            return Some(p);
        }
    }
    if let Some(raw) = home {
        let p = PathBuf::from(raw);
        if !raw.is_empty() && p.is_absolute() {
            return Some(p.join(".config"));
        }
    }
    None
}

/// Resolves the active user's absolute config directory per XDG Base Directory rules.
pub fn resolve_config_home() -> Option<PathBuf> {
    resolve_config_home_from(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Resolves the XDG state directory, ignoring empty or relative `XDG_STATE_HOME` / `HOME`.
pub(crate) fn resolve_state_home_from(
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(raw) = xdg {
        let p = PathBuf::from(raw);
        if !raw.is_empty() && p.is_absolute() {
            return Some(p);
        }
    }
    if let Some(raw) = home {
        let p = PathBuf::from(raw);
        if !raw.is_empty() && p.is_absolute() {
            return Some(p.join(".local/state"));
        }
    }
    None
}

/// Resolves the active user's absolute state directory per XDG Base Directory rules.
pub fn resolve_state_home() -> Option<PathBuf> {
    resolve_state_home_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Returns IDs of all unmuted non-Fosi sinks (`NO-HDMI-BLAST-001` guards ALL volumes, not just >= 0.95).
pub fn non_fosi_unmuted_sink_ids(sinks: &[SinkSummary]) -> Vec<u32> {
    sinks
        .iter()
        .filter(|s| !s.muted && !s.name.to_ascii_lowercase().contains("fosi"))
        .map(|s| s.id)
        .collect()
}

/// Extracts and validates the Fosi C3 PipeWire card name from `pactl list cards short`.
/// Handles both UAC 1.0 (`alsa_card.usb-XMOS_Fosi_Audio_C3-00`) and UAC 2.0 (`alsa_card.usb-Fosi_Fosi_Audio_C3-00`).
pub fn parse_fosi_pw_card_name(pactl_cards_short: &str) -> Option<String> {
    for line in pactl_cards_short.lines() {
        let Some(name) = line.split_whitespace().nth(1) else {
            continue;
        };
        if name.starts_with("alsa_card.")
            && name.to_ascii_lowercase().contains("fosi")
            && is_safe_pw_object_name(name)
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Extracts and validates the physical Fosi C3 hardware sink object name from `pactl list sinks short`.
/// Handles both UAC 1.0 (`alsa_output.usb-XMOS_Fosi_Audio_C3-00.*`) and UAC 2.0
/// (`alsa_output.usb-Fosi_Fosi_Audio_C3-00.*`), excluding `effect_input.fosi_c3_peq`.
pub fn parse_fosi_pw_sink_name(pactl_sinks_short: &str) -> Option<String> {
    for line in pactl_sinks_short.lines() {
        let Some(name) = line.split_whitespace().nth(1) else {
            continue;
        };
        if name.starts_with("alsa_output.")
            && is_fosi_hardware_sink_name(name)
            && is_safe_pw_object_name(name)
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Extracts and validates the physical Fosi C3 hardware source object name from
/// `pactl list sources short` (e.g. `alsa_input.usb-XMOS_Fosi_Audio_C3-00.*`),
/// excluding `effect_output.fosi_c3_mic_mono` and `.monitor` pseudo-sources.
pub fn parse_fosi_pw_source_name(pactl_sources_short: &str) -> Option<String> {
    for line in pactl_sources_short.lines() {
        let Some(name) = line.split_whitespace().nth(1) else {
            continue;
        };
        if name.starts_with("alsa_input.")
            && !name.ends_with(".monitor")
            && is_fosi_hardware_source_name(name)
            && is_safe_pw_object_name(name)
        {
            return Some(name.to_string());
        }
    }
    None
}

pub fn set_pw_sink_mute(id: u32, muted: bool) -> io::Result<()> {
    let id_str = id.to_string();
    let flag = if muted { "1" } else { "0" };
    let _ = run_capture_timeout("wpctl", &["set-mute", &id_str, flag], PW_CMD_TIMEOUT_SECS)?;
    Ok(())
}

pub fn format_pw_volume_arg(norm: f64) -> String {
    let clamped = if norm.is_finite() {
        norm.clamp(0.0, 1.0)
    } else {
        0.0
    };
    format!("{clamped:.2}")
}

pub fn set_pw_source_volume(id: u32, norm: f64) -> io::Result<()> {
    let id_str = id.to_string();
    let vol_str = format_pw_volume_arg(norm);
    let _ = run_capture_timeout(
        "wpctl",
        &["set-volume", &id_str, &vol_str],
        PW_CMD_TIMEOUT_SECS,
    )?;
    Ok(())
}

pub fn set_pw_default(id: u32) -> io::Result<()> {
    let id_str = id.to_string();
    let _ = run_capture_timeout("wpctl", &["set-default", &id_str], PW_CMD_TIMEOUT_SECS)?;
    Ok(())
}

fn parse_wpctl_entry(desc: &str) -> (String, Option<f64>, bool) {
    let muted = desc.contains("MUTED");
    let Some(idx) = desc.rfind("[vol:") else {
        return (desc.to_string(), None, muted);
    };
    let name = desc[..idx].trim().to_string();
    let vol_part = desc[idx + 5..].trim_end_matches(']').trim();
    let vol_token = vol_part.split_whitespace().next();
    let vol = vol_token.and_then(|t| t.parse::<f64>().ok());
    (name, vol, muted)
}

fn build_pipewire_snapshot(meta: &str, status: &str) -> PipeWireSnapshot {
    let (clock_rate, allowed_rates, quantum) = parse_pw_metadata_settings(meta);
    let parsed = parse_wpctl_status_full(status);
    let fosi_sink = parsed
        .sinks
        .iter()
        .find(|s| is_fosi_hardware_sink_name(&s.name));
    let fosi_sink_id = fosi_sink.map(|s| s.id);
    let default_sink_is_fosi = fosi_sink.is_some_and(|s| s.is_default);

    let cfg_dir = resolve_config_home();
    let (has_user_peq_conf, has_user_comms_conf, has_user_rates_conf) = cfg_dir
        .map(|d| {
            let pw = d.join("pipewire/pipewire.conf.d");
            (
                pw.join("60-fosi-c3-peq.conf").exists(),
                pw.join("61-fosi-c3-comms.conf").exists(),
                pw.join("50-fosi-c3-rates.conf").exists(),
            )
        })
        .unwrap_or((false, false, false));

    PipeWireSnapshot {
        clock_rate,
        allowed_rates,
        quantum,
        sinks: parsed.sinks,
        fosi_sink_id,
        default_sink_is_fosi,
        default_source_present: parsed.default_source_present,
        fosi_source_present: parsed.fosi_source_present,
        fosi_source_id: parsed.fosi_source_id,
        fosi_source_volume: parsed.fosi_source_volume,
        fosi_source_muted: parsed.fosi_source_muted,
        has_user_peq_conf,
        has_user_comms_conf,
        has_user_rates_conf,
    }
}

fn build_pipewire_snapshot_checked(meta: &str, status: &str) -> io::Result<PipeWireSnapshot> {
    let snap = build_pipewire_snapshot(meta, status);
    if snap.sinks.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wpctl status parsed 0 sinks (refusing unguarded operation)",
        ));
    }
    Ok(snap)
}

/// Fail-closed PipeWire probe for safety-critical workflows (`NO-HDMI-BLAST-001`).
pub fn probe_pipewire_checked() -> io::Result<PipeWireSnapshot> {
    let meta = run_capture_timeout("pw-metadata", &["-n", "settings"], PW_CMD_TIMEOUT_SECS)
        .unwrap_or_default();
    let status = run_capture_timeout("wpctl", &["status"], PW_CMD_TIMEOUT_SECS)?;
    build_pipewire_snapshot_checked(&meta, &status)
}

pub fn probe_pipewire() -> PipeWireSnapshot {
    let meta = run_capture_timeout("pw-metadata", &["-n", "settings"], PW_CMD_TIMEOUT_SECS)
        .unwrap_or_default();
    let status = run_capture_timeout("wpctl", &["status"], PW_CMD_TIMEOUT_SECS).unwrap_or_default();
    build_pipewire_snapshot(&meta, &status)
}

/// Converts `wpctl status` cubic perceptual volume (`v = linear^(1/3)`) to dB (`60 * log10(v)`).
pub fn volume_wpctl_cubic_to_db(vol: f64) -> f64 {
    if vol <= 0.0 {
        return f64::NEG_INFINITY;
    }
    60.0 * vol.log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_stream0_format() {
        let sample = "\
Playback:
  Status: Stop
    Format: S32_LE
    Rates: 44100, 48000, 96000, 384000
    Format: DSD_U32_BE
    Rates: 44100, 384000
";
        let info = parse_alsa_stream0(sample);
        assert!(!info.running);
        assert!(!info.has_capture_stream);
        assert_eq!(info.formats, vec!["S32_LE", "DSD_U32_BE"]);
        assert_eq!(info.supported_rates, vec![44100, 48000, 96000, 384000]);
        assert!(parse_alsa_hw_params("closed\n").is_none());
        let hw = parse_alsa_hw_params(
            "access: MMAP_INTERLEAVED\nformat: S32_LE\nchannels: 2\nrate: 192000 (192000/1)\nperiod_size: 1024\nbuffer_size: 4096\n",
        )
        .unwrap();
        assert_eq!(hw.format, "S32_LE");
        assert_eq!(hw.rate_hz, 192000);
        assert_eq!(hw.channels, 2);
        assert_eq!(hw.period_size, Some(1024));
    }

    #[test]
    fn parses_pw_metadata_and_wpctl_status() {
        let meta = "update: id:0 key:'clock.rate' value:'48000' type:''\n\
                    update: id:0 key:'clock.allowed-rates' value:'[ 48000 ]' type:''\n\
                    update: id:0 key:'clock.quantum' value:'1024' type:''\n";
        let (rate, allowed, quantum) = parse_pw_metadata_settings(meta);
        assert_eq!(rate, Some(48000));
        assert_eq!(allowed, vec![48000]);
        assert_eq!(quantum, Some(1024));

        let wp = "\
Audio
 ├─ Sinks:
 │      73. GM204 HDMI [DELL U2722DE] [vol: 1.00]
 │  *   86. Fosi Audio C3 Digital Stereo (IEC958) [vol: 0.59]
 ├─ Sources:
 │      53. Built-in Audio Analog Stereo [vol: 1.00]
 ├─ Filters:
";
        let (sinks, def_src, fosi_src) = parse_wpctl_status(wp);
        assert_eq!(sinks.len(), 2);
        assert!(sinks[1].is_default);
        assert_eq!(sinks[1].volume_linear, Some(0.59));
        assert!(!def_src);
        assert!(!fosi_src);
        assert!((volume_wpctl_cubic_to_db(0.59) - (-13.75)).abs() < 0.05);
    }

    #[test]
    fn parses_fosi_source_card_name_and_unmuted_fallbacks() {
        let wp = "\
Audio
 ├─ Sinks:
 │  *   51. GM204 HDMI [DELL U2722DE] [vol: 0.80]
 │      52. Built-in Audio IEC958 [vol: 0.40 MUTED]
 │      85. Fosi Audio C3 Analog Stereo [vol: 1.00]
 ├─ Sources:
 │      53. Built-in Audio Analog Stereo [vol: 1.00]
 │  *   86. Fosi Audio C3 Analog Stereo [vol: 0.72]
 ├─ Filters:
";
        let full = parse_wpctl_status_full(wp);
        assert_eq!(full.fosi_source_id, Some(86));
        assert_eq!(full.fosi_source_volume, Some(0.72));
        assert!(!full.fosi_source_muted);
        assert!(full.default_source_present);
        assert!(full.fosi_source_present);
        // Includes HDMI at 0.80 (< 0.95!), excludes muted 52 and Fosi 85.
        assert_eq!(non_fosi_unmuted_sink_ids(&full.sinks), vec![51]);

        let cards_uac1 = "\
43\talsa_card.pci-0000_01_00.1\talsa
307\talsa_card.usb-XMOS_Fosi_Audio_C3-00\talsa
";
        assert_eq!(
            parse_fosi_pw_card_name(cards_uac1).as_deref(),
            Some("alsa_card.usb-XMOS_Fosi_Audio_C3-00")
        );
        let cards_uac2 = "308\talsa_card.usb-Fosi_Fosi_Audio_C3-00\talsa\n";
        assert_eq!(
            parse_fosi_pw_card_name(cards_uac2).as_deref(),
            Some("alsa_card.usb-Fosi_Fosi_Audio_C3-00")
        );
        assert_eq!(
            parse_fosi_pw_card_name("1\t-fosi-bad\talsa\n2\talsa_card.fosi;rm\talsa\n"),
            None
        );
        assert_eq!(format_pw_volume_arg(f64::NAN), "0.00");
        assert_eq!(format_pw_volume_arg(f64::INFINITY), "0.00");
        assert_eq!(format_pw_volume_arg(1.8), "1.00");
        assert_eq!(format_pw_volume_arg(-0.3), "0.00");
        assert_eq!(format_pw_volume_arg(0.65), "0.65");
    }

    #[test]
    fn checked_snapshot_fails_closed_on_zero_sinks_and_ignores_filter_chain() {
        for empty in [
            "",
            "garbled localized output\n",
            "Audio\n ├─ Sinks:\n ├─ Sources:\n",
        ] {
            let err = build_pipewire_snapshot_checked("", empty).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "empty={empty:?}");
        }

        let wp = "\
Audio
 ├─ Sinks:
 │  *   42. Fosi C3 Hybrid PEQ (MMX 330 Pro) [vol: 1.00]
 │      85. Fosi Audio C3 Analog Stereo [vol: 0.70]
 │      51. GM204 HDMI [vol: 0.90]
 ├─ Filters:
";
        let snap = build_pipewire_snapshot_checked("", wp).unwrap();
        assert_eq!(snap.fosi_sink_id, Some(85));
        assert!(!snap.default_sink_is_fosi);
        assert!(is_fosi_filter_chain_sink_name(
            "Fosi C3 Hybrid PEQ (MMX 330 Pro)"
        ));
        assert!(is_fosi_filter_chain_sink_name(
            "Fosi C3 Comms Clarity (MMX 330 PRO)"
        ));
        assert!(is_fosi_filter_chain_sink_name("effect_input.fosi_c3_comms"));
        assert!(!is_fosi_hardware_sink_name(
            "Fosi C3 Hybrid PEQ (MMX 330 Pro)"
        ));
        assert!(!is_fosi_hardware_sink_name(
            "Fosi C3 Comms Clarity (MMX 330 PRO)"
        ));
        assert!(is_fosi_hardware_sink_name("Fosi Audio C3 Analog Stereo"));

        assert!(is_fosi_filter_chain_source_name(
            "effect_output.fosi_c3_mic_mono"
        ));
        assert!(is_fosi_filter_chain_source_name(
            "Fosi C3 Mic Hygiene (Mono)"
        ));
        assert!(is_fosi_filter_chain_source_name("Fosi C3 Comms Mic (Mono)"));
        assert!(!is_fosi_filter_chain_source_name(
            "alsa_input.usb-XMOS_Fosi_Audio_C3-00.analog-stereo"
        ));
        assert!(!is_fosi_hardware_source_name(
            "effect_output.fosi_c3_mic_mono"
        ));
        assert!(is_fosi_hardware_source_name(
            "alsa_input.usb-XMOS_Fosi_Audio_C3-00.analog-stereo"
        ));

        let wp_with_virtual_mic = "\
Audio
 ├─ Sinks:
 │      85. Fosi Audio C3 Analog Stereo [vol: 1.00]
 ├─ Sources:
 │  *   90. Fosi C3 Mic Hygiene (Mono) [vol: 1.00]
 │      91. Fosi Audio C3 Analog Stereo [vol: 0.45 MUTED]
 ├─ Filters:
";
        let parsed_vm = parse_wpctl_status_full(wp_with_virtual_mic);
        assert!(parsed_vm.fosi_source_present);
        assert_eq!(parsed_vm.fosi_source_id, Some(91));
        assert_eq!(parsed_vm.fosi_source_volume, Some(0.45));
        assert!(parsed_vm.fosi_source_muted);

        let sources_short = "\
90\teffect_output.fosi_c3_mic_mono\tPipeWire\tfloat32le 1ch 48000Hz\tRUNNING
91\talsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo.monitor\tPipeWire\ts24le 2ch 48000Hz\tIDLE
92\talsa_input.usb-XMOS_Fosi_Audio_C3-00.analog-stereo\tPipeWire\ts24le 2ch 48000Hz\tSUSPENDED
";
        assert_eq!(
            parse_fosi_pw_source_name(sources_short).as_deref(),
            Some("alsa_input.usb-XMOS_Fosi_Audio_C3-00.analog-stereo")
        );
        assert_eq!(
            parse_fosi_pw_source_name("1\talsa_input.fosi;bad\tPipeWire\n"),
            None
        );

        let sinks_short = "\
42\teffect_input.fosi_c3_peq\tPipeWire\tfloat32le 2ch 48000Hz\tRUNNING
85\talsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo\tPipeWire\ts24le 2ch 48000Hz\tSUSPENDED
";
        assert_eq!(
            parse_fosi_pw_sink_name(sinks_short).as_deref(),
            Some("alsa_output.usb-XMOS_Fosi_Audio_C3-00.analog-stereo")
        );
        let sinks_uac2 = "86\talsa_output.usb-Fosi_Fosi_Audio_C3-00.iec958-stereo\tPipeWire\ts32le 2ch 96000Hz\tIDLE\n";
        assert_eq!(
            parse_fosi_pw_sink_name(sinks_uac2).as_deref(),
            Some("alsa_output.usb-Fosi_Fosi_Audio_C3-00.iec958-stereo")
        );
        assert_eq!(
            parse_fosi_pw_sink_name("1\talsa_output.fosi;bad\tPipeWire\n"),
            None
        );
        assert!(!is_safe_pw_object_name(""));
        assert!(!is_safe_pw_object_name("-alsa_output.fosi"));
        assert!(is_safe_pw_object_name(
            "alsa_output.usb-Fosi_Audio_C3-00.analog-stereo"
        ));

        assert_eq!(
            resolve_config_home_from(
                Some(OsStr::new("relative/cfg")),
                Some(OsStr::new("/home/u"))
            ),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(
            resolve_config_home_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(
            resolve_config_home_from(Some(OsStr::new("/abs/cfg")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/abs/cfg"))
        );
        assert_eq!(
            resolve_config_home_from(Some(OsStr::new("rel")), Some(OsStr::new("rel-home"))),
            None
        );
        assert_eq!(resolve_config_home_from(None, Some(OsStr::new(""))), None);
        assert_eq!(
            resolve_state_home_from(
                Some(OsStr::new("relative/state")),
                Some(OsStr::new("/home/u"))
            ),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        assert_eq!(
            resolve_state_home_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        assert_eq!(
            resolve_state_home_from(Some(OsStr::new("/abs/state")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/abs/state"))
        );
        assert_eq!(
            resolve_state_home_from(Some(OsStr::new("rel")), Some(OsStr::new("rel-home"))),
            None
        );
        assert_eq!(resolve_state_home_from(None, Some(OsStr::new(""))), None);
    }
}
