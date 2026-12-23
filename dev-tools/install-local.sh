#!/usr/bin/env bash
# Install or uninstall fosi-c3-ctl binaries (ZERO-GL gate), icons, desktop entries, and optional restart.
set -Eeuo pipefail
IFS=$'\n\t'

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)
skip_build=0; desktop_shortcut=0; restart_apps=0; autostart_tray=0; dry_run=0; uninstall=0
tmp_desktop=""
cleanup_tmp() {
    if [[ -n "$tmp_desktop" && -e "$tmp_desktop" ]]; then
        rm -f -- "$tmp_desktop"
    fi
}
trap cleanup_tmp EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

usage() {
    printf 'Usage: ./dev-tools/install-local.sh [--skip-build] [--desktop-shortcut] [--autostart] [--restart] [--uninstall] [--dry-run] [-h|--help]\n'
}
while (( $# > 0 )); do
    case "$1" in
        --skip-build) skip_build=1; shift ;;
        --desktop-shortcut) desktop_shortcut=1; shift ;;
        --autostart) autostart_tray=1; shift ;;
        --restart) restart_apps=1; shift ;;
        --uninstall) uninstall=1; shift ;;
        --dry-run) dry_run=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) printf 'Unknown option: %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done
if (( uninstall && (desktop_shortcut || autostart_tray) )); then
    printf 'Cannot combine --uninstall with --desktop-shortcut or --autostart\n' >&2
    exit 2
fi
if [[ -z "${HOME:-}" || "$HOME" != /* || -z "${HOME%/}" ]]; then
    printf 'HOME must be set to a non-root absolute path\n' >&2
    exit 1
fi

home_dir="${HOME%/}"
bin_dir="$home_dir/.local/bin"
app_dir="$home_dir/.local/share/applications"
icon_base="$home_dir/.local/share/icons/hicolor"
if [[ -n "${XDG_CONFIG_HOME:-}" && "$XDG_CONFIG_HOME" == /* && -n "${XDG_CONFIG_HOME%/}" ]]; then
    config_dir="${XDG_CONFIG_HOME%/}"
else
    config_dir="$home_dir/.config"
fi
autostart_file="$config_dir/autostart/fosi-c3-tray.desktop"
svg_src="$repo_root/packaging/fosi-c3-gui.svg"
uid=$(id -u)
desktop_dir=""

resolve_desktop_dir() {
    local d=""
    if command -v xdg-user-dir >/dev/null 2>&1; then
        d=$(xdg-user-dir DESKTOP 2>/dev/null || true)
    fi
    if [[ -z "$d" || "$d" != /* || -z "${d%/}" ]]; then
        d="$home_dir/Desktop"
    fi
    printf '%s' "${d%/}"
}

resolve_log_dir() {
    if [[ -n "${XDG_STATE_HOME:-}" && "$XDG_STATE_HOME" == /* && -n "${XDG_STATE_HOME%/}" ]]; then
        printf '%s/fosi-c3' "${XDG_STATE_HOME%/}"
    elif [[ -n "${HOME:-}" && "$HOME" == /* && -n "${HOME%/}" ]]; then
        printf '%s/.local/state/fosi-c3' "${HOME%/}"
    elif [[ -n "${XDG_RUNTIME_DIR:-}" && "$XDG_RUNTIME_DIR" == /* && -n "${XDG_RUNTIME_DIR%/}" ]]; then
        printf '%s/fosi-c3' "${XDG_RUNTIME_DIR%/}"
    else
        printf 'install-local: no absolute XDG_STATE_HOME, HOME, or XDG_RUNTIME_DIR for logs\n' >&2
        return 1
    fi
}

run_cmd() {
    if (( dry_run )); then
        printf 'DRY-RUN:'
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

check_zero_gl() {
    local gl_re='libGL\.so|libGLX\.so|libEGL\.so|libvulkan\.so|libgbm\.so|libOpenGL\.so' bin_src="$1" out
    command -v ldd >/dev/null 2>&1 || { printf 'ZERO-GL: ldd missing (fail-closed)\n' >&2; exit 1; }
    out=$(LC_ALL=C ldd "$bin_src") || { printf 'ZERO-GL: ldd failed on %s\n' "$bin_src" >&2; exit 1; }
    if grep -qE "$gl_re" <<<"$out"; then
        printf 'ZERO-GL: forbidden GL/Vulkan/GBM lib in %s\n' "$bin_src" >&2
        grep -E "$gl_re" <<<"$out" >&2
        exit 1
    fi
}

apps_running() {
    pgrep -u "$uid" -x fosi-c3-tray >/dev/null 2>&1 || pgrep -u "$uid" -x fosi-c3-gui >/dev/null 2>&1
}

stop_apps() {
    if (( dry_run )); then
        printf 'DRY-RUN: stop running fosi-c3-tray and fosi-c3-gui (uid=%s)\n' "$uid"
        return 0
    fi
    pkill -u "$uid" -TERM -x fosi-c3-tray 2>/dev/null || true
    pkill -u "$uid" -TERM -x fosi-c3-gui 2>/dev/null || true
    for _ in $(seq 1 30); do
        apps_running || return 0
        sleep 0.1
    done
    printf 'NOTE: escalating to SIGKILL for running fosi-c3 app(s) (uid=%s)\n' "$uid" >&2
    pkill -u "$uid" -KILL -x fosi-c3-tray 2>/dev/null || true
    pkill -u "$uid" -KILL -x fosi-c3-gui 2>/dev/null || true
    for _ in $(seq 1 10); do
        apps_running || return 0
        sleep 0.1
    done
    printf 'Failed to stop running fosi-c3-tray/fosi-c3-gui (uid=%s)\n' "$uid" >&2
    exit 1
}

spawn_logged() {
    local bin_path="$1" log_path="$2"
    if (( dry_run )); then
        printf 'DRY-RUN: start %q (log: %q)\n' "$bin_path" "$log_path"
        return 0
    fi
    command -v python3 >/dev/null 2>&1 || { printf 'python3 missing (fail-closed)\n' >&2; exit 1; }
    command -v setsid >/dev/null 2>&1 || { printf 'setsid missing (fail-closed)\n' >&2; exit 1; }
    PYTHONDONTWRITEBYTECODE=1 python3 -B - "$bin_path" "$log_path" <<'PY'
import fcntl, os, stat, sys

bin_path, log_path = sys.argv[1], sys.argv[2]
if not os.path.isabs(bin_path) or not os.path.isabs(log_path):
    sys.exit("install-local: spawn paths must be absolute")
log_dir, log_name = os.path.split(log_path)
if not log_dir or not log_name:
    sys.exit(f"install-local: invalid log path: {log_path}")
parent = os.path.dirname(log_dir)
if parent and parent != "/" and not os.path.exists(parent):
    os.makedirs(parent, exist_ok=True)
try:
    os.mkdir(log_dir, 0o700)
except FileExistsError:
    pass
uid = os.getuid()
dir_flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
try:
    dfd = os.open(log_dir, dir_flags)
except OSError as exc:
    sys.exit(f"install-local: unsafe or inaccessible log dir {log_dir}: {exc}")
try:
    dst = os.fstat(dfd)
    if dst.st_uid != uid:
        sys.exit(f"install-local: log dir not owned by uid {uid}: {log_dir}")
    os.fchmod(dfd, 0o700)
    lflags = os.O_WRONLY | os.O_CREAT | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_CLOEXEC
    try:
        lfd = os.open(log_name, lflags, 0o600, dir_fd=dfd)
    except OSError as exc:
        sys.exit(f"install-local: unsafe log file {log_path}: {exc}")
    try:
        lst = os.fstat(lfd)
        if not stat.S_ISREG(lst.st_mode) or lst.st_uid != uid:
            sys.exit(f"install-local: unsafe log file {log_path}")
        os.fchmod(lfd, 0o600)
        os.ftruncate(lfd, 0)
        cur_flags = fcntl.fcntl(lfd, fcntl.F_GETFL)
        fcntl.fcntl(lfd, fcntl.F_SETFL, cur_flags & ~os.O_NONBLOCK)
        dn = os.open(os.devnull, os.O_RDONLY | os.O_CLOEXEC)
        try:
            os.dup2(dn, 0)
        finally:
            os.close(dn)
        os.dup2(lfd, 1)
        os.dup2(lfd, 2)
    finally:
        os.close(lfd)
finally:
    os.close(dfd)
os.execvp("setsid", ["setsid", "-f", bin_path])
PY
}

refresh_caches() {
    if (( dry_run )); then
        return 0
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1 && [[ -f "$icon_base/index.theme" ]]; then
        gtk-update-icon-cache -f -t "$icon_base" >/dev/null 2>&1 || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1 && [[ -d "$app_dir" ]]; then
        update-desktop-database "$app_dir" >/dev/null 2>&1 || true
    fi
    if command -v kbuildsycoca6 >/dev/null 2>&1; then
        kbuildsycoca6 --noincremental >/dev/null 2>&1 || true
    fi
}

write_desktop() {
    local dest="$1" body="$2" dest_dir
    if (( dry_run )); then
        printf 'DRY-RUN: write %s\n' "$dest"
        return 0
    fi
    dest_dir=$(dirname -- "$dest")
    mkdir -p -- "$dest_dir"
    tmp_desktop=$(mktemp "$dest_dir/.fosi-c3-XXXXXX.desktop")
    printf '%s\n' "$body" > "$tmp_desktop"
    chmod 644 "$tmp_desktop"
    if command -v desktop-file-validate >/dev/null 2>&1; then
        desktop-file-validate "$tmp_desktop"
    fi
    mv -f -- "$tmp_desktop" "$dest"
    tmp_desktop=""
}

if (( uninstall )); then
    if (( restart_apps )); then stop_apps; fi
    desktop_dir=$(resolve_desktop_dir)
    # Explicit exact paths only; never touches ~/.config/fosi-c3/ or ~/.local/state/fosi-c3/.
    targets=(
        "$bin_dir/fosi-c3"
        "$bin_dir/fosi-c3-tray"
        "$bin_dir/fosi-c3-gui"
        "$app_dir/fosi-c3-gui.desktop"
        "$autostart_file"
        "$desktop_dir/fosi-c3-gui.desktop"
        "$icon_base/scalable/apps/fosi-c3-gui.svg"
    )
    for sz in 32 48 64 128 256; do
        targets+=("$icon_base/${sz}x${sz}/apps/fosi-c3-gui.png")
    done
    for path in "${targets[@]}"; do
        if [[ -e "$path" || -L "$path" ]]; then
            run_cmd rm -f -- "$path"
        fi
    done
    refresh_caches
    printf 'UNINSTALL_LOCAL: PASS (config/state preserved)\n'
    exit 0
fi

if (( desktop_shortcut )); then
    desktop_dir=$(resolve_desktop_dir)
fi

if (( ! skip_build )); then
    run_cmd env ALLOW_LTO_RELEASE=1 cargo build --release --locked --workspace --manifest-path "$repo_root/Cargo.toml"
fi
for name in fosi-c3 fosi-c3-tray fosi-c3-gui; do
    bin_src="$repo_root/target/release/$name"
    if (( ! dry_run )); then
        [[ -x "$bin_src" ]] || { printf 'Missing release binary: %s (omit --skip-build)\n' "$bin_src" >&2; exit 1; }
        check_zero_gl "$bin_src"
    else
        printf 'DRY-RUN: ZERO-GL ldd %s\n' "$bin_src"
    fi
done
if (( ! dry_run )); then
    [[ -f "$svg_src" ]] || { printf 'Missing icon SVG: %s\n' "$svg_src" >&2; exit 1; }
fi

log_dir=""
if (( restart_apps )); then
    log_dir=$(resolve_log_dir)
    stop_apps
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
refresh_caches
if (( autostart_tray )); then
    write_desktop "$autostart_file" "[Desktop Entry]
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
    spawn_logged "$bin_dir/fosi-c3-tray" "$log_dir/fosi-c3-tray.log"
    spawn_logged "$bin_dir/fosi-c3-gui" "$log_dir/fosi-c3-gui.log"
fi
printf 'INSTALL_LOCAL: PASS\n'
