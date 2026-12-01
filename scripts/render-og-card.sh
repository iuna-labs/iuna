#!/usr/bin/env bash
# Render scripts/og-card.html to www/assets/og.png (1200×630) with headless Chrome.
# Usage: scripts/render-og-card.sh   (set CHROME to override the browser binary)
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
chrome="${CHROME:-}"
if [ -z "$chrome" ]; then
  for candidate in \
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
    google-chrome chromium chromium-browser; do
    if command -v "$candidate" >/dev/null 2>&1 || [ -x "$candidate" ]; then chrome="$candidate"; break; fi
  done
fi
[ -n "$chrome" ] || { echo "No Chrome/Chromium found; set CHROME" >&2; exit 1; }

"$chrome" --headless=new --disable-gpu --hide-scrollbars --force-device-scale-factor=1 \
  --window-size=1200,630 --virtual-time-budget=3000 \
  --screenshot="$root/www/assets/og.png" "file://$root/scripts/og-card.html"
