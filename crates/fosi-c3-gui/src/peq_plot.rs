use fosi_c3_core::peq::peaking_response_db;
use fosi_c3_core::proto::EqBand;

pub const PLOT_WIDTH: usize = 620;
pub const PLOT_HEIGHT: usize = 168;
const DB_MIN: f64 = -12.0;
const DB_MAX: f64 = 12.0;
const FREQ_MIN: f64 = 20.0;
const FREQ_MAX: f64 = 20_000.0;

#[inline]
fn blend_pixel(buf: &mut [u8], x: usize, y: usize, r: u8, g: u8, b: u8, alpha: f32) {
    if x >= PLOT_WIDTH || y >= PLOT_HEIGHT {
        return;
    }
    let idx = (y * PLOT_WIDTH + x) * 4;
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    buf[idx] = (buf[idx] as f32 * inv + r as f32 * a).round() as u8;
    buf[idx + 1] = (buf[idx + 1] as f32 * inv + g as f32 * a).round() as u8;
    buf[idx + 2] = (buf[idx + 2] as f32 * inv + b as f32 * a).round() as u8;
    buf[idx + 3] = 255;
}

fn db_to_y(db: f64) -> f64 {
    let norm = ((DB_MAX - db) / (DB_MAX - DB_MIN)).clamp(0.0, 1.0);
    8.0 + norm * (PLOT_HEIGHT as f64 - 16.0)
}

fn x_to_freq(x: usize) -> f64 {
    let t = x as f64 / (PLOT_WIDTH.saturating_sub(1)) as f64;
    FREQ_MIN * (FREQ_MAX / FREQ_MIN).powf(t)
}

fn freq_to_x(freq: f64) -> usize {
    let t = (freq / FREQ_MIN).ln() / (FREQ_MAX / FREQ_MIN).ln();
    (t.clamp(0.0, 1.0) * (PLOT_WIDTH.saturating_sub(1)) as f64).round() as usize
}

/// Renders an anti-aliased RGBA8 `620x168` PEQ response curve (20 Hz..20 kHz, -12..+12 dB)
/// with `#EF4444` clipping highlight above `0 dBFS`.
pub fn render_peq_rgba(bands: &[EqBand], preamp_db: i32, fs_hz: f64) -> Vec<u8> {
    let mut buf = vec![0u8; PLOT_WIDTH * PLOT_HEIGHT * 4];

    // Background #0B0F14
    for px in buf.chunks_exact_mut(4) {
        px[0] = 0x0B;
        px[1] = 0x0F;
        px[2] = 0x14;
        px[3] = 0xFF;
    }

    // Horizontal dB gridlines (-6, 0, +6)
    for db in [-6.0_f64, 0.0, 6.0] {
        let y = db_to_y(db).round() as usize;
        let (r, g, b, a) = if db == 0.0 {
            (0x64, 0x74, 0x8B, 0.85)
        } else {
            (0x1E, 0x29, 0x3B, 0.9)
        };
        for x in 0..PLOT_WIDTH {
            blend_pixel(&mut buf, x, y, r, g, b, a);
        }
    }

    // Vertical log-frequency gridlines
    for f in [
        50.0, 100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0,
    ] {
        let x = freq_to_x(f);
        for y in 0..PLOT_HEIGHT {
            blend_pixel(&mut buf, x, y, 0x1E, 0x29, 0x3B, 0.75);
        }
    }

    let zero_y = db_to_y(0.0);
    let active: Vec<&EqBand> = bands.iter().filter(|b| b.is_active()).collect();
    let mut prev_y: Option<f64> = None;

    for x in 0..PLOT_WIDTH {
        let tf = x_to_freq(x);
        let mut db = f64::from(preamp_db);
        for b in &active {
            db += peaking_response_db(b.freq_hz, b.q, b.gain_db, tf, fs_hz);
        }
        let y = db_to_y(db);
        let clipping = db > 0.05;

        // Subtle fill between 0 dB and curve
        if clipping {
            let y_top = y.floor().max(0.0) as usize;
            let y_bot = zero_y.ceil().min((PLOT_HEIGHT - 1) as f64) as usize;
            for yy in y_top..=y_bot {
                blend_pixel(&mut buf, x, yy, 0xEF, 0x44, 0x44, 0.22);
            }
        } else {
            let (y_top, y_bot) = if y < zero_y {
                (y.floor() as usize, zero_y.ceil() as usize)
            } else {
                (zero_y.floor() as usize, y.ceil() as usize)
            };
            for yy in y_top.min(PLOT_HEIGHT - 1)..=y_bot.min(PLOT_HEIGHT - 1) {
                blend_pixel(&mut buf, x, yy, 0x38, 0xBD, 0xF8, 0.11);
            }
        }

        // Curve stroke (connect prev_y..y for steep Q=10 peaks)
        let (cr, cg, cb) = if clipping {
            (0xEF, 0x44, 0x44)
        } else {
            (0x38, 0xBD, 0xF8)
        };
        let (seg_min, seg_max) = match prev_y {
            Some(py) => (py.min(y), py.max(y)),
            None => (y, y),
        };
        let yi_min = (seg_min - 1.0).floor().max(0.0) as usize;
        let yi_max = (seg_max + 1.0).ceil().min((PLOT_HEIGHT - 1) as f64) as usize;
        for yy in yi_min..=yi_max {
            let dist = if (yy as f64) < seg_min {
                seg_min - yy as f64
            } else if (yy as f64) > seg_max {
                yy as f64 - seg_max
            } else {
                0.0
            };
            if dist <= 1.25 {
                let alpha = (1.25 - dist) as f32;
                blend_pixel(&mut buf, x, yy, cr, cg, cb, alpha);
            }
        }
        prev_y = Some(y);
    }

    // Active band center markers
    for b in &active {
        let bx = freq_to_x(b.freq_hz);
        let db = f64::from(preamp_db) + b.gain_db;
        let by = db_to_y(db).round() as usize;
        for dy in -2_i32..=2 {
            for dx in -2_i32..=2 {
                if dx * dx + dy * dy <= 4 {
                    let px = bx as i32 + dx;
                    let py = by as i32 + dy;
                    if px >= 0 && py >= 0 {
                        blend_pixel(&mut buf, px as usize, py as usize, 0xF8, 0xFA, 0xFC, 0.95);
                    }
                }
            }
        }
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use fosi_c3_core::proto::FilterType;

    #[test]
    fn peq_plot_has_expected_dimensions_and_highlights_clipping() {
        let bands = vec![EqBand {
            index: 0,
            filter_type: FilterType::Peak,
            freq_hz: 1_000.0,
            q: 1.41,
            bandwidth: 1.0,
            gain_db: 6.0,
        }];
        let buf = render_peq_rgba(&bands, 0, 48_000.0);
        assert_eq!(buf.len(), PLOT_WIDTH * PLOT_HEIGHT * 4);
        let has_red = buf
            .chunks_exact(4)
            .any(|px| px[0] > 200 && px[1] < 100 && px[2] < 100);
        assert!(has_red, "expected clipping redline above 0 dBFS");
    }
}
