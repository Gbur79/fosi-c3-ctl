#!/usr/bin/env bash
# Install fosi-c3-ctl binaries (ZERO-GL gate), icons, desktop entries, and optional restart.
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)
skip_build=0; desktop_shortcut=0; restart_apps=0; autostart_tray=0; dry_run=0
usage() { printf 'Usage: ./dev-tools/install-local.sh [--skip-build] [--desktop-shortcut] [--autostart] [--restart] [--dry-run] [-h|--help]\n'; }
while (( $# > 0 )); do
    case "$1" in
        --skip-build) skip_build=1; shift ;; --desktop-shortcut) desktop_shortcut=1; shift ;;
        --autostart) autostart_tray=1; shift ;; --restart) restart_apps=1; shift ;;
        --dry-run) dry_run=1; shift ;; -h|--help) usage; exit 0 ;;
        *) printf 'Unknown option: %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

bin_dir="$HOME/.local/bin"; app_dir="$HOME/.local/share/applications"
icon_base="$HOME/.local/share/icons/hicolor"; svg_src="$repo_root/packaging/fosi-c3-gui.svg"
uid=$(id -u); desktop_dir=""
(( desktop_shortcut )) && desktop_dir=$(command -v xdg-user-dir >/dev/null 2>&1 && xdg-user-dir DESKTOP || printf '%s' "$HOME/Desktop")
run_cmd() { if (( dry_run )); then printf 'DRY-RUN:'; printf ' %q' "$@"; printf '\n'; else "$@"; fi; }
check_zero_gl() {
    local gl_re='libGL\.so|libGLX\.so|libEGL\.so|libvulkan\.so|libgbm\.so|libOpenGL\.so' bin_src="$1" out
    command -v ldd >/dev/null 2>&1 || { printf 'ZERO-GL: ldd missing (fail-closed)\n' >&2; exit 1; }
    out=$(LC_ALL=C ldd "$bin_src") || { printf 'ZERO-GL: ldd failed on %s\n' "$bin_src" >&2; exit 1; }
    if grep -qE "$gl_re" <<<"$out"; then
        printf 'ZERO-GL: forbidden GL/Vulkan/GBM lib in %s\n' "$bin_src" >&2; grep -E "$gl_re" <<<"$out" >&2; exit 1
    fi
}

(( ! skip_build )) && run_cmd env ALLOW_LTO_RELEASE=1 cargo build --release --locked --workspace --manifest-path "$repo_root/Cargo.toml"
for name in fosi-c3 fosi-c3-tray fosi-c3-gui; do
    bin_src="$repo_root/target/release/$name"
    if (( ! dry_run )); then
        [[ -x "$bin_src" ]] || { printf 'Missing release binary: %s (omit --skip-build)\n' "$bin_src" >&2; exit 1; }
        check_zero_gl "$bin_src"
    else printf 'DRY-RUN: ZERO-GL ldd %s\n' "$bin_src"; fi
done

if (( restart_apps )); then
    if (( dry_run )); then printf 'DRY-RUN: stop running fosi-c3-tray and fosi-c3-gui (uid=%s)\n' "$uid"
    else
        pkill -u "$uid" -TERM -x fosi-c3-tray 2>/dev/null || true
        pkill -u "$uid" -TERM -x fosi-c3-gui 2>/dev/null || true
        for _ in $(seq 1 20); do
            pgrep -u "$uid" -x fosi-c3-tray >/dev/null || pgrep -u "$uid" -x fosi-c3-gui >/dev/null || break
            sleep 0.1
        done
    fi
fi

run_cmd mkdir -p "$bin_dir" "$app_dir" "$icon_base/scalable/apps"
for name in fosi-c3 fosi-c3-tray fosi-c3-gui; do run_cmd install -m 755 "$repo_root/target/release/$name" "$bin_dir/$name"; done
run_cmd install -m 644 "$svg_src" "$icon_base/scalable/apps/fosi-c3-gui.svg"
if command -v rsvg-convert >/dev/null 2>&1; then
    for sz in 32 48 64 128 256; do
        run_cmd mkdir -p "$icon_base/${sz}x${sz}/apps"
        run_cmd rsvg-convert -w "$sz" -h "$sz" "$svg_src" -o "$icon_base/${sz}x${sz}/apps/fosi-c3-gui.png"
    done
else printf 'NOTE: rsvg-convert not found; installed scalable SVG only.\n' >&2; fi
[[ ! -f "$icon_base/index.theme" && -f /usr/share/icons/hicolor/index.theme ]] && run_cmd cp /usr/share/icons/hicolor/index.theme "$icon_base/index.theme"

write_desktop() {
    local dest="$1" body="$2"
    if (( dry_run )); then printf 'DRY-RUN: write %s\n' "$dest"; return 0; fi
    mkdir -p "$(dirname "$dest")"; printf '%s\n' "$body" > "$dest"; chmod 644 "$dest"
    if command -v desktop-file-validate >/dev/null 2>&1; then desktop-file-validate "$dest"; fi
}
write_desktop "$app_dir/fosi-c3-gui.desktop" "[Desktop Entry]
Type=Application
Name=Fosi Audio C3 Controller
Comment=SPIDER S DAC/Amp Controller and Diagnostics
Exec=$bin_dir/fosi-c3-gui
Icon=fosi-c3-gui
Terminal=false
Categories=AudioVideo;Audio;Mixer;
StartupWMClass=fosi-c3-gui"
if (( desktop_shortcut )); then
    run_cmd mkdir -p "$desktop_dir"
    run_cmd install -m 755 "$app_dir/fosi-c3-gui.desktop" "$desktop_dir/fosi-c3-gui.desktop"
fi
if (( ! dry_run )); then
    command -v gtk-update-icon-cache >/dev/null 2>&1 && [[ -f "$icon_base/index.theme" ]] && gtk-update-icon-cache -f -t "$icon_base" >/dev/null 2>&1 || true
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$app_dir" >/dev/null 2>&1 || true
    command -v kbuildsycoca6 >/dev/null 2>&1 && kbuildsycoca6 --noincremental >/dev/null 2>&1 || true
fi
if (( autostart_tray )); then
    write_desktop "$HOME/.config/autostart/fosi-c3-tray.desktop" "[Desktop Entry]
Type=Application
Name=Fosi Audio C3 Tray
Comment=SPIDER S System Tray Sentinel and Quick Controls
Exec=$bin_dir/fosi-c3-tray
Icon=fosi-c3-gui
Terminal=false
Categories=AudioVideo;Audio;Mixer;
X-KDE-autostart-after=panel
StartupNotify=false"
fi
if (( restart_apps )); then
    if (( dry_run )); then printf 'DRY-RUN: start %s/fosi-c3-tray and %s/fosi-c3-gui\n' "$bin_dir" "$bin_dir"
    else
        setsid -f "$bin_dir/fosi-c3-tray" >/tmp/fosi-c3-tray.log 2>&1 </dev/null
        setsid -f "$bin_dir/fosi-c3-gui" >/tmp/fosi-c3-gui.log 2>&1 </dev/null
    fi
fi
printf 'INSTALL_LOCAL: PASS\n'
