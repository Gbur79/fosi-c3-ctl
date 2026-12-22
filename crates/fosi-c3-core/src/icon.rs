/// Shared pure-Rust `SPIDER S` icon renderer (zero external SVG/image dependencies).
/// Produces identical geometry/colors for:
/// - `fosi-c3-tray` (`ARGB32` `22×22` & `48×48` SNI pixmaps)
/// - `fosi-c3-gui` (`RGBA8` `64×64` X11 fallback icon)
/// - `packaging/fosi-c3-gui.svg` (Wayland `xdg_app_id` desktop icon)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconState {
    Uac2HiRes,
    Uac1Comms,
    Muted,
    Disconnected,
}

const COLOR_BASE: [u8; 3] = [0xE2, 0xE8, 0xF0]; // #E2E8F0
const COLOR_HIRES: [u8; 3] = [0x38, 0xBD, 0xF8]; // #38BDF8
const COLOR_UAC1: [u8; 3] = [0xF5, 0x9E, 0x0B]; // #F59E0B
const COLOR_ALERT: [u8; 3] = [0xEF, 0x44, 0x44]; // #EF4444
const COLOR_MUTED: [u8; 3] = [0x64, 0x74, 0x8B]; // #64748B

const CHASSIS_L: f32 = 0.12;
const CHASSIS_R: f32 = 0.88;
const CHASSIS_T: f32 = 0.14;
const CHASSIS_B: f32 = 0.86;
const CHASSIS_CR: f32 = 0.10;

fn state_colors(state: IconState) -> ([u8; 3], [u8; 3]) {
    match state {
        IconState::Uac2HiRes => (COLOR_BASE, COLOR_HIRES),
        IconState::Uac1Comms => (COLOR_UAC1, COLOR_UAC1),
        IconState::Muted => (COLOR_UAC1, COLOR_ALERT),
        IconState::Disconnected => (COLOR_MUTED, COLOR_MUTED),
    }
}

fn hex_color(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

/// Renders an `ARGB32` (big-endian `[A, R, G, B]`) square icon buffer for SNI/`ksni`.
pub fn render_icon_argb32(state: IconState, size: usize) -> Vec<u8> {
    render_icon_impl(state, size, false)
}

/// Renders an `RGBA8` (`[R, G, B, A]`) square icon buffer for Slint `Image::from_rgba8`.
pub fn render_icon_rgba(state: IconState, size: usize) -> Vec<u8> {
    render_icon_impl(state, size, true)
}

/// Renders the exact `SPIDER S` chassis geometry as a standalone scalable SVG icon.
pub fn render_icon_svg(state: IconState) -> String {
    let (stroke, badge) = state_colors(state);
    let s = hex_color(stroke);
    let b = hex_color(badge);
    let l = CHASSIS_L * 64.0;
    let r = CHASSIS_R * 64.0;
    let t = CHASSIS_T * 64.0;
    let bot = CHASSIS_B * 64.0;
    let cr = CHASSIS_CR * 64.0;
    let lw = 64.0_f32 * 0.08;
    let fader_lw = lw * 0.85;
    let badge_markup = match state {
        IconState::Uac2HiRes | IconState::Uac1Comms => format!(
            "  <circle cx=\"19.84\" cy=\"21.76\" r=\"4.80\" fill=\"{b}\"/>\n\
             \x20 <circle cx=\"19.84\" cy=\"39.68\" r=\"6.08\" fill=\"{b}\"/>\n"
        ),
        IconState::Muted => format!(
            "  <line x1=\"14.08\" y1=\"17.92\" x2=\"25.60\" y2=\"29.44\" stroke=\"#EF4444\" stroke-width=\"{lw:.2}\" stroke-linecap=\"round\"/>\n\
             \x20 <line x1=\"25.60\" y1=\"17.92\" x2=\"14.08\" y2=\"29.44\" stroke=\"#EF4444\" stroke-width=\"{lw:.2}\" stroke-linecap=\"round\"/>\n\
             \x20 <circle cx=\"19.84\" cy=\"40.96\" r=\"5.76\" fill=\"#EF4444\"/>\n"
        ),
        IconState::Disconnected => format!(
            "  <line x1=\"14.08\" y1=\"33.28\" x2=\"26.88\" y2=\"46.08\" stroke=\"#64748B\" stroke-width=\"{lw:.2}\" stroke-linecap=\"round\"/>\n\
             \x20 <line x1=\"26.88\" y1=\"33.28\" x2=\"14.08\" y2=\"46.08\" stroke=\"#64748B\" stroke-width=\"{lw:.2}\" stroke-linecap=\"round\"/>\n"
        ),
    };
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\" width=\"64\" height=\"64\">\n\
         \x20 <rect x=\"2\" y=\"2\" width=\"60\" height=\"60\" rx=\"12\" fill=\"#0D1117\"/>\n\
         \x20 <polygon points=\"{:.2},{:.2} {:.2},{:.2} {:.2},{:.2} {:.2},{:.2} {:.2},{:.2} {:.2},{:.2} {:.2},{:.2} {:.2},{:.2}\" fill=\"none\" stroke=\"{s}\" stroke-width=\"{lw:.2}\" stroke-linejoin=\"round\"/>\n\
         \x20 <line x1=\"35.84\" y1=\"17.92\" x2=\"35.84\" y2=\"46.08\" stroke=\"{s}\" stroke-width=\"{fader_lw:.2}\" stroke-linecap=\"round\"/>\n\
         \x20 <line x1=\"47.36\" y1=\"17.92\" x2=\"47.36\" y2=\"46.08\" stroke=\"{s}\" stroke-width=\"{fader_lw:.2}\" stroke-linecap=\"round\"/>\n\
         \x20 <circle cx=\"35.84\" cy=\"26.88\" r=\"4.80\" fill=\"{s}\"/>\n\
         \x20 <circle cx=\"47.36\" cy=\"37.12\" r=\"4.80\" fill=\"{s}\"/>\n\
         {badge_markup}\
         </svg>\n",
        l + cr,
        t,
        r - cr,
        t,
        r,
        t + cr,
        r,
        bot - cr,
        r - cr,
        bot,
        l + cr,
        bot,
        l,
        bot - cr,
        l,
        t + cr,
    )
}

fn render_icon_impl(state: IconState, size: usize, rgba_order: bool) -> Vec<u8> {
    let mut data = vec![0u8; size * size * 4];
    let (stroke, badge) = state_colors(state);

    let sf = size as f32;
    let lw = (sf * 0.08).max(1.4);

    let (l, r, t, b, cr) = (CHASSIS_L, CHASSIS_R, CHASSIS_T, CHASSIS_B, CHASSIS_CR);
    draw_line(
        &mut data,
        size,
        l + cr,
        t,
        r - cr,
        t,
        stroke,
        lw,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        l + cr,
        b,
        r - cr,
        b,
        stroke,
        lw,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        l,
        t + cr,
        l,
        b - cr,
        stroke,
        lw,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        r,
        t + cr,
        r,
        b - cr,
        stroke,
        lw,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        l,
        t + cr,
        l + cr,
        t,
        stroke,
        lw,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        r - cr,
        t,
        r,
        t + cr,
        stroke,
        lw,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        l,
        b - cr,
        l + cr,
        b,
        stroke,
        lw,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        r - cr,
        b,
        r,
        b - cr,
        stroke,
        lw,
        rgba_order,
    );

    draw_line(
        &mut data,
        size,
        0.56,
        0.28,
        0.56,
        0.72,
        stroke,
        lw * 0.85,
        rgba_order,
    );
    draw_line(
        &mut data,
        size,
        0.74,
        0.28,
        0.74,
        0.72,
        stroke,
        lw * 0.85,
        rgba_order,
    );
    draw_disc(&mut data, size, 0.56, 0.42, 0.075, stroke, rgba_order);
    draw_disc(&mut data, size, 0.74, 0.58, 0.075, stroke, rgba_order);

    match state {
        IconState::Uac2HiRes | IconState::Uac1Comms => {
            draw_disc(&mut data, size, 0.31, 0.34, 0.075, badge, rgba_order);
            draw_disc(&mut data, size, 0.31, 0.62, 0.095, badge, rgba_order);
        }
        IconState::Muted => {
            draw_line(
                &mut data,
                size,
                0.22,
                0.28,
                0.40,
                0.46,
                COLOR_ALERT,
                lw,
                rgba_order,
            );
            draw_line(
                &mut data,
                size,
                0.40,
                0.28,
                0.22,
                0.46,
                COLOR_ALERT,
                lw,
                rgba_order,
            );
            draw_disc(&mut data, size, 0.31, 0.64, 0.09, COLOR_ALERT, rgba_order);
        }
        IconState::Disconnected => {
            draw_line(
                &mut data,
                size,
                0.22,
                0.52,
                0.42,
                0.72,
                COLOR_MUTED,
                lw,
                rgba_order,
            );
            draw_line(
                &mut data,
                size,
                0.42,
                0.52,
                0.22,
                0.72,
                COLOR_MUTED,
                lw,
                rgba_order,
            );
        }
    }
    data
}

#[allow(clippy::too_many_arguments)]
fn draw_line(
    data: &mut [u8],
    size: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: [u8; 3],
    width: f32,
    rgba_order: bool,
) {
    let sf = size as f32;
    let ax = x0 * sf;
    let ay = y0 * sf;
    let bx = x1 * sf;
    let by = y1 * sf;
    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let t = if len_sq > 0.0 {
                (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dist = ((px - (ax + t * dx)).powi(2) + (py - (ay + t * dy)).powi(2)).sqrt();
            let cov = (width * 0.5 + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(data, size, x, y, rgb, (cov * 255.0) as u8, rgba_order);
            }
        }
    }
}

fn draw_disc(
    data: &mut [u8],
    size: usize,
    cx: f32,
    cy: f32,
    radius: f32,
    rgb: [u8; 3],
    rgba_order: bool,
) {
    let sf = size as f32;
    let r = radius * sf;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - cx * sf;
            let dy = y as f32 + 0.5 - cy * sf;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(data, size, x, y, rgb, (cov * 255.0) as u8, rgba_order);
            }
        }
    }
}

fn blend_px(
    data: &mut [u8],
    size: usize,
    x: usize,
    y: usize,
    rgb: [u8; 3],
    a: u8,
    rgba_order: bool,
) {
    let idx = (y * size + x) * 4;
    let alpha_idx = if rgba_order { idx + 3 } else { idx };
    if a >= data[alpha_idx] {
        if rgba_order {
            data[idx] = rgb[0];
            data[idx + 1] = rgb[1];
            data[idx + 2] = rgb[2];
            data[idx + 3] = a;
        } else {
            data[idx] = a;
            data[idx + 1] = rgb[0];
            data[idx + 2] = rgb[1];
            data[idx + 3] = rgb[2];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_distinct_argb32_and_rgba8_buffers() {
        let a_uac2 = render_icon_argb32(IconState::Uac2HiRes, 22);
        let a_uac1 = render_icon_argb32(IconState::Uac1Comms, 22);
        let a_muted = render_icon_argb32(IconState::Muted, 22);
        let a_off = render_icon_argb32(IconState::Disconnected, 22);
        assert_eq!(a_uac2.len(), 22 * 22 * 4);
        assert_ne!(a_uac2, a_uac1);
        assert_ne!(a_uac1, a_muted);
        assert_ne!(a_muted, a_off);

        let r_uac2 = render_icon_rgba(IconState::Uac2HiRes, 22);
        assert_eq!(r_uac2.len(), a_uac2.len());
        // Verify exact byte-order swap between ARGB32 and RGBA8 on a lit pixel.
        let lit = a_uac2
            .chunks_exact(4)
            .zip(r_uac2.chunks_exact(4))
            .find(|(a, _)| a[0] > 200);
        let (a, r) = lit.expect("expected at least one opaque pixel");
        assert_eq!([a[1], a[2], a[3], a[0]], [r[0], r[1], r[2], r[3]]);
    }

    #[test]
    fn svg_matches_shared_state_colors_and_chassis_geometry() {
        let svg_hires = render_icon_svg(IconState::Uac2HiRes);
        assert!(svg_hires.starts_with("<svg "));
        assert!(svg_hires.contains("#38BDF8"));
        assert!(svg_hires.contains("#E2E8F0"));
        assert!(svg_hires.ends_with("</svg>\n"));
        let svg_muted = render_icon_svg(IconState::Muted);
        assert!(svg_muted.contains("#EF4444"));
        let svg_off = render_icon_svg(IconState::Disconnected);
        assert!(svg_off.contains("#64748B"));
        assert_ne!(svg_hires, svg_muted);
    }
}
