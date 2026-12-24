#!/bin/sh
# Builds and installs for the current user only; no root needed. "./install.sh --uninstall" reverts it.
# Takes the place of the Python version if that is installed; settings are shared.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
data=${XDG_DATA_HOME:-$HOME/.local/share}
launcher=$HOME/.local/bin/gdrive-desktop
desktop=$data/applications/gdrive-desktop.desktop
icon=$data/icons/hicolor/scalable/apps/gdrive-desktop.svg
menu=$data/kio/servicemenus/gdrive-desktop.desktop

if [ "${1:-}" = "--uninstall" ]; then
    [ -x "$launcher" ] && "$launcher" --quit 2>/dev/null || true
    rm -f "$launcher" "$desktop" "$icon" "$menu" \
        "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/gdrive-desktop.desktop"
    echo "Uninstalled. Settings, cache and backups of synced files were kept."
    exit 0
fi

missing=
for tool in cargo cc rclone fusermount3; do
    command -v $tool >/dev/null || missing="$missing $tool"
done
if [ -n "$missing" ]; then
    echo "Missing:$missing" >&2
    echo "Fedora:        sudo dnf install cargo gcc rclone fuse3" >&2
    echo "Debian/Ubuntu: sudo apt install cargo gcc rclone fuse3" >&2
    exit 1
fi

cd "$here"
cargo build --release --locked
target=${CARGO_TARGET_DIR:-$here/target}

mkdir -p "$(dirname "$launcher")" "$(dirname "$desktop")" "$(dirname "$icon")" "$(dirname "$menu")"
# Into place by rename, so that a running copy isn't disturbed.
cp "$target/release/gdrive-desktop" "$launcher.new"
mv "$launcher.new" "$launcher"
sed "s|@LAUNCHER@|\"$launcher\"|" data/gdrive-desktop.desktop >"$desktop"
sed "s|@LAUNCHER@|\"$launcher\"|" data/servicemenu.desktop >"$menu"
chmod +x "$menu" # KDE ignores user service menus that aren't executable
cp data/app.svg "$icon"
# An outdated icon index would hide the new icon; then tell a running KDE desktop to look again.
hicolor=$data/icons/hicolor
[ -f "$hicolor/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -qft "$hicolor" || true
command -v dbus-send >/dev/null && dbus-send --session --type=signal /KIconLoader org.kde.KIconLoader.iconChanged int32:0 2>/dev/null || true
command -v update-desktop-database >/dev/null && update-desktop-database -q "$(dirname "$desktop")" || true
echo "Installed. Start “GDrive Desktop” from the app menu, or run: $launcher"
