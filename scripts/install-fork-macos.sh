#!/bin/sh
set -eu

repo=ArifKobel/hex
app=/Applications/Hex.app

if [ "$(uname -s)" != Darwin ]; then
  echo "Dieses Skript ist nur für macOS." >&2
  exit 1
fi
if [ "$(uname -m)" != arm64 ]; then
  echo "Hex gibt es nur für Macs mit Apple-Chip (M1 oder neuer)." >&2
  exit 1
fi

work=$(mktemp -d)
mount="$work/mount"
cleanup() {
  hdiutil detach "$mount" -quiet 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT INT TERM

echo "Suche die neueste Version..."
url=$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" \
  | grep -o '"browser_download_url": *"[^"]*macos-arm64\.dmg"' \
  | sed 's/.*"\(https[^"]*\)"$/\1/' \
  | head -n 1)
if [ -z "$url" ]; then
  echo "Im neuesten Release ist keine Mac-Datei." >&2
  exit 1
fi

echo "Lade $(basename "$url")..."
curl -fL --progress-bar -o "$work/Hex.dmg" "$url"

mkdir -p "$mount"
hdiutil attach "$work/Hex.dmg" -nobrowse -readonly -quiet -mountpoint "$mount"
test -d "$mount/Hex.app"

if pgrep -xq hex || pgrep -xq Hex; then
  echo "Beende das laufende Hex..."
  osascript -e 'quit app id "anomaly.hex"' >/dev/null 2>&1 || true
  sleep 2
  pkill -x hex 2>/dev/null || true
  pkill -x Hex 2>/dev/null || true
fi

echo "Installiere nach $app..."
if [ -w /Applications ] && { [ ! -e "$app" ] || [ -w "$app" ]; }; then
  rm -rf "$app"
  ditto "$mount/Hex.app" "$app"
  xattr -dr com.apple.quarantine "$app" 2>/dev/null || true
else
  echo "Dafür braucht macOS dein Passwort."
  sudo rm -rf "$app"
  sudo ditto "$mount/Hex.app" "$app"
  sudo xattr -dr com.apple.quarantine "$app" 2>/dev/null || true
fi

echo "Fertig. Hex startet jetzt."
open "$app"
