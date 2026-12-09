#!/bin/sh
# Installs DreamTube for the current user (no root needed).
# Usage: ./install.sh            install
#        ./install.sh --uninstall remove
set -e
here="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)"
bin="$HOME/.local/bin"
apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
icons="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/256x256/apps"

if [ "$1" = "--uninstall" ]; then
    rm -f "$bin/dreamtube" "$apps/dreamtube.desktop" "$icons/dreamtube.png"
    echo "DreamTube removed. Your data is still in ~/.local/share/DreamTube"
    exit 0
fi

mkdir -p "$bin" "$apps" "$icons"
install -m 755 "$here/dreamtube" "$bin/dreamtube"
install -m 644 "$here/dreamtube.png" "$icons/dreamtube.png"
sed "s|^Exec=dreamtube|Exec=$bin/dreamtube|" "$here/dreamtube.desktop" > "$apps/dreamtube.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" >/dev/null 2>&1 || true
# dreamtube:// links (the browser userscript) open the app; keep old streamtube:// links working
if command -v xdg-mime >/dev/null 2>&1; then
    xdg-mime default dreamtube.desktop x-scheme-handler/dreamtube >/dev/null 2>&1 || true
    xdg-mime default dreamtube.desktop x-scheme-handler/streamtube >/dev/null 2>&1 || true
fi

echo "DreamTube installed to $bin/dreamtube"
if ! ldconfig -p 2>/dev/null | grep -q "libmpv\.so"; then
    echo
    echo "DreamTube plays video through libmpv, which isn't installed yet:"
    echo "  Debian/Ubuntu:  sudo apt install libmpv2   (Ubuntu 22.04: libmpv1)"
    echo "  Fedora:         sudo dnf install mpv-libs"
    echo "  Arch:           sudo pacman -S mpv"
fi
echo "Downloads above 360p use yt-dlp and FFmpeg. Install them with your package manager,"
echo "or let DreamTube fetch them (Settings -> Downloads)."
