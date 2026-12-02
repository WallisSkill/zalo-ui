#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [ "$(id -u)" -eq 0 ]; then
    BIN_DIR="/usr/local/bin"
    APP_DIR="/usr/local/share/applications"
    ICON_DIR="/usr/local/share/icons/hicolor/256x256/apps"
elif command -v sudo >/dev/null 2>&1; then
    echo "Cài đặt WiS Zalo vào /usr/local/bin (yêu cầu quyền sudo)..."
    exec sudo bash "$0" "$@"
else
    BIN_DIR="$HOME/.local/bin"
    APP_DIR="$HOME/.local/share/applications"
    ICON_DIR="$HOME/.local/share/icons/hicolor/256x256/apps"
fi

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

install -m 755 "$SCRIPT_DIR/wiszalo" "$BIN_DIR/wiszalo"
install -m 644 "$SCRIPT_DIR/wiszalo.desktop" "$APP_DIR/wiszalo.desktop"
install -m 644 "$SCRIPT_DIR/wiszalo.png" "$ICON_DIR/wiszalo.png"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
fi

echo "Đã cài đặt thành công WiS Zalo tại $BIN_DIR/wiszalo"
echo "Chạy ứng dụng bằng lệnh: wiszalo (hoặc mở từ menu ứng dụng)."
