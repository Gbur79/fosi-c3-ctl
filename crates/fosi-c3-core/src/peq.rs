use crate::proto::{EQ_BANDS, EqBand, FilterType};
use std::f64::consts::PI;
use std::fmt;

pub const FREQ_MIN_HZ: f64 = 20.0;
pub const FREQ_MAX_HZ: f64 = 20_000.0;
pub const GAIN_MIN_DB: f64 = -12.0;
pub const GAIN_MAX_DB: f64 = 12.0;
pub const Q_MIN: f64 = 0.1;
pub const Q_MAX: f64 = 10.0;
pub const PREAMP_MIN_DB: i32 = -50;
pub const PREAMP_MAX_DB: i32 = 0;

/// Evaluates RBJ peaking EQ magnitude response in dB using `f64` precision
/// and a half-angle `sin^2(w/2)` form that stays accurate at low `f0 / fs` (e.g. 20 Hz @ 384 kHz).
pub fn peaking_response_db(
    freq_hz: f64,
    q: f64,
    gain_db: f64,
    test_freq_hz: f64,
    fs_hz: f64,
) -> f64 {
    if gain_db == 0.0 || freq_hz <= 0.0 || q <= 0.0 || test_freq_hz <= 0.0 || freq_hz >= fs_hz * 0.5
    {
        return 0.0;
    }
    let a = 10.0_f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * freq_hz / fs_hz;
    let alpha = w0.sin() / (2.0 * q);
    let cos_w0 = w0.cos();

    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * cos_w0;
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha / a;

    // Half-angle trig identity avoids catastrophic cancellation near DC.
    let w = 2.0 * PI * test_freq_hz / fs_hz;
    let s = (0.5 * w).sin();
    let phi = s * s; // sin^2(w/2)

    let num = ((b0 + b1 + b2) * 0.5).powi(2) - (b0 * b1 + 4.0 * b0 * b2 + b1 * b2) * phi
        + 4.0 * b0 * b2 * phi * phi;
    let den = ((a0 + a1 + a2) * 0.5).powi(2) - (a0 * a1 + 4.0 * a0 * a2 + a1 * a2) * phi
        + 4.0 * a0 * a2 * phi * phi;
    // Scale factor 4 cancels between numerator and denominator.
    if den <= 0.0 || num <= 0.0 {
        return 0.0;
    }
    10.0 * (num / den).log10()
}

/// Computes worst-case positive boost (in dB) across a 512-point log grid (10 Hz..24 kHz)
/// unioned with every active band's exact center frequency `f_k` (catches narrow Q=10 peaks).
pub fn worst_case_peak_boost_db(bands: &[EqBand], sample_rates: &[f64]) -> f64 {
    let active: Vec<&EqBand> = bands.iter().filter(|b| b.is_active()).collect();
    if active.is_empty() || sample_rates.is_empty() {
        return 0.0;
    }

    let mut freqs = Vec::with_capacity(512 + active.len());
    for i in 0..512 {
        let ratio = i as f64 / 511.0;
        freqs.push(10.0 * (2400.0_f64).powf(ratio));
    }
    for b in &active {
        freqs.push(b.freq_hz);
    }

    let mut max_db = 0.0_f64;
    for &fs in sample_rates {
        for &tf in &freqs {
            let mut sum_db = 0.0_f64;
            for b in &active {
                sum_db += peaking_response_db(b.freq_hz, b.q, b.gain_db, tf, fs);
            }
            if sum_db > max_db {
                max_db = sum_db;
            }
        }
    }
    max_db
}

/// Computes the safest integer hardware preamp (`-50..=0 dB`) so `preamp + peak_boost <= 0.0`.
pub fn safe_hardware_preamp_db(peak_boost_db: f64) -> i32 {
    if peak_boost_db <= 1e-9 {
        return 0;
    }
    let needed = -((peak_boost_db - 1e-9).ceil() as i32);
    needed.clamp(PREAMP_MIN_DB, PREAMP_MAX_DB)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApoProfile {
    pub preamp_db: Option<f64>,
    pub bands: [EqBand; EQ_BANDS],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwFilterKind {
    Peaking,
    LowShelf,
    HighShelf,
}

impl PwFilterKind {
    pub fn pw_label(self) -> &'static str {
        match self {
            Self::Peaking => "bq_peaking",
            Self::LowShelf => "bq_lowshelf",
            Self::HighShelf => "bq_highshelf",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PwFilterNode {
    pub kind: PwFilterKind,
    pub freq_hz: f64,
    pub gain_db: f64,
    pub q: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApoFullProfile {
    pub preamp_db: Option<f64>,
    pub filters: Vec<PwFilterNode>,
}

/// Parses Equalizer APO / AutoEQ files with `PK`, `PEQ`, `LSC`/`LS`, and `HSC`/`HS`
/// for parameterized PipeWire `filter-chain` export (e.g. 10-band MMX 330 Pro profiles).
pub fn parse_apo_full(text: &str) -> Result<ApoFullProfile, PeqError> {
    let mut preamp: Option<f64> = None;
    let mut filters = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("preamp:") {
            let num_str = rest.trim().strip_suffix("db").unwrap_or(rest.trim()).trim();
            let val = num_str.parse::<f64>().map_err(|_| PeqError::MissingField {
                line: line_no,
                detail: format!("invalid Preamp value: '{num_str}'"),
            })?;
            if !val.is_finite() {
                return Err(PeqError::OutOfRange {
                    line: line_no,
                    detail: "non-finite Preamp".to_string(),
                });
            }
            preamp = Some(preamp.unwrap_or(0.0) + val);
            continue;
        }
        if !lower.starts_with("filter") {
            continue;
        }
        let Some((_, rhs)) = line.split_once(':') else {
            continue;
        };
        let tokens: Vec<&str> = rhs.split_whitespace().collect();
        if tokens.len() < 2 || tokens[0].eq_ignore_ascii_case("OFF") {
            continue;
        }
        if !tokens[0].eq_ignore_ascii_case("ON") {
            return Err(PeqError::MissingField {
                line: line_no,
                detail: format!("expected ON/OFF, got '{}'", tokens[0]),
            });
        }
        let kind = match tokens[1].to_ascii_uppercase().as_str() {
            "PK" | "PEQ" => PwFilterKind::Peaking,
            "LSC" | "LS" => PwFilterKind::LowShelf,
            "HSC" | "HS" => PwFilterKind::HighShelf,
            other => {
                return Err(PeqError::UnsupportedFilter {
                    line: line_no,
                    filter_type: other.to_string(),
                });
            }
        };
        let fc = parse_kv_f64(&tokens[2..], "fc").ok_or_else(|| PeqError::MissingField {
            line: line_no,
            detail: "filter missing Fc".to_string(),
        })?;
        let gain = parse_kv_f64(&tokens[2..], "gain").ok_or_else(|| PeqError::MissingField {
            line: line_no,
            detail: "filter missing Gain".to_string(),
        })?;
        let q = parse_kv_f64(&tokens[2..], "q").unwrap_or(0.71);
        validate_band(line_no, fc, gain, q)?;
        filters.push(PwFilterNode {
            kind,
            freq_hz: fc,
            gain_db: gain,
            q,
        });
    }
    Ok(ApoFullProfile {
        preamp_db: preamp,
        filters,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum PeqError {
    TooManyBands(usize),
    UnsupportedFilter { line: usize, filter_type: String },
    MissingField { line: usize, detail: String },
    OutOfRange { line: usize, detail: String },
}

impl fmt::Display for PeqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyBands(n) => write!(
                f,
                "profile has {n} active filters, but C3 hardware supports max {EQ_BANDS} PK bands (use PipeWire filter-chain in v1.0 for 10+ bands)"
            ),
            Self::UnsupportedFilter { line, filter_type } => write!(
                f,
                "line {line}: filter '{filter_type}' is not supported by C3 hardware (PK peaking only; fail-closed)"
            ),
            Self::MissingField { line, detail } => write!(f, "line {line}: {detail}"),
            Self::OutOfRange { line, detail } => write!(f, "line {line}: {detail}"),
        }
    }
}

impl std::error::Error for PeqError {}

pub fn validate_band(line: usize, freq_hz: f64, gain_db: f64, q: f64) -> Result<(), PeqError> {
    if !freq_hz.is_finite() || !(FREQ_MIN_HZ..=FREQ_MAX_HZ).contains(&freq_hz) {
        return Err(PeqError::OutOfRange {
            line,
            detail: format!("freq {freq_hz} Hz not in {FREQ_MIN_HZ}..={FREQ_MAX_HZ}"),
        });
    }
    if !gain_db.is_finite() || !(GAIN_MIN_DB..=GAIN_MAX_DB).contains(&gain_db) {
        return Err(PeqError::OutOfRange {
            line,
            detail: format!("gain {gain_db:+} dB not in {GAIN_MIN_DB}..={GAIN_MAX_DB}"),
        });
    }
    if !q.is_finite() || !(Q_MIN..=Q_MAX).contains(&q) {
        return Err(PeqError::OutOfRange {
            line,
            detail: format!("Q {q} not in {Q_MIN}..={Q_MAX}"),
        });
    }
    Ok(())
}

/// Fail-closed Equalizer APO / AutoEQ parser for C3 hardware (max 8 PK bands).
pub fn parse_apo_hw(text: &str) -> Result<ApoProfile, PeqError> {
    let mut preamp: Option<f64> = None;
    let mut parsed = Vec::new();

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("preamp:") {
            let num_str = rest.trim().strip_suffix("db").unwrap_or(rest.trim()).trim();
            let val = num_str.parse::<f64>().map_err(|_| PeqError::MissingField {
                line: line_no,
                detail: format!("invalid Preamp value: '{num_str}'"),
            })?;
            if !val.is_finite() {
                return Err(PeqError::OutOfRange {
                    line: line_no,
                    detail: "non-finite Preamp".to_string(),
                });
            }
            preamp = Some(preamp.unwrap_or(0.0) + val);
            continue;
        }

        if !lower.starts_with("filter") {
            continue;
        }
        let Some((_, rhs)) = line.split_once(':') else {
            continue;
        };
        let tokens: Vec<&str> = rhs.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        if tokens[0].eq_ignore_ascii_case("OFF") {
            continue;
        }
        if !tokens[0].eq_ignore_ascii_case("ON") {
            return Err(PeqError::MissingField {
                line: line_no,
                detail: format!("expected ON/OFF, got '{}'", tokens[0]),
            });
        }
        let ftype = tokens[1].to_ascii_uppercase();
        if ftype != "PK" && ftype != "PEQ" {
            return Err(PeqError::UnsupportedFilter {
                line: line_no,
                filter_type: ftype,
            });
        }
        let fc = parse_kv_f64(&tokens[2..], "fc").ok_or_else(|| PeqError::MissingField {
            line: line_no,
            detail: "PK filter missing Fc".to_string(),
        })?;
        let gain = parse_kv_f64(&tokens[2..], "gain").ok_or_else(|| PeqError::MissingField {
            line: line_no,
            detail: "PK filter missing Gain".to_string(),
        })?;
        let q = parse_kv_f64(&tokens[2..], "q").ok_or_else(|| PeqError::MissingField {
            line: line_no,
            detail: "PK filter missing Q".to_string(),
        })?;
        validate_band(line_no, fc, gain, q)?;
        parsed.push((fc, gain, q));
    }

    if parsed.len() > EQ_BANDS {
        return Err(PeqError::TooManyBands(parsed.len()));
    }

    let mut bands = std::array::from_fn(|i| EqBand::unused(i as u8));
    for (i, (freq_hz, gain_db, q)) in parsed.into_iter().enumerate() {
        bands[i] = EqBand {
            index: i as u8,
            filter_type: FilterType::Peak,
            freq_hz,
            q,
            bandwidth: 1.0,
            gain_db,
        };
    }

    Ok(ApoProfile {
        preamp_db: preamp,
        bands,
    })
}

fn parse_kv_f64(tokens: &[&str], key: &str) -> Option<f64> {
    let pos = tokens.iter().position(|t| t.eq_ignore_ascii_case(key))?;
    tokens.get(pos + 1)?.parse::<f64>().ok()
}

pub fn format_apo(preamp_db: i32, bands: &[EqBand], title: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(t) = title {
        out.push_str(&format!("# {t}\n"));
    }
    out.push_str(&format!("Preamp: {:.1} dB\n", f64::from(preamp_db)));
    let mut n = 0usize;
    for b in bands {
        if b.filter_type != FilterType::Peak {
            continue;
        }
        n += 1;
        out.push_str(&format!(
            "Filter {n}: ON PK Fc {} Hz Gain {:.1} dB Q {:.2}\n",
            b.freq_hz, b.gain_db, b.q
        ));
    }
    out
}

/// Exact integer preamp combining user APO preamp (`floor`) and exact peak headroom.
pub fn safe_import_preamp_db(apo_preamp: Option<f64>, bands: &[EqBand]) -> i32 {
    let peak = worst_case_peak_boost_db(bands, &[44_100.0, 48_000.0, 96_000.0]);
    let min_for_peak = safe_hardware_preamp_db(peak);
    let from_file = apo_preamp
        .map(|p| (p.floor() as i32).clamp(PREAMP_MIN_DB, PREAMP_MAX_DB))
        .unwrap_or(0);
    from_file.min(min_for_peak)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn biquad_response_dc_center_and_high_q() {
        let dc = peaking_response_db(1000.0, 1.0, 6.0, 1.0, 48_000.0);
        assert!(dc.abs() < 0.01, "DC gain should be ~0 dB, got {dc}");
        let center = peaking_response_db(1000.0, 10.0, 6.0, 1000.0, 48_000.0);
        assert!(
            (center - 6.0).abs() < 0.05,
            "center gain should be +6 dB, got {center}"
        );
        let low_freq_hires = peaking_response_db(20.0, 0.71, -4.0, 20.0, 384_000.0);
        assert!(
            (low_freq_hires - (-4.0)).abs() < 0.05,
            "f64 half-angle must stay accurate at 20Hz/384kHz, got {low_freq_hires}"
        );
    }

    #[test]
    fn peak_solver_catches_live_rnb_factory_clipping() {
        // Exact Fosi C3 FW 1.3.10 slot 4 (R&B) parameters verified live:
        let specs = [
            (63.0, 0.75, 2.0),
            (125.0, 0.75, 4.0),
            (250.0, 0.75, 4.0),
            (500.0, 0.75, 1.0),
            (1000.0, 0.75, -1.0),
            (4000.0, 0.71, 2.0),
            (8000.0, 0.75, 2.0),
            (16000.0, 0.75, 2.0),
        ];
        let bands: Vec<EqBand> = specs
            .iter()
            .enumerate()
            .map(|(i, &(f, q, g))| EqBand {
                index: i as u8,
                filter_type: FilterType::Peak,
                freq_hz: f,
                q,
                bandwidth: 1.0,
                gain_db: g,
            })
            .collect();
        let peak = worst_case_peak_boost_db(&bands, &[48_000.0]);
        assert!(
            (peak - 6.90).abs() < 0.1,
            "expected ~6.90 dB peak, got {peak}"
        );
        assert_eq!(safe_hardware_preamp_db(peak), -7);
    }

    #[test]
    fn parse_apo_fail_closed_on_shelves_and_too_many_bands() {
        let shelf = "Preamp: -6.2 dB\nFilter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\n";
        assert!(matches!(
            parse_apo_hw(shelf),
            Err(PeqError::UnsupportedFilter { filter_type, .. }) if filter_type == "LSC"
        ));

        let nine = (1..=9)
            .map(|i| format!("Filter {i}: ON PK Fc {} Hz Gain 1.0 dB Q 1.0", i * 200))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            parse_apo_hw(&nine),
            Err(PeqError::TooManyBands(9))
        ));
    }

    #[test]
    fn parse_and_format_apo_roundtrip_and_floor_preamp() {
        let text = "# Test\nPreamp: -3.2 dB\nFilter 1: ON PK Fc 100 Hz Gain 5.0 dB Q 1.4\nFilter 2: OFF PK Fc 500 Hz Gain 2.0 dB Q 1.0\n";
        let prof = parse_apo_hw(text).unwrap();
        assert_eq!(prof.preamp_db, Some(-3.2));
        assert_eq!(prof.bands[0].freq_hz, 100.0);
        assert_eq!(prof.bands[1].filter_type, FilterType::Off);
        let safe_pre = safe_import_preamp_db(prof.preamp_db, &prof.bands);
        assert_eq!(safe_pre, -5);
        let formatted = format_apo(safe_pre, &prof.bands, Some("Custom1"));
        assert!(formatted.contains("Preamp: -5.0 dB"));
        assert!(formatted.contains("Filter 1: ON PK Fc 100 Hz Gain 5.0 dB Q 1.40"));
    }

    #[test]
    fn parse_apo_full_accepts_shelves_and_ten_bands() {
        let mut lines = vec![
            "Preamp: -5.5 dB".to_string(),
            "Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70".to_string(),
            "Filter 2: ON HSC Fc 10000 Hz Gain -2.5 dB Q 0.70".to_string(),
        ];
        for i in 3..=10 {
            lines.push(format!(
                "Filter {i}: ON PK Fc {} Hz Gain 1.0 dB Q 2.0",
                i * 250
            ));
        }
        let full = parse_apo_full(&lines.join("\n")).unwrap();
        assert_eq!(full.preamp_db, Some(-5.5));
        assert_eq!(full.filters.len(), 10);
        assert_eq!(full.filters[0].kind, PwFilterKind::LowShelf);
        assert_eq!(full.filters[1].kind, PwFilterKind::HighShelf);
    }
}
