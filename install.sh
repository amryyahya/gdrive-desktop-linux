#!/bin/sh
# Installs for the current user only; no root needed. "./install.sh --uninstall" reverts it.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
data=${XDG_DATA_HOME:-$HOME/.local/share}
app=$data/gdrive-desktop/app
launcher=$HOME/.local/bin/gdrive-desktop
desktop=$data/applications/gdrive-desktop.desktop
icon=$data/icons/hicolor/scalable/apps/gdrive-desktop.svg
menu=$data/kio/servicemenus/gdrive-desktop.desktop

if [ "${1:-}" = "--uninstall" ]; then
    [ -x "$launcher" ] && "$launcher" --quit 2>/dev/null || true
    rm -rf "$app"
    rm -f "$launcher" "$desktop" "$icon" "$menu" \
        "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/gdrive-desktop.desktop"
    echo "Uninstalled. Settings, cache and backups of synced files were kept."
    exit 0
fi

missing=
command -v rclone >/dev/null || missing="$missing rclone"
command -v fusermount3 >/dev/null || missing="$missing fuse3"
/usr/bin/python3 -c 'import PyQt6.QtWidgets, PyQt6.QtSvg, PyQt6.QtNetwork' 2>/dev/null || missing="$missing PyQt6"
if [ -n "$missing" ]; then
    echo "Missing:$missing" >&2
    echo "Fedora:        sudo dnf install rclone fuse3 python3-pyqt6" >&2
    echo "Debian/Ubuntu: sudo apt install rclone fuse3 python3-pyqt6 python3-pyqt6.qtsvg" >&2
    exit 1
fi

have=$(rclone version | sed -n '1s/^rclone v\([0-9]*\.[0-9]*\).*/\1/p')
if [ -n "$have" ] && [ "$(printf '1.66\n%s\n' "$have" | sort -V | head -n 1)" != 1.66 ]; then
    echo "rclone $have is too old; 1.66 or newer is needed. Get it from https://rclone.org/downloads/" >&2
    exit 1
fi

mkdir -p "$app" "$(dirname "$launcher")" "$(dirname "$desktop")" "$(dirname "$icon")" "$(dirname "$menu")"
rm -rf "$app/gdrive_desktop"
cp -R "$here/gdrive_desktop" "$app/"
find "$app" -name __pycache__ -type d -prune -exec rm -rf {} +
printf '#!/bin/sh\nPYTHONPATH="%s" exec /usr/bin/python3 -m gdrive_desktop "$@"\n' "$app" >"$launcher"
chmod +x "$launcher"
sed "s|@LAUNCHER@|\"$launcher\"|" "$here/data/gdrive-desktop.desktop" >"$desktop"
sed "s|@LAUNCHER@|\"$launcher\"|" "$here/data/servicemenu.desktop" >"$menu"
chmod +x "$menu"  # KDE ignores user service menus that aren't executable
cp "$here/gdrive_desktop/icons/app.svg" "$icon"
# An outdated icon index would hide the new icon; then tell a running KDE desktop to look again.
hicolor=$data/icons/hicolor
[ -f "$hicolor/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -qft "$hicolor" || true
command -v dbus-send >/dev/null && dbus-send --session --type=signal /KIconLoader org.kde.KIconLoader.iconChanged int32:0 2>/dev/null || true
command -v update-desktop-database >/dev/null && update-desktop-database -q "$(dirname "$desktop")" || true
echo "Installed. Start “GDrive Desktop” from the app menu, or run: $launcher"
