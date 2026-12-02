#!/usr/bin/env bash
set -euo pipefail

if [ "$(id -u)" -ne 0 ] && [ -f "/usr/local/bin/wiszalo" ] && command -v sudo >/dev/null 2>&1; then
    exec sudo bash "$0" "$@"
fi

rm -f /usr/local/bin/wiszalo \
      /usr/local/share/applications/wiszalo.desktop \
      /usr/local/share/icons/hicolor/256x256/apps/wiszalo.png \
      "$HOME/.local/bin/wiszalo" \
      "$HOME/.local/share/applications/wiszalo.desktop" \
      "$HOME/.local/share/icons/hicolor/256x256/apps/wiszalo.png"

echo "Đã gỡ cài đặt WiS Zalo."
