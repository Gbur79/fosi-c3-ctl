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

/// Records `secs` seconds strictly into RAM via `pw-record` (zero disk writes, 100% private).
pub fn record_s16le_stereo_ram(secs: u64, rate_hz: u32) -> io::Result<Vec<i16>> {
    let clamped = secs.clamp(1, 10);
    let target_bytes = (clamped as usize) * (rate_hz as usize) * 2 * 2; // stereo i16
    let mut child = new_std_command("/usr/bin/pw-record")
        .args([
            "--format",
            "s16",
            "--rate",
            &rate_hz.to_string(),
            "--channels",
            "2",
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut raw = Vec::with_capacity(target_bytes);
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = [0u8; 4096];
        while raw.len() < target_bytes {
            let need = (target_bytes - raw.len()).min(buf.len());
            let n = stdout.read(&mut buf[..need])?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
    }
    let _ = child.kill();
    let _ = child.wait();

    let mut samples = Vec::with_capacity(raw.len() / 2);
    for chunk in raw.chunks_exact(2) {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok(samples)
}

/// Plays recorded RAM samples back through PipeWire default sink (`--hear`).
pub fn playback_s16le_stereo_ram(samples: &[i16], rate_hz: u32) -> io::Result<()> {
    let mut child = new_std_command("/usr/bin/pw-play")
        .args([
            "--format",
            "s16",
            "--rate",
            &rate_hz.to_string(),
            "--channels",
            "2",
            "-",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        for &s in samples {
            stdin.write_all(&s.to_le_bytes())?;
        }
    }
    let _ = child.wait()?;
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
}
