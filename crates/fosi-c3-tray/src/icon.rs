pub use fosi_c3_core::icon::IconState as TrayIconState;
use fosi_c3_core::icon::render_icon_argb32;
use ksni::Icon;

/// Renders pixel-aligned `22×22` and `48×48` ARGB32 line-art `SPIDER S` icons
/// from the shared `fosi_c3_core::icon` renderer (zero external SVG/image crates).
pub fn build_icon_pixmaps(state: TrayIconState) -> Vec<Icon> {
    [22_i32, 48_i32]
        .into_iter()
        .map(|size| Icon {
            width: size,
            height: size,
            data: render_icon_argb32(state, size as usize),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_expected_argb32_sizes_and_distinct_state_colors() {
        let uac2 = build_icon_pixmaps(TrayIconState::Uac2HiRes);
        let uac1 = build_icon_pixmaps(TrayIconState::Uac1Comms);
        let muted = build_icon_pixmaps(TrayIconState::Muted);
        let off = build_icon_pixmaps(TrayIconState::Disconnected);
        assert_eq!(uac2.len(), 2);
        assert_eq!(uac2[0].width, 22);
        assert_eq!(uac2[0].data.len(), 22 * 22 * 4);
        assert_eq!(uac2[1].width, 48);
        assert_eq!(uac2[1].data.len(), 48 * 48 * 4);
        assert_ne!(uac2[0].data, uac1[0].data);
        assert_ne!(uac1[0].data, muted[0].data);
        assert_ne!(muted[0].data, off[0].data);
    }
}
