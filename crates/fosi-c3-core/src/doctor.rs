use crate::audio::{AlsaStreamInfo, PipeWireSnapshot, volume_wpctl_cubic_to_db};
use crate::hid::DeviceStatus;
use crate::mic::evaluate_mic_readiness;
use crate::peq::{AudioPluginAvailability, CompressorPlugin, worst_case_peak_boost_db};
use crate::pipewire_hygiene::{CommsHygieneCheck, check_comms_hygiene_conflicts};
use crate::proto::EqBand;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    Ok,
    Notice,
    Warn,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdviceCategory {
    System,
    Calls,
    Music,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticItem {
    pub id: String,
    pub category: AdviceCategory,
    pub severity: Severity,
    pub title: String,
    pub detail: String,
    pub fix_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema_version: u32,
    pub grade: String,
    pub calls_grade: String,
    pub music_grade: String,
    pub items: Vec<DiagnosticItem>,
}

pub struct DoctorInput<'a> {
    pub udev_rule_present: bool,
    pub device_status: Option<&'a DeviceStatus>,
    pub active_preset_bands: Option<&'a [EqBand]>,
    pub holders: &'a [(u32, String)],
    pub alsa: Option<&'a AlsaStreamInfo>,
    pub pipewire: &'a PipeWireSnapshot,
    pub audio_plugins: Option<&'a AudioPluginAvailability>,
}

/// Declarative rule interface (Option C): each check stays isolated and easy to patch.
pub trait DiagnosticRule {
    fn id(&self) -> &'static str;
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem>;
}

struct UdevRule;
impl DiagnosticRule for UdevRule {
    fn id(&self) -> &'static str {
        "udev_rule"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        if input.udev_rule_present {
            vec![DiagnosticItem {
                id: "udev_rule".into(),
                category: AdviceCategory::System,
                severity: Severity::Ok,
                title: "udev access rule".into(),
                detail: "/etc/udev/rules.d/65-fosi-c3-uaccess.rules installed".into(),
                fix_hint: None,
            }]
        } else {
            vec![DiagnosticItem {
                id: "udev_rule".into(),
                category: AdviceCategory::System,
                severity: Severity::Critical,
                title: "udev access rule missing".into(),
                detail: "Non-root access to Fosi C3 hidraw requires 65-fosi-c3-uaccess.rules".into(),
                fix_hint: Some(
                    "sudo install -m 644 packaging/65-fosi-c3-uaccess.rules /etc/udev/rules.d/ && sudo udevadm control --reload"
                        .into(),
                ),
            }]
        }
    }
}

struct ContentionRule;
impl DiagnosticRule for ContentionRule {
    fn id(&self) -> &'static str {
        "hid_contention"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        if input.holders.is_empty() {
            vec![DiagnosticItem {
                id: "hid_contention".into(),
                category: AdviceCategory::System,
                severity: Severity::Ok,
                title: "HID exclusive access".into(),
                detail: "No competing process holds /dev/hidrawN".into(),
                fix_hint: None,
            }]
        } else {
            let list = input
                .holders
                .iter()
                .map(|(pid, comm)| format!("{comm}({pid})"))
                .collect::<Vec<_>>()
                .join(", ");
            vec![DiagnosticItem {
                id: "hid_contention".into(),
                category: AdviceCategory::System,
                severity: Severity::Warn,
                title: "Competing HID process detected".into(),
                detail: format!(
                    "Open handle(s) on C3 hidraw: {list} (e.g. cc.fosiaudio.com WebHID tab)"
                ),
                fix_hint: Some(
                    "Close the cc.fosiaudio.com browser tab so HID replies do not collide".into(),
                ),
            }]
        }
    }
}

struct FirmwareAndUacRule;
impl DiagnosticRule for FirmwareAndUacRule {
    fn id(&self) -> &'static str {
        "firmware_uac"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        let Some(st) = input.device_status else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let fw_sev = if st.write_certified {
            Severity::Ok
        } else {
            Severity::Warn
        };
        out.push(DiagnosticItem {
            id: "firmware".into(),
            category: AdviceCategory::System,
            severity: fw_sev,
            title: format!(
                "Firmware {} ({:04x}:{:04x})",
                st.firmware, st.vendor_id, st.product_id
            ),
            detail: if st.write_certified {
                format!(
                    "Write-certified lineage; {} EQ slots ({} RO + {} RW)",
                    st.eq_count.total,
                    st.eq_count.predefined,
                    st.eq_count.custom_count()
                )
            } else {
                "Untested firmware — writes blocked (UNKNOWN-FW-READONLY-001)".into()
            },
            fix_hint: None,
        });

        if st.uac_mode.is_uac1() {
            let cap_bits = if st.firmware.supports_uac1_24bit() {
                "24-bit/48 kHz"
            } else {
                "16-bit/48 kHz"
            };
            out.push(DiagnosticItem {
                id: "uac_mode_music".into(),
                category: AdviceCategory::Music,
                severity: Severity::Warn,
                title: format!("Music capped by UAC 1.0 ({cap_bits})"),
                detail: "UAC 1.0 enables the USB mic, but disables 32-bit, 96-384 kHz Hi-Res & DSD"
                    .into(),
                fix_hint: Some(
                    "Run `fosi-c3 uac set 2` (safe NO-HDMI-BLAST-001 switch) for UAC 2.0 when listening to music"
                        .into(),
                ),
            });
            out.push(DiagnosticItem {
                id: "double_ai_nr_reminder".into(),
                category: AdviceCategory::Calls,
                severity: Severity::Notice,
                title: "Avoid double AI noise suppression".into(),
                detail: "If C3's rear MIC NC switch is ON, turn OFF noise suppression inside Teams/Meet/Zoom to avoid robotic voice".into(),
                fix_hint: Some("Run `fosi-c3 mic-check --hear` before important calls".into()),
            });
        } else {
            out.push(DiagnosticItem {
                id: "uac_mode_calls".into(),
                category: AdviceCategory::Calls,
                severity: Severity::Warn,
                title: "C3 USB microphone disabled in UAC 2.0".into(),
                detail: "Fosi C3 only exposes its microphone, AI NR & StepSense/7.1 in UAC 1.0"
                    .into(),
                fix_hint: Some(
                    "Run `fosi-c3 uac set 1` (safe NO-HDMI-BLAST-001 switch) before online meetings"
                        .into(),
                ),
            });
        }
        out
    }
}

struct EqHeadroomRule;
impl DiagnosticRule for EqHeadroomRule {
    fn id(&self) -> &'static str {
        "eq_headroom"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        let Some(st) = input.device_status else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(bands) = input.active_preset_bands {
            let peak = worst_case_peak_boost_db(bands, &[44_100.0, 48_000.0, 96_000.0]);
            let net = f64::from(st.active_preset.preamp_db) + peak;
            if st.eq_enabled && net > 0.05 {
                out.push(DiagnosticItem {
                    id: "eq_clipping".into(),
                    category: AdviceCategory::Music,
                    severity: Severity::Warn,
                    title: format!(
                        "Active EQ '{}' clips by +{net:.2} dB",
                        st.active_preset.display_name()
                    ),
                    detail: format!(
                        "Preamp is {} dB but worst-case biquad boost is +{peak:.2} dB",
                        st.active_preset.preamp_db
                    ),
                    fix_hint: Some(format!(
                        "Run `fosi-c3 eq copy-safe {} {}` for a non-clipping copy",
                        st.active_preset.index, st.eq_count.predefined
                    )),
                });
            }
        }
        out
    }
}

struct CommsHygieneAndPluginsRule;
impl DiagnosticRule for CommsHygieneAndPluginsRule {
    fn id(&self) -> &'static str {
        "comms_hygiene"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        let mut out = Vec::new();
        let st = input.device_status;
        let check = CommsHygieneCheck {
            hw_eq_enabled: st.is_some_and(|s| s.eq_enabled),
            hw_fps_eq_enabled: st.and_then(|s| s.fps_module_enable).is_some_and(|m| m.eq),
            pw_hybrid_peq_active: input.pipewire.has_user_peq_conf,
            pw_comms_clarity_active: input.pipewire.has_user_comms_conf,
            hw_ai_nr: st.and_then(|s| s.ns_process).unwrap_or(false),
            pw_rnnoise: false,
            app_nr: false,
            pw_aec: false,
            app_aec: false,
            game_mode: if input.pipewire.has_user_comms_conf {
                st.map(|s| s.game_mode)
            } else {
                None
            },
        };
        let conflicts = check_comms_hygiene_conflicts(&check);
        let mut has_double_eq = false;
        for msg in &conflicts {
            if msg.starts_with("NO-DOUBLE-EQ") {
                has_double_eq = true;
                out.push(DiagnosticItem {
                    id: "double_eq".into(),
                    category: AdviceCategory::Music,
                    severity: Severity::Warn,
                    title: "Double-EQ active (NO-DOUBLE-EQ-001)".into(),
                    detail: msg.clone(),
                    fix_hint: Some(
                        "Run `fosi-c3 eq enable off` or `fosi-c3 mode restore` to resolve double EQ"
                            .into(),
                    ),
                });
            } else if msg.starts_with("DOUBLE-NR") {
                out.push(DiagnosticItem {
                    id: "double_nr".into(),
                    category: AdviceCategory::Calls,
                    severity: Severity::Warn,
                    title: "Double noise reduction detected (DOUBLE-NR)".into(),
                    detail: msg.clone(),
                    fix_hint: Some("Keep only one NR stage (HW AI NR, RNNoise, or app)".into()),
                });
            } else if msg.starts_with("DOUBLE-AEC") {
                out.push(DiagnosticItem {
                    id: "double_aec".into(),
                    category: AdviceCategory::Calls,
                    severity: Severity::Warn,
                    title: "Double echo cancellation detected (DOUBLE-AEC)".into(),
                    detail: msg.clone(),
                    fix_hint: Some("Keep only one AEC stage (PipeWire or app)".into()),
                });
            } else if msg.starts_with("WORK-CALL-DSP") {
                out.push(DiagnosticItem {
                    id: "work_call_dsp".into(),
                    category: AdviceCategory::Calls,
                    severity: Severity::Warn,
                    title: "Spatial/FPS DSP active with Comms Clarity".into(),
                    detail: msg.clone(),
                    fix_hint: Some("Run `fosi-c3 game off` before joining a call".into()),
                });
            }
        }
        if input.pipewire.has_user_comms_conf && !has_double_eq {
            out.push(DiagnosticItem {
                id: "pw_comms_conf".into(),
                category: AdviceCategory::Calls,
                severity: Severity::Ok,
                title: "Comms Clarity filter-chain configured".into(),
                detail: "61-fosi-c3-comms.conf present (run `fosi-c3 mode restore` to remove)"
                    .into(),
                fix_hint: None,
            });
        }
        if let Some(plugins) = input.audio_plugins {
            match plugins.preferred_compressor() {
                Some(CompressorPlugin::LspLv2Stereo) => out.push(DiagnosticItem {
                    id: "comms_plugins".into(),
                    category: AdviceCategory::Calls,
                    severity: Severity::Ok,
                    title: "Comms Clarity compressor plugin available".into(),
                    detail: "Detected LSP LV2 stereo compressor".into(),
                    fix_hint: None,
                }),
                Some(CompressorPlugin::SwhLadspaSc4) => out.push(DiagnosticItem {
                    id: "comms_plugins".into(),
                    category: AdviceCategory::Calls,
                    severity: Severity::Ok,
                    title: "Comms Clarity compressor plugin available".into(),
                    detail: "Detected SWH SC4 LADSPA compressor".into(),
                    fix_hint: None,
                }),
                None => out.push(DiagnosticItem {
                    id: "comms_plugins".into(),
                    category: AdviceCategory::Calls,
                    severity: Severity::Notice,
                    title: "Stage 4 compressor plugins not installed".into(),
                    detail: "No lsp-plugins/swh-plugins found; Comms Clarity uses graceful EQ-only fallback".into(),
                    fix_hint: Some("Optional: install lsp-plugins or swh-plugins for Stage 4 dynamics".into()),
                }),
            }
        }
        out
    }
}

struct AlsaAndRatesRule;
impl DiagnosticRule for AlsaAndRatesRule {
    fn id(&self) -> &'static str {
        "alsa_rates"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        let Some(alsa) = input.alsa else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let active_fmt = alsa
            .hw_params
            .as_ref()
            .map(|h| format!(" | Live: {} {} Hz", h.format, h.rate_hz))
            .unwrap_or_else(|| " | Live: idle".into());

        if alsa.clock_valid == Some(false) {
            out.push(DiagnosticItem {
                id: "clock_validity".into(),
                category: AdviceCategory::Music,
                severity: Severity::Critical,
                title: "Fosi internal clock NOT locked".into(),
                detail: format!("ALSA 'Fosi Internal Clock Validity' reported off{active_fmt}"),
                fix_hint: Some("Reconnect USB cable or toggle UAC mode".into()),
            });
        } else if alsa.clock_valid == Some(true) {
            out.push(DiagnosticItem {
                id: "clock_validity".into(),
                category: AdviceCategory::Music,
                severity: Severity::Ok,
                title: "Hardware clock locked".into(),
                detail: format!(
                    "Formats: {}; Rates: {:?} Hz{active_fmt}",
                    alsa.formats.join(", "),
                    alsa.supported_rates
                ),
                fix_hint: None,
            });
        }
        if alsa.supported_rates.len() > 2 && input.pipewire.allowed_rates.len() <= 1 {
            let (title, detail, fix_hint) = if input.pipewire.has_user_rates_conf {
                (
                    "PipeWire still uses 48 kHz (config not active in memory)".into(),
                    format!(
                        "50-fosi-c3-rates.conf exists on disk, but live clock.allowed-rates = {:?}",
                        input.pipewire.allowed_rates
                    ),
                    "Run `fosi-c3 pipewire tune-rates` (applies live via pw-metadata) or restart PipeWire"
                        .into(),
                )
            } else {
                (
                    "PipeWire forces resampling to 48 kHz".into(),
                    format!(
                        "clock.allowed-rates = {:?}, while C3 supports {:?} Hz natively",
                        input.pipewire.allowed_rates, alsa.supported_rates
                    ),
                    "Run `fosi-c3 pipewire tune-rates` (writes config & applies live via pw-metadata)"
                        .into(),
                )
            };
            out.push(DiagnosticItem {
                id: "pw_allowed_rates".into(),
                category: AdviceCategory::Music,
                severity: Severity::Warn,
                title,
                detail,
                fix_hint: Some(fix_hint),
            });
        }
        out
    }
}

struct PipeWireVolumeAndMicRule;
impl DiagnosticRule for PipeWireVolumeAndMicRule {
    fn id(&self) -> &'static str {
        "pipewire_volume_mic"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        let mut out = Vec::new();
        if let Some(fosi_sink) = input
            .pipewire
            .sinks
            .iter()
            .find(|s| s.name.to_ascii_lowercase().contains("fosi"))
            && let Some(vol) = fosi_sink.volume_linear
        {
            let db = volume_wpctl_cubic_to_db(vol);
            if vol > 1.001 {
                out.push(DiagnosticItem {
                    id: "pw_clipping".into(),
                    category: AdviceCategory::Music,
                    severity: Severity::Critical,
                    title: format!("PipeWire software boost (+{db:.2} dB clipping!)"),
                    detail: format!("Sink volume is {:.0}% (> 100%)", vol * 100.0),
                    fix_hint: Some("Lower PipeWire sink volume to <= 100%".into()),
                });
            } else if vol < 0.99 {
                let extra = if let Some(st) = input.device_status
                    && let Some(hw_db) = st.volume.attenuation_db()
                {
                    format!(" + C3 HW {hw_db:.1} dB")
                } else {
                    String::new()
                };
                out.push(DiagnosticItem {
                    id: "double_attenuation".into(),
                    category: AdviceCategory::Music,
                    severity: Severity::Warn,
                    title: format!("Double attenuation (PipeWire {db:.2} dB{extra})"),
                    detail: format!(
                        "PipeWire sink is at {:.0}% software volume. Do NOT jump PipeWire to 100% (or Pro Audio) without lowering C3 hardware volume first!",
                        vol * 100.0
                    ),
                    fix_hint: Some("Run `fosi-c3 pipewire stage-unity` (lowers HW first safely)".into()),
                });
            }
        }
        if input.alsa.is_some_and(|a| a.has_capture_stream) && !input.pipewire.fosi_source_present {
            out.push(DiagnosticItem {
                id: "uac1_mic_hidden_by_profile".into(),
                category: AdviceCategory::Calls,
                severity: Severity::Critical,
                title: "C3 microphone hidden by output-only PipeWire profile!".into(),
                detail: "ALSA exposes C3 Capture (UAC 1.0), yet no Fosi source appears in PipeWire (stuck on output-only profile such as iec958-stereo)".into(),
                fix_hint: Some("Run `fosi-c3 pipewire enable-duplex`".into()),
            });
        }
        if !input.pipewire.default_source_present {
            out.push(DiagnosticItem {
                id: "mic_default_source".into(),
                category: AdviceCategory::Calls,
                severity: Severity::Warn,
                title: "No default PipeWire microphone set".into(),
                detail: "Apps may grab a silent, disconnected or low-quality mic on calls".into(),
                fix_hint: Some(
                    "Select your headset mic in KDE Audio settings or run `fosi-c3 mic-check`"
                        .into(),
                ),
            });
        }
        if input.pipewire.fosi_source_present
            && let Some(msg) = evaluate_mic_readiness(
                input.pipewire.fosi_source_volume,
                input.pipewire.fosi_source_muted,
            )
        {
            out.push(DiagnosticItem {
                id: "mic_readiness".into(),
                category: AdviceCategory::Calls,
                severity: Severity::Warn,
                title: "C3 microphone needs attention".into(),
                detail: msg,
                fix_hint: Some(
                    "Adjust C3 mic mute/volume in PipeWire or KDE Audio settings".into(),
                ),
            });
        }
        out
    }
}

struct LoudFallbackSinkRule;
impl DiagnosticRule for LoudFallbackSinkRule {
    fn id(&self) -> &'static str {
        "hdmi_fallback_loud"
    }
    fn evaluate(&self, input: &DoctorInput<'_>) -> Vec<DiagnosticItem> {
        if let Some(hdmi) = input.pipewire.sinks.iter().find(|s| {
            !s.muted
                && s.name.to_ascii_lowercase().contains("hdmi")
                && s.volume_linear.is_some_and(|v| v >= 0.95)
        }) {
            vec![DiagnosticItem {
                id: "hdmi_fallback_loud".into(),
                category: AdviceCategory::System,
                severity: Severity::Warn,
                title: "Loud HDMI fallback sink detected".into(),
                detail: format!(
                    "'{}' is unmuted at >= 95% volume and may steal playback during 7.1/UAC re-enumeration",
                    hdmi.name
                ),
                fix_hint: Some(
                    "Lower or disable unused monitor HDMI audio output in PipeWire/KDE".into(),
                ),
            }]
        } else {
            Vec::new()
        }
    }
}

/// Evaluates all registered declarative `DiagnosticRule` modules.
pub fn evaluate_doctor(input: &DoctorInput<'_>) -> DoctorReport {
    let rules: [&dyn DiagnosticRule; 8] = [
        &UdevRule,
        &ContentionRule,
        &FirmwareAndUacRule,
        &EqHeadroomRule,
        &CommsHygieneAndPluginsRule,
        &AlsaAndRatesRule,
        &PipeWireVolumeAndMicRule,
        &LoudFallbackSinkRule,
    ];
    let mut items = Vec::new();
    for rule in rules {
        items.extend(rule.evaluate(input));
    }
    let grade = compute_grade_slice(&items).to_string();
    let calls_grade = compute_grade_for(&items, AdviceCategory::Calls).to_string();
    let music_grade = compute_grade_for(&items, AdviceCategory::Music).to_string();
    DoctorReport {
        schema_version: 1,
        grade,
        calls_grade,
        music_grade,
        items,
    }
}

fn compute_grade_for(items: &[DiagnosticItem], cat: AdviceCategory) -> &'static str {
    let subset: Vec<&DiagnosticItem> = items
        .iter()
        .filter(|i| i.category == cat || i.category == AdviceCategory::System)
        .collect();
    let crit = subset
        .iter()
        .filter(|i| i.severity == Severity::Critical)
        .count();
    let warn = subset
        .iter()
        .filter(|i| i.severity == Severity::Warn)
        .count();
    grade_from_counts(crit, warn)
}

fn compute_grade_slice(items: &[DiagnosticItem]) -> &'static str {
    let crit = items
        .iter()
        .filter(|i| i.severity == Severity::Critical)
        .count();
    let warn = items
        .iter()
        .filter(|i| i.severity == Severity::Warn)
        .count();
    grade_from_counts(crit, warn)
}

fn grade_from_counts(crit: usize, warn: usize) -> &'static str {
    if crit > 0 {
        "D"
    } else if warn >= 3 {
        "C"
    } else if warn >= 1 {
        "B"
    } else {
        "A"
    }
}

pub fn udev_rule_exists(path: &Path) -> bool {
    path.exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::SinkSummary;
    use crate::proto::FilterType;

    #[test]
    fn doctor_flags_resampling_double_atten_hdmi_and_uac1_hidden_mic() {
        let alsa = AlsaStreamInfo {
            running: false,
            formats: vec!["S32_LE".into()],
            supported_rates: vec![44100, 48000, 96000, 192000],
            has_capture_stream: false,
            clock_valid: Some(true),
            hw_params: None,
        };
        let pw = PipeWireSnapshot {
            clock_rate: Some(48000),
            allowed_rates: vec![48000],
            quantum: Some(1024),
            sinks: vec![
                SinkSummary {
                    id: 73,
                    name: "GM204 HDMI [DELL]".into(),
                    is_default: false,
                    volume_linear: Some(1.0),
                    muted: false,
                },
                SinkSummary {
                    id: 86,
                    name: "Fosi Audio C3".into(),
                    is_default: true,
                    volume_linear: Some(0.59),
                    muted: false,
                },
            ],
            fosi_sink_id: Some(86),
            default_sink_is_fosi: true,
            default_source_present: false,
            fosi_source_present: false,
            fosi_source_id: None,
            fosi_source_volume: None,
            fosi_source_muted: false,
            has_user_peq_conf: false,
            has_user_comms_conf: false,
            has_user_rates_conf: false,
        };
        let report = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: None,
            active_preset_bands: None,
            holders: &[],
            alsa: Some(&alsa),
            pipewire: &pw,
            audio_plugins: None,
        });
        assert_eq!(report.music_grade, "C");
        assert_eq!(report.calls_grade, "B");
        assert!(
            !report
                .items
                .iter()
                .any(|i| i.id == "uac1_mic_hidden_by_profile")
        );

        let mut alsa_uac1 = alsa.clone();
        alsa_uac1.has_capture_stream = true;
        let report_uac1 = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: None,
            active_preset_bands: None,
            holders: &[],
            alsa: Some(&alsa_uac1),
            pipewire: &pw,
            audio_plugins: None,
        });
        assert_eq!(report_uac1.calls_grade, "D");
        assert!(
            report_uac1
                .items
                .iter()
                .any(|i| i.id == "uac1_mic_hidden_by_profile")
        );

        let mut pw_stale = pw.clone();
        pw_stale.has_user_rates_conf = true;
        let report_stale = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: None,
            active_preset_bands: None,
            holders: &[],
            alsa: Some(&alsa),
            pipewire: &pw_stale,
            audio_plugins: None,
        });
        let rate_item = report_stale
            .items
            .iter()
            .find(|i| i.id == "pw_allowed_rates")
            .unwrap();
        assert!(rate_item.title.contains("not active in memory"));
        assert!(rate_item.detail.contains("50-fosi-c3-rates.conf"));
    }

    #[test]
    fn doctor_returns_grade_a_when_clean() {
        let pw = PipeWireSnapshot {
            clock_rate: Some(48000),
            allowed_rates: vec![44100, 48000, 96000],
            quantum: Some(1024),
            sinks: vec![SinkSummary {
                id: 1,
                name: "Fosi Audio C3".into(),
                is_default: true,
                volume_linear: Some(1.0),
                muted: false,
            }],
            fosi_sink_id: Some(1),
            default_sink_is_fosi: true,
            default_source_present: true,
            fosi_source_present: false,
            fosi_source_id: None,
            fosi_source_volume: None,
            fosi_source_muted: false,
            has_user_peq_conf: false,
            has_user_comms_conf: false,
            has_user_rates_conf: true,
        };
        let report = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: None,
            active_preset_bands: Some(&[EqBand {
                index: 0,
                filter_type: FilterType::Off,
                freq_hz: 1000.0,
                q: 1.0,
                bandwidth: 1.0,
                gain_db: 0.0,
            }]),
            holders: &[],
            alsa: None,
            pipewire: &pw,
            audio_plugins: None,
        });
        assert_eq!(report.grade, "A");
        assert_eq!(report.calls_grade, "A");
        assert_eq!(report.music_grade, "A");
    }

    #[test]
    fn contention_rule_warns_for_external_holder_and_clears_when_empty() {
        let pw = PipeWireSnapshot {
            clock_rate: Some(48000),
            allowed_rates: vec![44100, 48000, 96000],
            quantum: Some(1024),
            sinks: Vec::new(),
            fosi_sink_id: None,
            default_sink_is_fosi: false,
            default_source_present: true,
            fosi_source_present: false,
            fosi_source_id: None,
            fosi_source_volume: None,
            fosi_source_muted: false,
            has_user_peq_conf: false,
            has_user_comms_conf: false,
            has_user_rates_conf: true,
        };
        let warn_holders = [(12345u32, "chromium".to_string())];
        let report_warn = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: None,
            active_preset_bands: None,
            holders: &warn_holders,
            alsa: None,
            pipewire: &pw,
            audio_plugins: None,
        });
        let item_warn = report_warn
            .items
            .iter()
            .find(|i| i.id == "hid_contention")
            .unwrap();
        assert_eq!(item_warn.severity, Severity::Warn);
        assert!(item_warn.detail.contains("chromium(12345)"));

        let report_ok = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: None,
            active_preset_bands: None,
            holders: &[],
            alsa: None,
            pipewire: &pw,
            audio_plugins: None,
        });
        let item_ok = report_ok
            .items
            .iter()
            .find(|i| i.id == "hid_contention")
            .unwrap();
        assert_eq!(item_ok.severity, Severity::Ok);
    }

    #[test]
    fn doctor_flags_comms_conf_conflicts_mic_readiness_and_plugins() {
        use crate::proto::GameMode;
        use crate::test_support::sample_device_status;

        let mut st = sample_device_status(true, crate::proto::GainMode::Low, true, 4);
        st.game_mode = GameMode::Spatial71;
        let pw_conflict = PipeWireSnapshot {
            clock_rate: Some(48_000),
            allowed_rates: vec![48_000],
            quantum: Some(1024),
            sinks: Vec::new(),
            fosi_sink_id: None,
            default_sink_is_fosi: false,
            default_source_present: true,
            fosi_source_present: true,
            fosi_source_id: Some(91),
            fosi_source_volume: Some(0.18),
            fosi_source_muted: false,
            has_user_peq_conf: true,
            has_user_comms_conf: true,
            has_user_rates_conf: true,
        };
        let no_plugins = AudioPluginAvailability::default();
        let report = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: Some(&st),
            active_preset_bands: None,
            holders: &[],
            alsa: None,
            pipewire: &pw_conflict,
            audio_plugins: Some(&no_plugins),
        });
        assert!(report.items.iter().any(|i| i.id == "double_eq"));
        assert!(report.items.iter().any(|i| i.id == "work_call_dsp"));
        assert!(report.items.iter().any(|i| i.id == "mic_readiness"));
        let plug_item = report
            .items
            .iter()
            .find(|i| i.id == "comms_plugins")
            .unwrap();
        assert_eq!(plug_item.severity, Severity::Notice);

        let st_clean = sample_device_status(true, crate::proto::GainMode::Low, false, 4);
        let pw_clean = PipeWireSnapshot {
            has_user_peq_conf: false,
            has_user_comms_conf: true,
            fosi_source_volume: Some(0.75),
            ..pw_conflict
        };
        let lsp = AudioPluginAvailability {
            has_lsp_compressor: true,
            ..AudioPluginAvailability::default()
        };
        let clean = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: Some(&st_clean),
            active_preset_bands: None,
            holders: &[],
            alsa: None,
            pipewire: &pw_clean,
            audio_plugins: Some(&lsp),
        });
        assert!(!clean.items.iter().any(|i| i.id == "double_eq"));
        assert!(!clean.items.iter().any(|i| i.id == "work_call_dsp"));
        assert!(!clean.items.iter().any(|i| i.id == "mic_readiness"));
        assert!(clean.items.iter().any(|i| i.id == "pw_comms_conf"));
        assert_eq!(CommsHygieneAndPluginsRule.id(), "comms_hygiene");
        let pw_no_comms = PipeWireSnapshot {
            has_user_comms_conf: false,
            ..pw_clean
        };
        let no_comms = evaluate_doctor(&DoctorInput {
            udev_rule_present: true,
            device_status: Some(&st_clean),
            active_preset_bands: None,
            holders: &[],
            alsa: None,
            pipewire: &pw_no_comms,
            audio_plugins: Some(&lsp),
        });
        assert!(!no_comms.items.iter().any(|i| i.id == "pw_comms_conf"));
        assert_eq!(
            clean
                .items
                .iter()
                .find(|i| i.id == "comms_plugins")
                .unwrap()
                .severity,
            Severity::Ok
        );
    }
}
