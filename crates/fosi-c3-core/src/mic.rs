use crate::exec::new_std_command;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::process::Stdio;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MicVerdict {
    Great,
    TooQuiet,
    Clipping,
    DeadChannel,
    HighNoiseFloor,
    Silent,
    LowSampleRate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MicCheckReport {
    pub sample_rate_hz: u32,
    pub duration_secs: f64,
    pub peak_dbfs_left: f64,
    pub peak_dbfs_right: f64,
    pub rms_dbfs_left: f64,
    pub rms_dbfs_right: f64,
    pub channel_imbalance_db: f64,
    pub clip_samples: usize,
    pub verdict: MicVerdict,
    pub summary: String,
    pub advice: Option<String>,
}

fn linear_to_dbfs(amp: f64) -> f64 {
    if amp <= 1e-9 {
        return -96.0;
    }
    (20.0 * amp.log10()).max(-96.0)
}

/// Pure analyzer for interleaved stereo `S16_LE` PCM frames (`[L0, R0, L1, R1, ...]`).
pub fn analyze_pcm_s16le_stereo(samples: &[i16], rate_hz: u32) -> MicCheckReport {
    let frames = samples.len() / 2;
    let duration_secs = if rate_hz > 0 {
        frames as f64 / f64::from(rate_hz)
    } else {
        0.0
    };

    let mut peak_l = 0.0_f64;
    let mut peak_r = 0.0_f64;
    let mut sum_sq_l = 0.0_f64;
    let mut sum_sq_r = 0.0_f64;
    let mut clip_samples = 0usize;

    for pair in samples.chunks_exact(2) {
        let l = f64::from(pair[0]).abs() / 32768.0;
        let r = f64::from(pair[1]).abs() / 32768.0;
        if pair[0].abs() >= 32700 || pair[1].abs() >= 32700 {
            clip_samples += 1;
        }
        peak_l = peak_l.max(l);
        peak_r = peak_r.max(r);
        sum_sq_l += l * l;
        sum_sq_r += r * r;
    }

    let rms_l = if frames > 0 {
        (sum_sq_l / frames as f64).sqrt()
    } else {
        0.0
    };
    let rms_r = if frames > 0 {
        (sum_sq_r / frames as f64).sqrt()
    } else {
        0.0
    };

    let peak_dbfs_left = linear_to_dbfs(peak_l);
    let peak_dbfs_right = linear_to_dbfs(peak_r);
    let rms_dbfs_left = linear_to_dbfs(rms_l);
    let rms_dbfs_right = linear_to_dbfs(rms_r);
    let max_peak = peak_dbfs_left.max(peak_dbfs_right);
    let max_rms = rms_dbfs_left.max(rms_dbfs_right);
    let channel_imbalance_db = (rms_dbfs_left - rms_dbfs_right).abs();

    let (verdict, summary, advice) = if rate_hz > 0 && rate_hz <= 16_000 {
        (
            MicVerdict::LowSampleRate,
            format!("Low voice rate ({rate_hz} Hz — telephony/BT HFP quality)"),
            Some("Switch away from Bluetooth HFP/HSP or use a wired USB mic (48 kHz)".into()),
        )
    } else if frames == 0 || max_peak < -60.0 {
        (
            MicVerdict::Silent,
            format!("No audio detected (peak {max_peak:.1} dBFS)"),
            Some(
                "Check physical mic mute switch, default source, or UAC 1.0/Duplex profile".into(),
            ),
        )
    } else if clip_samples >= 5 || max_peak >= -0.5 {
        (
            MicVerdict::Clipping,
            format!(
                "Microphone clipping! ({clip_samples} clipped frames, peak {max_peak:.1} dBFS)"
            ),
            Some("Lower mic input volume/gain until speech peaks around -12..-6 dBFS".into()),
        )
    } else if channel_imbalance_db >= 18.0 && max_rms > -50.0 {
        let dead = if rms_dbfs_left < rms_dbfs_right {
            "LEFT"
        } else {
            "RIGHT"
        };
        (
            MicVerdict::DeadChannel,
            format!("Stereo imbalance: {dead} channel is {channel_imbalance_db:.1} dB quieter"),
            Some("Mono mic on stereo USB capture (e.g. C3 UAC 1.0) — remap to mono or check TRRS splitter".into()),
        )
    } else if max_peak < -32.0 {
        (
            MicVerdict::TooQuiet,
            format!("Voice too quiet (peak {max_peak:.1} dBFS, RMS {max_rms:.1} dBFS)"),
            Some(
                "Increase mic slider/Capture Volume (aim for -12..-6 dBFS peaks while speaking)"
                    .into(),
            ),
        )
    } else if max_rms > -18.0 && (max_peak - max_rms) < 8.0 {
        (
            MicVerdict::HighNoiseFloor,
            format!(
                "Compressed or noisy signal (RMS {max_rms:.1} dBFS, crest {:.1} dB)",
                max_peak - max_rms
            ),
            Some("Disable double AI noise suppression (C3 rear switch vs Teams/Meet/Zoom)".into()),
        )
    } else {
        (
            MicVerdict::Great,
            format!("Ready for calls (peak {max_peak:.1} dBFS, RMS {max_rms:.1} dBFS)"),
            None,
        )
    };

    MicCheckReport {
        sample_rate_hz: rate_hz,
        duration_secs,
        peak_dbfs_left,
        peak_dbfs_right,
        rms_dbfs_left,
        rms_dbfs_right,
        channel_imbalance_db,
        clip_samples,
        verdict,
        summary,
        advice,
    }
}

pub const MIC_TEST_LABEL_SHORT: &str = "Test Default Mic (3s)";
pub const MIC_TEST_LABEL_FULL: &str = "Test Default Mic (3s + Playback)";

/// Honest helper text explaining which PipeWire source `record_s16le_stereo_ram` captures.
pub fn mic_test_hint(is_uac1: bool, fosi_source_available: bool) -> &'static str {
    if is_uac1 && fosi_source_available {
        "Records 3s from default PipeWire mic into RAM & plays back (C3 mic available)"
    } else if is_uac1 {
        "Records 3s from default PipeWire mic into RAM & plays back (enable C3 Duplex profile for C3 mic)"
    } else {
        "Records 3s from default PipeWire mic into RAM & plays back (C3 USB mic disabled in UAC 2.0)"
    }
}

pub const MIC_MAX_DURATION_SECS: u64 = 10;
pub const MIC_TIMEOUT_GRACE_SECS: u64 = 5;
pub const MIC_HPF_MIN_HZ: f64 = 80.0;
pub const MIC_HPF_MAX_HZ: f64 = 100.0;
pub const MIC_LOW_VOLUME_THRESHOLD: f64 = 0.30;

/// PipeWire mono microphone hygiene filter specification for Work / Call mode.
///
/// PipeWire's RBJ `bq_highpass` is a 2nd-order filter (12 dB/octave; Butterworth at `Q = 0.71`).
/// Forcing `channels = 1` (`MONO`) prevents dead-channel stereo capture from the C3's 2ch UAC 1.0 stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MicHygieneSpec {
    pub channels: u8,
    pub hpf_hz: f64,
    pub hpf_q: f64,
    pub notch_hz: Option<f64>,
    pub notch_gain_db: f64,
    pub notch_q: f64,
}

/// Reference mono microphone hygiene spec for beyerdynamic MMX 330 PRO:
/// `channels = 1`, HPF `95 Hz` (`Q = 0.71`, 12 dB/oct), sibilance trim `6.5 kHz -2.5 dB Q=2.0`.
pub fn mmx_330_pro_mic_hygiene() -> MicHygieneSpec {
    MicHygieneSpec {
        channels: 1,
        hpf_hz: 95.0,
        hpf_q: 0.71,
        notch_hz: Some(6_500.0),
        notch_gain_db: -2.5,
        notch_q: 2.0,
    }
}

/// Validates a mono microphone hygiene specification (fail-closed on stereo, out-of-range HPF, or non-finite values).
pub fn validate_mic_hygiene(spec: &MicHygieneSpec) -> Result<(), String> {
    if spec.channels != 1 {
        return Err(format!(
            "mic hygiene requires mono (channels = 1), got {}",
            spec.channels
        ));
    }
    if !spec.hpf_hz.is_finite() || !(MIC_HPF_MIN_HZ..=MIC_HPF_MAX_HZ).contains(&spec.hpf_hz) {
        return Err(format!(
            "mic HPF {} Hz must be in {MIC_HPF_MIN_HZ}..={MIC_HPF_MAX_HZ} Hz",
            spec.hpf_hz
        ));
    }
    if !spec.hpf_q.is_finite() || !(0.1..=10.0).contains(&spec.hpf_q) {
        return Err(format!(
            "mic HPF Q {} must be finite in 0.1..=10.0",
            spec.hpf_q
        ));
    }
    if let Some(hz) = spec.notch_hz {
        if !hz.is_finite() || !(20.0..=20_000.0).contains(&hz) {
            return Err(format!("mic notch {hz} Hz must be finite in 20..=20000 Hz"));
        }
        if !spec.notch_gain_db.is_finite() || !(-12.0..=12.0).contains(&spec.notch_gain_db) {
            return Err(format!(
                "mic notch gain {} dB must be finite in -12..=12 dB",
                spec.notch_gain_db
            ));
        }
        if !spec.notch_q.is_finite() || !(0.1..=10.0).contains(&spec.notch_q) {
            return Err(format!(
                "mic notch Q {} must be finite in 0.1..=10.0",
                spec.notch_q
            ));
        }
    }
    Ok(())
}

/// Non-destructive Work/Call microphone readiness notice (never auto-raises volume).
pub fn evaluate_mic_readiness(source_volume: Option<f64>, source_muted: bool) -> Option<String> {
    if source_muted {
        return Some("C3 mic is muted in PipeWire (unmute before joining a call)".into());
    }
    if let Some(vol) = source_volume
        && vol.is_finite()
        && vol < MIC_LOW_VOLUME_THRESHOLD
    {
        let pct = (vol.max(0.0) * 100.0).round() as u32;
        return Some(format!(
            "C3 mic input volume is low ({pct}% < 30%) — consider raising it to ~75%"
        ));
    }
    None
}

/// Detects double noise-reduction (C3 HW AI NR vs PipeWire RNNoise / conferencing app)
/// and double acoustic echo cancellation (PipeWire AEC vs conferencing app AEC).
pub fn check_nr_aec_conflicts(
    hw_ai_nr: bool,
    pw_rnnoise: bool,
    app_nr: bool,
    pw_aec: bool,
    app_aec: bool,
) -> Vec<&'static str> {
    let mut warnings = Vec::new();
    let nr_count = u8::from(hw_ai_nr) + u8::from(pw_rnnoise) + u8::from(app_nr);
    if nr_count >= 2 {
        warnings.push("DOUBLE-NR: multiple noise-reduction stages enabled (AI NR / RNNoise / app) — keep only one");
    }
    if pw_aec && app_aec {
        warnings
            .push("DOUBLE-AEC: both PipeWire echo-cancel and app AEC are enabled — keep only one");
    }
    warnings
}

/// Computes the hard subprocess timeout for `record_s16le_stereo_ram`.
pub fn record_timeout_secs(secs: u64) -> u64 {
    secs.clamp(1, MIC_MAX_DURATION_SECS) + MIC_TIMEOUT_GRACE_SECS
}

/// Computes the hard subprocess timeout for `playback_s16le_stereo_ram`.
pub fn playback_timeout_secs(sample_count: usize, rate_hz: u32) -> u64 {
    let frames = (sample_count / 2) as u64;
    let rate = u64::from(rate_hz.max(1));
    let secs = frames.div_ceil(rate).clamp(1, MIC_MAX_DURATION_SECS);
    secs + MIC_TIMEOUT_GRACE_SECS
}

/// Builds exact `pw-record` arguments for raw little-endian `S16_LE` stereo PCM on stdout.
/// `--raw` is mandatory because without it `pw-record ... -` emits a 24-byte Sun `.au` header
/// with big-endian samples, corrupting level analysis into false clipping.
fn pw_record_raw_s16_args<'a>(timeout_arg: &'a str, rate_arg: &'a str) -> [&'a str; 12] {
    [
        "-k",
        "2",
        timeout_arg,
        "pw-record",
        "--raw",
        "--format",
        "s16",
        "--rate",
        rate_arg,
        "--channels",
        "2",
        "-",
    ]
}

/// Builds exact `pw-play` arguments for raw little-endian `S16_LE` stereo PCM on stdin.
/// `--raw` is mandatory because without it `pw-play ... -` fails to detect raw PCM format.
fn pw_play_raw_s16_args<'a>(timeout_arg: &'a str, rate_arg: &'a str) -> [&'a str; 12] {
    [
        "-k",
        "2",
        timeout_arg,
        "pw-play",
        "--raw",
        "--format",
        "s16",
        "--rate",
        rate_arg,
        "--channels",
        "2",
        "-",
    ]
}

/// Records `secs` seconds strictly into RAM via `pw-record` (zero disk writes, 100% private).
pub fn record_s16le_stereo_ram(secs: u64, rate_hz: u32) -> io::Result<Vec<i16>> {
    if rate_hz == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sample rate must be > 0",
        ));
    }
    let clamped = secs.clamp(1, MIC_MAX_DURATION_SECS);
    let timeout_arg = record_timeout_secs(clamped).to_string();
    let rate_arg = rate_hz.to_string();
    let target_bytes = (clamped as usize) * (rate_hz as usize) * 2 * 2; // stereo i16
    let mut child = new_std_command("timeout")?
        .args(pw_record_raw_s16_args(&timeout_arg, &rate_arg))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut raw = Vec::with_capacity(target_bytes);
    let mut read_err = None;
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = [0u8; 4096];
        while raw.len() < target_bytes {
            let need = (target_bytes - raw.len()).min(buf.len());
            match stdout.read(&mut buf[..need]) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    read_err = Some(e);
                    break;
                }
            }
        }
    }
    let reached_target = raw.len() >= target_bytes;
    if (reached_target || read_err.is_some())
        && let Ok(pid) = libc::pid_t::try_from(child.id())
        && pid > 0
    {
        // Send SIGTERM (not SIGKILL via Child::kill) so GNU `timeout -k 2` forwards
        // termination to `pw-record` and reaps it cleanly instead of orphaning it.
        // SAFETY: `child` has not been waited yet, so `pid` is live and cannot be recycled.
        let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    let status = child.wait()?;
    if let Some(e) = read_err {
        return Err(e);
    }
    if !reached_target && !status.success() {
        return Err(io::Error::other(format!(
            "pw-record failed or timed out (status: {status})"
        )));
    }

    let mut samples = Vec::with_capacity(raw.len() / 2);
    for chunk in raw.chunks_exact(2) {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok(samples)
}

/// Plays recorded RAM samples back through PipeWire default sink (`--hear`).
pub fn playback_s16le_stereo_ram(samples: &[i16], rate_hz: u32) -> io::Result<()> {
    if rate_hz == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sample rate must be > 0",
        ));
    }
    if samples.is_empty() {
        return Ok(());
    }
    let timeout_arg = playback_timeout_secs(samples.len(), rate_hz).to_string();
    let rate_arg = rate_hz.to_string();
    let mut child = new_std_command("timeout")?
        .args(pw_play_raw_s16_args(&timeout_arg, &rate_arg))
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut write_err = None;
    if let Some(mut stdin) = child.stdin.take() {
        let mut buf = Vec::with_capacity(2048);
        for chunk in samples.chunks(1024) {
            buf.clear();
            for &s in chunk {
                buf.extend_from_slice(&s.to_le_bytes());
            }
            if let Err(e) = stdin.write_all(&buf) {
                write_err = Some(e);
                break;
            }
        }
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "pw-play failed or timed out (status: {status})"
        )));
    }
    if let Some(e) = write_err {
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_stereo(frames: usize, rate: f64, amp_l: f64, amp_r: f64) -> Vec<i16> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate).sin();
            out.push((s * amp_l * 32767.0) as i16);
            out.push((s * amp_r * 32767.0) as i16);
        }
        out
    }

    #[test]
    fn mic_analyzer_detects_all_real_world_call_problems() {
        assert_eq!(
            analyze_pcm_s16le_stereo(&[], 48_000).verdict,
            MicVerdict::Silent
        );
        assert_eq!(
            analyze_pcm_s16le_stereo(&sine_stereo(4800, 16_000.0, 0.3, 0.3), 16_000).verdict,
            MicVerdict::LowSampleRate
        );
        assert_eq!(
            analyze_pcm_s16le_stereo(&sine_stereo(4800, 48_000.0, 1.0, 1.0), 48_000).verdict,
            MicVerdict::Clipping
        );
        assert_eq!(
            analyze_pcm_s16le_stereo(&sine_stereo(4800, 48_000.0, 0.3, 0.001), 48_000).verdict,
            MicVerdict::DeadChannel
        );
        assert_eq!(
            analyze_pcm_s16le_stereo(&sine_stereo(4800, 48_000.0, 0.01, 0.01), 48_000).verdict,
            MicVerdict::TooQuiet
        );
        // Speech-like burst (25% duty cycle) gives realistic ~12 dB crest factor.
        let mut speech = sine_stereo(4800, 48_000.0, 0.35, 0.35);
        for (idx, sample) in speech.iter_mut().enumerate() {
            if (idx / 2) % 400 >= 100 {
                *sample = 0;
            }
        }
        assert_eq!(
            analyze_pcm_s16le_stereo(&speech, 48_000).verdict,
            MicVerdict::Great
        );
    }

    #[test]
    fn mic_test_hint_is_honest_for_all_uac_and_source_states() {
        assert!(MIC_TEST_LABEL_SHORT.contains("Default Mic"));
        assert!(MIC_TEST_LABEL_FULL.contains("Default Mic"));
        assert!(mic_test_hint(true, true).contains("default PipeWire mic"));
        assert!(mic_test_hint(true, false).contains("Duplex"));
        assert!(mic_test_hint(false, false).contains("UAC 2.0"));
        assert!(mic_test_hint(false, true).contains("UAC 2.0"));
    }

    #[test]
    fn mic_timeouts_and_zero_rate_validation() {
        assert_eq!(record_timeout_secs(0), 6);
        assert_eq!(record_timeout_secs(3), 8);
        assert_eq!(record_timeout_secs(99), 15);
        assert_eq!(playback_timeout_secs(0, 48_000), 6);
        assert_eq!(playback_timeout_secs(48_000 * 2 * 3, 48_000), 8);
        assert_eq!(playback_timeout_secs(48_000 * 2 * 30, 48_000), 15);
        assert_eq!(playback_timeout_secs(2, 0), 6);
        assert_eq!(playback_timeout_secs(100, 0), 15);
        assert_eq!(
            record_s16le_stereo_ram(1, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            playback_s16le_stereo_ram(&[0, 0], 0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(playback_s16le_stereo_ram(&[], 48_000).is_ok());
    }

    #[test]
    fn pw_record_and_play_raw_args_include_raw_flag() {
        let rec = pw_record_raw_s16_args("8", "48000");
        assert_eq!(rec[3], "pw-record");
        assert!(rec.contains(&"--raw"));
        assert_eq!(
            rec[5..12],
            ["--format", "s16", "--rate", "48000", "--channels", "2", "-"]
        );

        let play = pw_play_raw_s16_args("8", "48000");
        assert_eq!(play[3], "pw-play");
        assert!(play.contains(&"--raw"));
        assert_eq!(
            play[5..12],
            ["--format", "s16", "--rate", "48000", "--channels", "2", "-"]
        );
    }

    #[test]
    fn mic_hygiene_spec_validation_readiness_and_conflicts() {
        let mmx = mmx_330_pro_mic_hygiene();
        assert_eq!(mmx.channels, 1);
        assert_eq!(mmx.hpf_hz, 95.0);
        assert_eq!(mmx.notch_hz, Some(6_500.0));
        assert_eq!(mmx.notch_gain_db, -2.5);
        assert_eq!(mmx.notch_q, 2.0);
        assert!(validate_mic_hygiene(&mmx).is_ok());

        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                channels: 2,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                hpf_hz: 79.9,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                hpf_hz: 100.1,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                hpf_hz: f64::NAN,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                hpf_q: 0.0,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                notch_hz: Some(15.0),
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                notch_gain_db: -13.0,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                notch_q: 11.0,
                ..mmx.clone()
            })
            .is_err()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                notch_hz: None,
                ..mmx
            })
            .is_ok()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                channels: 1,
                hpf_hz: 80.0,
                hpf_q: 0.71,
                notch_hz: None,
                notch_gain_db: 0.0,
                notch_q: 1.0,
            })
            .is_ok()
        );
        assert!(
            validate_mic_hygiene(&MicHygieneSpec {
                channels: 1,
                hpf_hz: 100.0,
                hpf_q: 0.71,
                notch_hz: None,
                notch_gain_db: 0.0,
                notch_q: 1.0,
            })
            .is_ok()
        );

        assert!(
            evaluate_mic_readiness(Some(0.75), true)
                .unwrap()
                .contains("muted")
        );
        assert!(
            evaluate_mic_readiness(Some(0.20), false)
                .unwrap()
                .contains("20%")
        );
        assert_eq!(evaluate_mic_readiness(Some(0.30), false), None);
        assert_eq!(evaluate_mic_readiness(Some(0.74), false), None);
        assert_eq!(evaluate_mic_readiness(Some(f64::NAN), false), None);
        assert_eq!(evaluate_mic_readiness(None, false), None);

        assert!(check_nr_aec_conflicts(false, false, false, false, false).is_empty());
        assert!(check_nr_aec_conflicts(true, false, false, true, false).is_empty());
        assert_eq!(
            check_nr_aec_conflicts(true, true, false, false, false).len(),
            1
        );
        assert_eq!(
            check_nr_aec_conflicts(true, false, true, false, false).len(),
            1
        );
        assert_eq!(
            check_nr_aec_conflicts(false, true, true, false, false).len(),
            1
        );
        assert_eq!(
            check_nr_aec_conflicts(false, false, false, true, true).len(),
            1
        );
        assert_eq!(
            check_nr_aec_conflicts(true, true, false, true, true).len(),
            2
        );
    }
}
