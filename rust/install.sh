#!/bin/sh
# Installs for the current user only; no root needed. Builds the program first, unless it came with this
# script (as in the download). "./install.sh --uninstall" reverts it.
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

program=$here/gdrive-desktop
tools="rclone fusermount3"
[ -x "$program" ] || tools="cargo cc $tools"
missing=
for tool in $tools; do
    command -v $tool >/dev/null || missing="$missing $tool"
done
if [ -n "$missing" ]; then
    echo "Missing:$missing" >&2
    packages="rclone fuse3"
    [ -x "$program" ] || packages="cargo gcc $packages"
    echo "Fedora:        sudo dnf install $packages" >&2
    echo "Debian/Ubuntu: sudo apt install $packages" >&2
    exit 1
fi

have=$(rclone version | sed -n '1s/^rclone v\([0-9]*\.[0-9]*\).*/\1/p')
if [ -n "$have" ] && [ "$(printf '1.66\n%s\n' "$have" | sort -V | head -n 1)" != 1.66 ]; then
    echo "rclone $have is too old; 1.66 or newer is needed. Get it from https://rclone.org/downloads/" >&2
    exit 1
fi

cd "$here"
if [ ! -x "$program" ]; then
    cargo build --release --locked
    program=${CARGO_TARGET_DIR:-$here/target}/release/gdrive-desktop
fi

mkdir -p "$(dirname "$launcher")" "$(dirname "$desktop")" "$(dirname "$icon")" "$(dirname "$menu")"
# Into place by rename, so that a running copy isn't disturbed.
cp "$program" "$launcher.new"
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
