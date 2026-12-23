use crate::proto::{EQ_BANDS, EqBand, FilterType, GainMode};
use std::f64::consts::PI;
use std::fmt;
use std::path::Path;

pub const FREQ_MIN_HZ: f64 = 20.0;
pub const FREQ_MAX_HZ: f64 = 20_000.0;
pub const GAIN_MIN_DB: f64 = -12.0;
pub const GAIN_MAX_DB: f64 = 12.0;
pub const Q_MIN: f64 = 0.1;
pub const Q_MAX: f64 = 10.0;
pub const PREAMP_MIN_DB: i32 = -50;
pub const PREAMP_MAX_DB: i32 = 0;

fn eval_biquad_coeffs_db(b: [f64; 3], a: [f64; 3], test_freq_hz: f64, fs_hz: f64) -> f64 {
    let [b0, b1, b2] = b;
    let [a0, a1, a2] = a;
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

    eval_biquad_coeffs_db([b0, b1, b2], [a0, a1, a2], test_freq_hz, fs_hz)
}

/// Evaluates RBJ biquad magnitude response in dB for all PipeWire `bq_*` node types.
/// `HighPass` (`bq_highpass`) and `LowPass` (`bq_lowpass`) are 2nd-order filters (12 dB/oct;
/// maximally flat Butterworth alignment at `Q = 0.7071 ≈ 0.71`).
pub fn biquad_response_db(node: &PwFilterNode, test_freq_hz: f64, fs_hz: f64) -> f64 {
    if node.freq_hz <= 0.0 || node.q <= 0.0 || test_freq_hz <= 0.0 || node.freq_hz >= fs_hz * 0.5 {
        return 0.0;
    }
    let w0 = 2.0 * PI * node.freq_hz / fs_hz;
    let alpha = w0.sin() / (2.0 * node.q);
    let cos_w0 = w0.cos();
    match node.kind {
        PwFilterKind::Peaking => {
            peaking_response_db(node.freq_hz, node.q, node.gain_db, test_freq_hz, fs_hz)
        }
        PwFilterKind::HighPass => {
            let b0 = (1.0 + cos_w0) * 0.5;
            let b1 = -(1.0 + cos_w0);
            let b2 = b0;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha;
            eval_biquad_coeffs_db([b0, b1, b2], [a0, a1, a2], test_freq_hz, fs_hz)
        }
        PwFilterKind::LowPass => {
            let b0 = (1.0 - cos_w0) * 0.5;
            let b1 = 1.0 - cos_w0;
            let b2 = b0;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha;
            eval_biquad_coeffs_db([b0, b1, b2], [a0, a1, a2], test_freq_hz, fs_hz)
        }
        PwFilterKind::LowShelf => {
            if node.gain_db == 0.0 {
                return 0.0;
            }
            let a = 10.0_f64.powf(node.gain_db / 40.0);
            let s = 2.0 * a.sqrt() * alpha;
            let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + s);
            let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
            let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - s);
            let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + s;
            let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
            let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - s;
            eval_biquad_coeffs_db([b0, b1, b2], [a0, a1, a2], test_freq_hz, fs_hz)
        }
        PwFilterKind::HighShelf => {
            if node.gain_db == 0.0 {
                return 0.0;
            }
            let a = 10.0_f64.powf(node.gain_db / 40.0);
            let s = 2.0 * a.sqrt() * alpha;
            let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + s);
            let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
            let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - s);
            let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + s;
            let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
            let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - s;
            eval_biquad_coeffs_db([b0, b1, b2], [a0, a1, a2], test_freq_hz, fs_hz)
        }
    }
}

/// Computes worst-case positive boost (in dB) for a PipeWire `bq_*` chain across a 512-point
/// log grid (10 Hz..24 kHz) unioned with every filter's exact center/corner frequency.
pub fn worst_case_pw_peak_boost_db(filters: &[PwFilterNode], sample_rates: &[f64]) -> f64 {
    if filters.is_empty() || sample_rates.is_empty() {
        return 0.0;
    }
    let mut freqs = Vec::with_capacity(512 + filters.len());
    for i in 0..512 {
        let ratio = i as f64 / 511.0;
        freqs.push(10.0 * (2400.0_f64).powf(ratio));
    }
    for f in filters {
        freqs.push(f.freq_hz);
    }
    let mut max_db = 0.0_f64;
    for &fs in sample_rates {
        for &tf in &freqs {
            let sum_db: f64 = filters
                .iter()
                .map(|node| biquad_response_db(node, tf, fs))
                .sum();
            max_db = max_db.max(sum_db);
        }
    }
    max_db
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

/// PipeWire RBJ biquad filter node kind.
/// `HighPass` (`bq_highpass`) and `LowPass` (`bq_lowpass`) are 2nd-order filters (12 dB/octave;
/// Butterworth maximally flat at `Q = 0.7071 ≈ 0.71`) and omit the `Gain` control parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwFilterKind {
    Peaking,
    LowShelf,
    HighShelf,
    HighPass,
    LowPass,
}

impl PwFilterKind {
    pub fn pw_label(self) -> &'static str {
        match self {
            Self::Peaking => "bq_peaking",
            Self::LowShelf => "bq_lowshelf",
            Self::HighShelf => "bq_highshelf",
            Self::HighPass => "bq_highpass",
            Self::LowPass => "bq_lowpass",
        }
    }

    /// Returns `true` if this PipeWire biquad node accepts a `Gain` control parameter.
    pub fn uses_gain(self) -> bool {
        !matches!(self, Self::HighPass | Self::LowPass)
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
            "HP" | "HPQ" => PwFilterKind::HighPass,
            "LP" | "LPQ" => PwFilterKind::LowPass,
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
        let gain = if kind.uses_gain() {
            parse_kv_f64(&tokens[2..], "gain").ok_or_else(|| PeqError::MissingField {
                line: line_no,
                detail: "filter missing Gain".to_string(),
            })?
        } else {
            parse_kv_f64(&tokens[2..], "gain").unwrap_or(0.0)
        };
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

/// Validates a `PwFilterNode` (finite & within safe range).
pub fn validate_pw_filter(line: usize, node: &PwFilterNode) -> Result<(), PeqError> {
    let gain = if node.kind.uses_gain() {
        node.gain_db
    } else {
        0.0
    };
    validate_band(line, node.freq_hz, gain, node.q)
}

/// Computes safe floating-point preamp headroom for a PipeWire `bq_*` cascade (Stage 3).
/// Rejects non-finite baseline preamp or filter coefficients (fail-closed).
pub fn compute_cascade_preamp_db(
    base_preamp_db: Option<f64>,
    filters: &[PwFilterNode],
) -> Result<f64, PeqError> {
    for (idx, f) in filters.iter().enumerate() {
        validate_pw_filter(idx + 1, f)?;
    }
    let base = match base_preamp_db {
        Some(v) if !v.is_finite() => {
            return Err(PeqError::OutOfRange {
                line: 0,
                detail: "non-finite cascade base preamp".to_string(),
            });
        }
        Some(v) => v.min(0.0).clamp(f64::from(PREAMP_MIN_DB), 0.0),
        None => 0.0,
    };
    let peak = worst_case_pw_peak_boost_db(filters, &[44_100.0, 48_000.0, 96_000.0]);
    let required = f64::from(safe_hardware_preamp_db(peak));
    Ok(base.min(required))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverType {
    Iem,
    ClosedBack,
    OpenBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadphoneSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub alias_of: Option<&'static str>,
    pub aliases: &'static [&'static str],
    pub driver_type: DriverType,
    pub impedance_ohm: u16,
    pub has_mic: bool,
    pub recommended_gain: GainMode,
}

/// Static deterministic headphone catalog (offline runtime; zero LLM guesses).
/// First reference preset: `beyerdynamic MMX 330 PRO` (alias `DT 900 PRO X`, 48 Ω, Low Gain, Open-back).
pub const BUILTIN_HEADPHONES: &[HeadphoneSpec] = &[HeadphoneSpec {
    id: "beyerdynamic-mmx-330-pro",
    display_name: "beyerdynamic MMX 330 PRO",
    alias_of: Some("beyerdynamic DT 900 PRO X"),
    aliases: &[
        "mmx 330 pro",
        "mmx330pro",
        "beyerdynamic mmx 330 pro",
        "dt 900 pro x",
        "dt900prox",
        "beyerdynamic dt 900 pro x",
    ],
    driver_type: DriverType::OpenBack,
    impedance_ohm: 48,
    has_mic: true,
    recommended_gain: GainMode::Low,
}];

/// Case-insensitive lookup by `id`, `display_name`, `alias_of`, or known alias.
pub fn find_headphone_spec(query: &str) -> Option<&'static HeadphoneSpec> {
    let norm = query.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return None;
    }
    BUILTIN_HEADPHONES.iter().find(|spec| {
        spec.id.eq_ignore_ascii_case(&norm)
            || spec.display_name.eq_ignore_ascii_case(&norm)
            || spec.alias_of.is_some_and(|a| a.eq_ignore_ascii_case(&norm))
            || spec.aliases.iter().any(|a| a.eq_ignore_ascii_case(&norm))
    })
}

/// Stage 1+2 Comms Clarity filter curve for `beyerdynamic MMX 330 PRO` (alias `DT 900 PRO X`):
/// - HPF 100 Hz Q=0.71 (`bq_highpass`, 12 dB/oct Butterworth)
/// - 250 Hz -2.0 dB Q=1.2
/// - 1750 Hz -1.5 dB Q=1.0
/// - 3300 Hz +3.5 dB Q=1.8 (ANSI S3.5 SII presence band)
/// - 6500 Hz -4.5 dB Q=2.5 (sibilance reduction)
/// - 8200 Hz -3.0 dB Q=3.5 (treble glare control)
/// - LPF 9500 Hz Q=0.71 (`bq_lowpass`, 12 dB/oct Butterworth)
pub fn mmx_330_pro_comms_filters() -> Vec<PwFilterNode> {
    vec![
        PwFilterNode {
            kind: PwFilterKind::HighPass,
            freq_hz: 100.0,
            gain_db: 0.0,
            q: 0.71,
        },
        PwFilterNode {
            kind: PwFilterKind::Peaking,
            freq_hz: 250.0,
            gain_db: -2.0,
            q: 1.2,
        },
        PwFilterNode {
            kind: PwFilterKind::Peaking,
            freq_hz: 1_750.0,
            gain_db: -1.5,
            q: 1.0,
        },
        PwFilterNode {
            kind: PwFilterKind::Peaking,
            freq_hz: 3_300.0,
            gain_db: 3.5,
            q: 1.8,
        },
        PwFilterNode {
            kind: PwFilterKind::Peaking,
            freq_hz: 6_500.0,
            gain_db: -4.5,
            q: 2.5,
        },
        PwFilterNode {
            kind: PwFilterKind::Peaking,
            freq_hz: 8_200.0,
            gain_db: -3.0,
            q: 3.5,
        },
        PwFilterNode {
            kind: PwFilterKind::LowPass,
            freq_hz: 9_500.0,
            gain_db: 0.0,
            q: 0.71,
        },
    ]
}

/// Default ANSI S3.5 Speech Intelligibility Index (SII) Stage 2 overlay for generic / AutoEQ profiles.
pub fn default_ansi_s35_sii_overlay() -> Vec<PwFilterNode> {
    vec![
        PwFilterNode {
            kind: PwFilterKind::HighPass,
            freq_hz: 90.0,
            gain_db: 0.0,
            q: 0.71,
        },
        PwFilterNode {
            kind: PwFilterKind::Peaking,
            freq_hz: 250.0,
            gain_db: -1.5,
            q: 1.2,
        },
        PwFilterNode {
            kind: PwFilterKind::Peaking,
            freq_hz: 2_800.0,
            gain_db: 2.5,
            q: 1.4,
        },
        PwFilterNode {
            kind: PwFilterKind::LowPass,
            freq_hz: 9_000.0,
            gain_db: 0.0,
            q: 0.71,
        },
    ]
}

pub const COMMS_PREAMP_MMX_330_PRO_DB: f64 = -4.0;
pub const COMMS_COMP_RATIO_MIN: f64 = 3.0;
pub const COMMS_COMP_RATIO_MAX: f64 = 4.0;
pub const COMMS_COMP_ATTACK_MIN_MS: f64 = 5.0;
pub const COMMS_COMP_ATTACK_MAX_MS: f64 = 10.0;
pub const COMMS_COMP_RELEASE_MIN_MS: f64 = 100.0;
pub const COMMS_COMP_RELEASE_MAX_MS: f64 = 150.0;

/// Stage 4 optional dynamics compressor settings for Work / Call Comms Clarity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressorConfig {
    pub ratio: f64,
    pub attack_ms: f64,
    pub release_ms: f64,
    pub threshold_db: f64,
    pub makeup_db: f64,
}

impl Default for CompressorConfig {
    fn default() -> Self {
        Self {
            ratio: 3.0,
            attack_ms: 8.0,
            release_ms: 120.0,
            threshold_db: -18.0,
            makeup_db: 0.0,
        }
    }
}

/// Validates Stage 4 Comms Clarity compressor bounds (`Ratio 3:1..4:1`, `Attack 5..10 ms`, `Release 100..150 ms`).
pub fn validate_comms_compressor(cfg: &CompressorConfig) -> Result<(), PeqError> {
    if !cfg.ratio.is_finite() || !(COMMS_COMP_RATIO_MIN..=COMMS_COMP_RATIO_MAX).contains(&cfg.ratio)
    {
        return Err(PeqError::OutOfRange {
            line: 0,
            detail: format!(
                "compressor ratio {} not in {COMMS_COMP_RATIO_MIN}..={COMMS_COMP_RATIO_MAX}",
                cfg.ratio
            ),
        });
    }
    if !cfg.attack_ms.is_finite()
        || !(COMMS_COMP_ATTACK_MIN_MS..=COMMS_COMP_ATTACK_MAX_MS).contains(&cfg.attack_ms)
    {
        return Err(PeqError::OutOfRange {
            line: 0,
            detail: format!(
                "compressor attack {} ms not in {COMMS_COMP_ATTACK_MIN_MS}..={COMMS_COMP_ATTACK_MAX_MS}",
                cfg.attack_ms
            ),
        });
    }
    if !cfg.release_ms.is_finite()
        || !(COMMS_COMP_RELEASE_MIN_MS..=COMMS_COMP_RELEASE_MAX_MS).contains(&cfg.release_ms)
    {
        return Err(PeqError::OutOfRange {
            line: 0,
            detail: format!(
                "compressor release {} ms not in {COMMS_COMP_RELEASE_MIN_MS}..={COMMS_COMP_RELEASE_MAX_MS}",
                cfg.release_ms
            ),
        });
    }
    if !cfg.threshold_db.is_finite() || !(-60.0..=0.0).contains(&cfg.threshold_db) {
        return Err(PeqError::OutOfRange {
            line: 0,
            detail: format!(
                "compressor threshold {} dB not in -60..=0",
                cfg.threshold_db
            ),
        });
    }
    if !cfg.makeup_db.is_finite() || !(0.0..=12.0).contains(&cfg.makeup_db) {
        return Err(PeqError::OutOfRange {
            line: 0,
            detail: format!("compressor makeup {} dB not in 0..=12", cfg.makeup_db),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressorPlugin {
    LspLv2Stereo,
    SwhLadspaSc4,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioPluginAvailability {
    pub has_lsp_compressor: bool,
    pub has_swh_compressor: bool,
    pub has_rnnoise: bool,
}

impl AudioPluginAvailability {
    pub fn preferred_compressor(&self) -> Option<CompressorPlugin> {
        if self.has_lsp_compressor {
            Some(CompressorPlugin::LspLv2Stereo)
        } else if self.has_swh_compressor {
            Some(CompressorPlugin::SwhLadspaSc4)
        } else {
            None
        }
    }
}

/// Pure filesystem scanner for LADSPA/LV2 compressor & RNNoise plugins (zero subprocesses).
pub fn detect_audio_plugins_at(
    ladspa_dirs: &[&Path],
    lv2_dirs: &[&Path],
) -> AudioPluginAvailability {
    let mut out = AudioPluginAvailability::default();
    for dir in lv2_dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.contains("lsp-plugins.lv2") || name.contains("compressor_stereo") {
                out.has_lsp_compressor = true;
            }
            if name.contains("rnnoise") {
                out.has_rnnoise = true;
            }
        }
    }
    for dir in ladspa_dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with("sc4") && name.ends_with(".so") {
                out.has_swh_compressor = true;
            }
            if name.contains("rnnoise") && name.ends_with(".so") {
                out.has_rnnoise = true;
            }
        }
    }
    out
}

/// Collects absolute LADSPA or LV2 plugin search paths (distro defaults + optional env var).
pub fn collect_plugin_search_dirs(
    defaults: &[&Path],
    env_val: Option<&std::ffi::OsStr>,
) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = defaults.iter().map(|p| p.to_path_buf()).collect();
    if let Some(raw) = env_val {
        for p in std::env::split_paths(raw) {
            if !p.as_os_str().is_empty() && p.is_absolute() && !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    dirs
}

const DEFAULT_LADSPA_DIRS: [&str; 5] = [
    "/usr/lib/ladspa",
    "/usr/lib64/ladspa",
    "/usr/lib/x86_64-linux-gnu/ladspa",
    "/usr/lib/aarch64-linux-gnu/ladspa",
    "/usr/local/lib/ladspa",
];
const DEFAULT_LV2_DIRS: [&str; 5] = [
    "/usr/lib/lv2",
    "/usr/lib64/lv2",
    "/usr/lib/x86_64-linux-gnu/lv2",
    "/usr/lib/aarch64-linux-gnu/lv2",
    "/usr/local/lib/lv2",
];

/// Probes standard Linux LADSPA/LV2 plugin directories (Arch, Fedora/RHEL, Debian/Ubuntu x86_64 & ARM64)
/// plus `LADSPA_PATH` / `LV2_PATH` env overrides (read-only, absolute paths only).
pub fn detect_audio_plugins_with_env(
    ladspa_env: Option<&std::ffi::OsStr>,
    lv2_env: Option<&std::ffi::OsStr>,
) -> AudioPluginAvailability {
    let ladspa_defaults = DEFAULT_LADSPA_DIRS.map(Path::new);
    let lv2_defaults = DEFAULT_LV2_DIRS.map(Path::new);
    let ladspa_bufs = collect_plugin_search_dirs(&ladspa_defaults, ladspa_env);
    let lv2_bufs = collect_plugin_search_dirs(&lv2_defaults, lv2_env);
    let ladspa_refs: Vec<&Path> = ladspa_bufs
        .iter()
        .map(std::path::PathBuf::as_path)
        .collect();
    let lv2_refs: Vec<&Path> = lv2_bufs.iter().map(std::path::PathBuf::as_path).collect();
    detect_audio_plugins_at(&ladspa_refs, &lv2_refs)
}

/// Probes standard Linux LADSPA/LV2 plugin directories (read-only).
pub fn detect_audio_plugins() -> AudioPluginAvailability {
    detect_audio_plugins_with_env(
        std::env::var_os("LADSPA_PATH").as_deref(),
        std::env::var_os("LV2_PATH").as_deref(),
    )
}

/// Input specification for the deterministic 4-stage offline Comms Clarity cascade.
#[derive(Debug, Clone, PartialEq)]
pub struct CommsCascadeRequest {
    pub headphone_query: Option<String>,
    pub stage1_autoeq: Option<ApoFullProfile>,
    pub enable_stage2_comms_clarity: bool,
    pub compressor: Option<CompressorConfig>,
}

/// Resolved, validated 4-stage Comms Clarity plan ready for PipeWire `filter-chain` rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct CommsCascadePlan {
    pub title: String,
    pub headphone: Option<&'static HeadphoneSpec>,
    pub recommended_gain: GainMode,
    pub preamp_db: f64,
    pub filters: Vec<PwFilterNode>,
    pub compressor: Option<CompressorConfig>,
    pub compressor_plugin: Option<CompressorPlugin>,
    pub warnings: Vec<String>,
}

/// Builds a deterministic, offline 4-stage Comms Clarity cascade:
/// - Stage 1: AutoEQ / built-in headphone alias preset (`beyerdynamic MMX 330 PRO` -> `DT 900 PRO X`)
/// - Stage 2: ANSI S3.5 SII Comms Clarity shaping (built into MMX 330 PRO preset to avoid double HPF/boost)
/// - Stage 3: Auto preamp headroom across 44.1 / 48 / 96 kHz + finite validation
/// - Stage 4: Optional LADSPA/LV2 compressor (`Ratio 3:1..4:1`, `Attack 5..10 ms`, `Release 100..150 ms`)
///   with graceful fallback when plugins are not installed on the host.
pub fn build_comms_clarity_cascade(
    req: &CommsCascadeRequest,
    plugins: &AudioPluginAvailability,
) -> Result<CommsCascadePlan, PeqError> {
    let mut warnings = Vec::new();
    let headphone = req.headphone_query.as_deref().and_then(find_headphone_spec);
    if let Some(q) = req.headphone_query.as_deref()
        && headphone.is_none()
        && !q.trim().is_empty()
    {
        warnings.push(format!(
            "Unknown headphone '{q}' — falling back to generic curve / provided AutoEQ"
        ));
    }

    let mut filters = Vec::new();
    let mut base_preamp = None;
    let mut title = "Generic Comms Clarity".to_string();
    let recommended_gain = headphone
        .map(|h| h.recommended_gain)
        .unwrap_or(GainMode::Low);

    if let Some(autoeq) = &req.stage1_autoeq {
        base_preamp = autoeq.preamp_db;
        filters.extend(autoeq.filters.iter().cloned());
        title = headphone
            .map(|h| format!("{} + Comms Clarity", h.display_name))
            .unwrap_or_else(|| "AutoEQ + Comms Clarity".to_string());
        if req.enable_stage2_comms_clarity {
            filters.extend(default_ansi_s35_sii_overlay());
        }
    } else if let Some(spec) = headphone {
        title = spec.display_name.to_string();
        if spec.id == "beyerdynamic-mmx-330-pro" && req.enable_stage2_comms_clarity {
            // Exact combined Stage 1 + Stage 2 tuning (single HPF/LPF, no double boost).
            base_preamp = Some(COMMS_PREAMP_MMX_330_PRO_DB);
            filters.extend(mmx_330_pro_comms_filters());
        } else if req.enable_stage2_comms_clarity {
            filters.extend(default_ansi_s35_sii_overlay());
        }
    } else if req.enable_stage2_comms_clarity {
        filters.extend(default_ansi_s35_sii_overlay());
    }

    let preamp_db = compute_cascade_preamp_db(base_preamp, &filters)?;

    let (compressor, compressor_plugin) = match req.compressor {
        Some(cfg) => {
            validate_comms_compressor(&cfg)?;
            let plugin = plugins.preferred_compressor();
            if plugin.is_none() {
                warnings.push(
                    "Stage 4 compressor skipped: no lsp-plugins/swh-plugins detected on host (graceful fallback)"
                        .to_string(),
                );
            }
            (Some(cfg), plugin)
        }
        None => (None, None),
    };

    Ok(CommsCascadePlan {
        title,
        headphone,
        recommended_gain,
        preamp_db,
        filters,
        compressor,
        compressor_plugin,
        warnings,
    })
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

    #[test]
    fn parse_apo_full_accepts_hp_lp_and_biquad_response_matches_expectations() {
        let apo = "\
Filter 1: ON HP Fc 100 Hz Q 0.71\n\
Filter 2: ON LPQ Fc 9500 Hz Q 0.71\n\
Filter 3: ON PK Fc 3300 Hz Gain 3.5 dB Q 1.8\n";
        let full = parse_apo_full(apo).unwrap();
        assert_eq!(full.filters.len(), 3);
        assert_eq!(full.filters[0].kind, PwFilterKind::HighPass);
        assert!(!full.filters[0].kind.uses_gain());
        assert_eq!(full.filters[0].kind.pw_label(), "bq_highpass");
        assert_eq!(full.filters[1].kind, PwFilterKind::LowPass);
        assert!(!full.filters[1].kind.uses_gain());
        assert_eq!(full.filters[1].kind.pw_label(), "bq_lowpass");
        assert!(full.filters[2].kind.uses_gain());

        // 12 dB/oct RBJ Butterworth HPF @ 100 Hz -> ~-3 dB at 100 Hz, ~-12 dB at 50 Hz, ~0 dB at 1 kHz.
        let hpf = &full.filters[0];
        let at_fc = biquad_response_db(hpf, 100.0, 48_000.0);
        let at_oct_below = biquad_response_db(hpf, 50.0, 48_000.0);
        let passband = biquad_response_db(hpf, 1_000.0, 48_000.0);
        assert!((at_fc - (-3.0)).abs() < 0.2, "HPF @ Fc got {at_fc}");
        assert!(
            (at_oct_below - (-12.3)).abs() < 0.6,
            "HPF @ Fc/2 got {at_oct_below}"
        );
        assert!(passband.abs() < 0.1, "HPF passband got {passband}");

        // LPF @ 9500 Hz -> ~-3 dB at 9500 Hz, ~0 dB at 1 kHz.
        let lpf = &full.filters[1];
        assert!((biquad_response_db(lpf, 9_500.0, 48_000.0) - (-3.0)).abs() < 0.5);
        assert!(biquad_response_db(lpf, 1_000.0, 48_000.0).abs() < 0.1);

        // LowShelf & HighShelf respond positively to boost.
        let ls = PwFilterNode {
            kind: PwFilterKind::LowShelf,
            freq_hz: 100.0,
            gain_db: 4.0,
            q: 0.71,
        };
        let hs = PwFilterNode {
            kind: PwFilterKind::HighShelf,
            freq_hz: 8_000.0,
            gain_db: 3.0,
            q: 0.71,
        };
        assert!(biquad_response_db(&ls, 30.0, 48_000.0) > 3.5);
        assert!(biquad_response_db(&hs, 16_000.0, 48_000.0) > 2.5);
        assert_eq!(biquad_response_db(&ls, 100.0, 100.0), 0.0);
    }

    #[test]
    fn mmx_330_pro_alias_and_four_stage_comms_cascade_work_offline() {
        let by_name = find_headphone_spec("beyerdynamic MMX 330 PRO").unwrap();
        let by_alias = find_headphone_spec("DT 900 PRO X").unwrap();
        assert_eq!(by_name.id, by_alias.id);
        assert_eq!(by_name.impedance_ohm, 48);
        assert_eq!(by_name.driver_type, DriverType::OpenBack);
        assert_eq!(by_name.recommended_gain, GainMode::Low);
        assert!(by_name.has_mic);
        assert!(find_headphone_spec("").is_none());
        assert!(find_headphone_spec("nonexistent-can").is_none());

        // Without plugins -> graceful fallback warning, compressor_plugin = None.
        let req = CommsCascadeRequest {
            headphone_query: Some("DT 900 PRO X".into()),
            stage1_autoeq: None,
            enable_stage2_comms_clarity: true,
            compressor: Some(CompressorConfig::default()),
        };
        let plan = build_comms_clarity_cascade(&req, &AudioPluginAvailability::default()).unwrap();
        assert_eq!(plan.recommended_gain, GainMode::Low);
        assert_eq!(plan.filters.len(), 7);
        assert_eq!(plan.preamp_db, -4.0);
        assert_eq!(plan.compressor_plugin, None);
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("graceful fallback"))
        );

        // Verify exact MMX 330 PRO filter curve from user spec.
        assert_eq!(plan.filters[0].kind, PwFilterKind::HighPass);
        assert_eq!(plan.filters[0].freq_hz, 100.0);
        assert_eq!(plan.filters[3].freq_hz, 3_300.0);
        assert_eq!(plan.filters[3].gain_db, 3.5);
        assert_eq!(plan.filters[6].kind, PwFilterKind::LowPass);
        assert_eq!(plan.filters[6].freq_hz, 9_500.0);

        // With LSP plugin -> selected over SWH.
        let both = AudioPluginAvailability {
            has_lsp_compressor: true,
            has_swh_compressor: true,
            has_rnnoise: false,
        };
        let plan_lsp = build_comms_clarity_cascade(&req, &both).unwrap();
        assert_eq!(
            plan_lsp.compressor_plugin,
            Some(CompressorPlugin::LspLv2Stereo)
        );
        assert!(plan_lsp.warnings.is_empty());

        // Stage 2 disabled -> MMX 330 PRO preset does not inject Comms Clarity filters.
        let plan_no_s2 = build_comms_clarity_cascade(
            &CommsCascadeRequest {
                enable_stage2_comms_clarity: false,
                compressor: None,
                ..req.clone()
            },
            &AudioPluginAvailability::default(),
        )
        .unwrap();
        assert!(plan_no_s2.filters.is_empty());
        assert_eq!(plan_no_s2.preamp_db, 0.0);

        // With SWH only -> selected cleanly.
        let swh_only = AudioPluginAvailability {
            has_lsp_compressor: false,
            has_swh_compressor: true,
            has_rnnoise: true,
        };
        assert_eq!(
            swh_only.preferred_compressor(),
            Some(CompressorPlugin::SwhLadspaSc4)
        );

        // AutoEQ Stage 1 + Stage 2 overlay + non-finite rejection.
        let autoeq_req = CommsCascadeRequest {
            headphone_query: Some("unknown".into()),
            stage1_autoeq: Some(ApoFullProfile {
                preamp_db: Some(-1.0),
                filters: vec![PwFilterNode {
                    kind: PwFilterKind::Peaking,
                    freq_hz: 2_800.0,
                    gain_db: 4.0,
                    q: 1.5,
                }],
            }),
            enable_stage2_comms_clarity: true,
            compressor: None,
        };
        let auto_plan =
            build_comms_clarity_cascade(&autoeq_req, &AudioPluginAvailability::default()).unwrap();
        assert_eq!(auto_plan.filters.len(), 5);
        assert!(auto_plan.preamp_db <= -6.0);
        assert!(
            auto_plan
                .warnings
                .iter()
                .any(|w| w.contains("Unknown headphone"))
        );

        // Compressor validation boundaries.
        let def_c = CompressorConfig::default();
        assert!(validate_comms_compressor(&def_c).is_ok());
        assert!(
            validate_comms_compressor(&CompressorConfig {
                ratio: 2.9,
                ..def_c
            })
            .is_err()
        );
        assert!(
            validate_comms_compressor(&CompressorConfig {
                ratio: 4.1,
                ..def_c
            })
            .is_err()
        );
        assert!(
            validate_comms_compressor(&CompressorConfig {
                attack_ms: 4.9,
                ..def_c
            })
            .is_err()
        );
        assert!(
            validate_comms_compressor(&CompressorConfig {
                attack_ms: 10.1,
                ..def_c
            })
            .is_err()
        );
        assert!(
            validate_comms_compressor(&CompressorConfig {
                release_ms: 99.9,
                ..def_c
            })
            .is_err()
        );
        assert!(
            validate_comms_compressor(&CompressorConfig {
                release_ms: 150.1,
                ..def_c
            })
            .is_err()
        );
        assert!(
            validate_comms_compressor(&CompressorConfig {
                threshold_db: 1.0,
                ..def_c
            })
            .is_err()
        );
        assert!(
            validate_comms_compressor(&CompressorConfig {
                makeup_db: 13.0,
                ..def_c
            })
            .is_err()
        );
        assert!(compute_cascade_preamp_db(Some(f64::NAN), &[]).is_err());
    }

    #[test]
    fn detect_audio_plugins_at_finds_lsp_swh_and_rnnoise_hermetically() {
        let tmp = tempfile::tempdir().unwrap();
        let ladspa = tmp.path().join("ladspa");
        let lv2 = tmp.path().join("lv2");
        std::fs::create_dir_all(&ladspa).unwrap();
        std::fs::create_dir_all(&lv2).unwrap();

        let empty = detect_audio_plugins_at(&[&ladspa], &[&lv2]);
        assert!(!empty.has_lsp_compressor);
        assert!(!empty.has_swh_compressor);
        assert!(!empty.has_rnnoise);
        assert_eq!(empty.preferred_compressor(), None);

        std::fs::write(ladspa.join("sc4_1882.so"), b"").unwrap();
        std::fs::write(ladspa.join("librnnoise_ladspa.so"), b"").unwrap();
        std::fs::create_dir(lv2.join("lsp-plugins.lv2")).unwrap();

        let found = detect_audio_plugins_at(&[&ladspa], &[&lv2]);
        assert!(found.has_lsp_compressor);
        assert!(found.has_swh_compressor);
        assert!(found.has_rnnoise);
        assert_eq!(
            found.preferred_compressor(),
            Some(CompressorPlugin::LspLv2Stereo)
        );
    }

    #[test]
    fn collect_plugin_search_dirs_merges_abs_env_and_skips_relative_or_dups() {
        let base = [Path::new("/usr/lib/ladspa"), Path::new("/usr/lib64/ladspa")];
        let env_raw = std::ffi::OsString::from("relative/bad::/usr/lib/ladspa:/opt/custom/ladspa");
        let dirs = collect_plugin_search_dirs(&base, Some(&env_raw));
        assert_eq!(
            dirs,
            vec![
                std::path::PathBuf::from("/usr/lib/ladspa"),
                std::path::PathBuf::from("/usr/lib64/ladspa"),
                std::path::PathBuf::from("/opt/custom/ladspa"),
            ]
        );
        let no_env = collect_plugin_search_dirs(&base, None);
        assert_eq!(no_env.len(), 2);

        let tmp = tempfile::tempdir().unwrap();
        let custom_ladspa = tmp.path().join("ladspa");
        let custom_lv2 = tmp.path().join("lv2");
        std::fs::create_dir_all(&custom_ladspa).unwrap();
        std::fs::create_dir_all(custom_lv2.join("lsp-plugins.lv2")).unwrap();
        std::fs::write(custom_ladspa.join("sc4_1882.so"), b"").unwrap();
        let found = detect_audio_plugins_with_env(
            Some(custom_ladspa.as_os_str()),
            Some(custom_lv2.as_os_str()),
        );
        assert!(found.has_lsp_compressor);
        assert!(found.has_swh_compressor);
        assert!(DEFAULT_LADSPA_DIRS.contains(&"/usr/lib/aarch64-linux-gnu/ladspa"));
        assert!(DEFAULT_LV2_DIRS.contains(&"/usr/lib/aarch64-linux-gnu/lv2"));
        assert!(DEFAULT_LADSPA_DIRS.contains(&"/usr/lib/x86_64-linux-gnu/ladspa"));
        assert!(DEFAULT_LV2_DIRS.contains(&"/usr/lib/x86_64-linux-gnu/lv2"));
    }
}
