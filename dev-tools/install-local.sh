#!/usr/bin/env bash
# Install fosi-c3-ctl binaries, icons (SVG + PNG), menu entry, and optional Desktop shortcut.
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)

skip_build=0
desktop_shortcut=0
restart_apps=0
autostart_tray=0
dry_run=0

usage() {
    cat <<'EOF'
Usage: ./dev-tools/install-local.sh [OPTIONS]

Installs fosi-c3, fosi-c3-tray, and fosi-c3-gui into ~/.local/bin,
registers hicolor icons (SVG + PNG sizes 32..256 when rsvg-convert is available),
and installs ~/.local/share/applications/fosi-c3-gui.desktop.

Options:
  --skip-build        Use existing target/release/* binaries without rebuilding
  --desktop-shortcut  Also install an executable shortcut in the Desktop directory
  --autostart         Install ~/.config/autostart/fosi-c3-tray.desktop
  --restart           Restart running fosi-c3-tray and fosi-c3-gui after install
  --dry-run           Print planned actions without modifying files
  -h, --help          Show this help message
EOF
}

while (( $# > 0 )); do
    case "$1" in
        --skip-build) skip_build=1; shift ;;
        --desktop-shortcut) desktop_shortcut=1; shift ;;
        --autostart) autostart_tray=1; shift ;;
        --restart) restart_apps=1; shift ;;
        --dry-run) dry_run=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) printf 'Unknown option: %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

bin_dir="$HOME/.local/bin"
app_dir="$HOME/.local/share/applications"
icon_base="$HOME/.local/share/icons/hicolor"
svg_src="$repo_root/packaging/fosi-c3-gui.svg"
desktop_dir=""
if (( desktop_shortcut )); then
    if command -v xdg-user-dir >/dev/null 2>&1; then
        desktop_dir=$(xdg-user-dir DESKTOP)
    else
        desktop_dir="$HOME/Desktop"
    fi
fi

run_cmd() {
    if (( dry_run )); then
        printf 'DRY-RUN:'
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

if (( ! skip_build )); then
    run_cmd env ALLOW_LTO_RELEASE=1 cargo build --release --locked --workspace --manifest-path "$repo_root/Cargo.toml"
fi

for name in fosi-c3 fosi-c3-tray fosi-c3-gui; do
    bin_src="$repo_root/target/release/$name"
    if (( ! dry_run )) && [[ ! -x "$bin_src" ]]; then
        printf 'Missing release binary: %s (omit --skip-build to compile)\n' "$bin_src" >&2
        exit 1
    fi
done

if (( restart_apps )); then
    if (( dry_run )); then
        printf 'DRY-RUN: stop running fosi-c3-tray and fosi-c3-gui\n'
    else
        pkill -TERM -x fosi-c3-tray 2>/dev/null || true
        pkill -TERM -x fosi-c3-gui 2>/dev/null || true
        for _ in $(seq 1 20); do
            if ! pgrep -x fosi-c3-tray >/dev/null && ! pgrep -x fosi-c3-gui >/dev/null; then
                break
            fi
            sleep 0.1
        done
    fi
fi

run_cmd mkdir -p "$bin_dir" "$app_dir" "$icon_base/scalable/apps"
for name in fosi-c3 fosi-c3-tray fosi-c3-gui; do
    run_cmd install -m 755 "$repo_root/target/release/$name" "$bin_dir/$name"
done

run_cmd install -m 644 "$svg_src" "$icon_base/scalable/apps/fosi-c3-gui.svg"
if command -v rsvg-convert >/dev/null 2>&1; then
    for sz in 32 48 64 128 256; do
        run_cmd mkdir -p "$icon_base/${sz}x${sz}/apps"
        run_cmd rsvg-convert -w "$sz" -h "$sz" "$svg_src" -o "$icon_base/${sz}x${sz}/apps/fosi-c3-gui.png"
    done
else
    printf 'NOTE: rsvg-convert not found; installed scalable SVG only.\n' >&2
fi

if [[ ! -f "$icon_base/index.theme" && -f /usr/share/icons/hicolor/index.theme ]]; then
    run_cmd cp /usr/share/icons/hicolor/index.theme "$icon_base/index.theme"
fi

desktop_content=$(cat <<EOF
[Desktop Entry]
Type=Application
Name=Fosi Audio C3 Controller
Comment=SPIDER S DAC/Amp Controller and Diagnostics
Exec=$bin_dir/fosi-c3-gui
Icon=fosi-c3-gui
Terminal=false
Categories=AudioVideo;Audio;Mixer;
StartupWMClass=fosi-c3-gui
EOF
)

if (( dry_run )); then
    printf 'DRY-RUN: write %s/fosi-c3-gui.desktop\n' "$app_dir"
    if (( desktop_shortcut )); then
        printf 'DRY-RUN: install -m 755 %s/fosi-c3-gui.desktop %s/fosi-c3-gui.desktop\n' "$app_dir" "$desktop_dir"
    fi
else
    printf '%s\n' "$desktop_content" > "$app_dir/fosi-c3-gui.desktop"
    chmod 644 "$app_dir/fosi-c3-gui.desktop"
    if (( desktop_shortcut )); then
        mkdir -p "$desktop_dir"
        install -m 755 "$app_dir/fosi-c3-gui.desktop" "$desktop_dir/fosi-c3-gui.desktop"
    fi
    if command -v desktop-file-validate >/dev/null 2>&1; then
        if (( desktop_shortcut )); then
            desktop-file-validate "$app_dir/fosi-c3-gui.desktop" "$desktop_dir/fosi-c3-gui.desktop"
        else
            desktop-file-validate "$app_dir/fosi-c3-gui.desktop"
        fi
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1 && [[ -f "$icon_base/index.theme" ]]; then
        gtk-update-icon-cache -f -t "$icon_base" >/dev/null 2>&1 || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$app_dir" >/dev/null 2>&1 || true
    fi
    if command -v kbuildsycoca6 >/dev/null 2>&1; then
        kbuildsycoca6 --noincremental >/dev/null 2>&1 || true
    fi
fi

if (( autostart_tray )); then
    autostart_dir="$HOME/.config/autostart"
    autostart_file="$autostart_dir/fosi-c3-tray.desktop"
    autostart_content=$(cat <<EOF
[Desktop Entry]
Type=Application
Name=Fosi Audio C3 Tray
Comment=SPIDER S System Tray Sentinel and Quick Controls
Exec=$bin_dir/fosi-c3-tray
Icon=fosi-c3-gui
Terminal=false
Categories=AudioVideo;Audio;Mixer;
X-KDE-autostart-after=panel
StartupNotify=false
EOF
)
    if (( dry_run )); then
        printf 'DRY-RUN: write %s\n' "$autostart_file"
    else
        mkdir -p "$autostart_dir"
        printf '%s\n' "$autostart_content" > "$autostart_file"
        chmod 644 "$autostart_file"
        if command -v desktop-file-validate >/dev/null 2>&1; then
            desktop-file-validate "$autostart_file"
        fi
    fi
fi

if (( restart_apps )); then
    if (( dry_run )); then
        printf 'DRY-RUN: start %s/fosi-c3-tray and %s/fosi-c3-gui\n' "$bin_dir" "$bin_dir"
    else
        setsid -f "$bin_dir/fosi-c3-tray" >/tmp/fosi-c3-tray.log 2>&1 </dev/null
        setsid -f "$bin_dir/fosi-c3-gui" >/tmp/fosi-c3-gui.log 2>&1 </dev/null
    fi
fi

printf 'INSTALL_LOCAL: PASS\n'
