#!/bin/zsh
# Builds Lens.app (formerly Lens): the release binary in a minimal background app bundle, code-signed.
# The Accessibility permission is granted to this bundle id (System Settings > Privacy & Security >
# Accessibility > Lens); the id stays local.koi.capture so the grant survives the rename. Signing with a stable identity keeps that grant across rebuilds;
# an ad-hoc signature changes on every build and macOS then asks again.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH"

cargo build --release -p lens

APP=build/Lens.app
rm -rf build/Koi.app  # the bundle before the rename
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp target/release/lens "$APP/Contents/MacOS/lens"
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>local.koi.capture</string>
  <key>CFBundleName</key><string>Lens</string>
  <key>CFBundleDisplayName</key><string>Lens</string>
  <key>CFBundleExecutable</key><string>lens</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
PLIST

# Prefer an Apple Development identity (stable); fall back to ad-hoc. LENS_SIGN_IDENTITY overrides.
IDENTITY="${LENS_SIGN_IDENTITY:-$(security find-identity -p codesigning -v 2>/dev/null | awk '/Apple Development/ {print $2; exit}')}"
if [[ -z "$IDENTITY" ]]; then
  echo "warning: no Apple Development identity; signing ad-hoc (Accessibility must be re-granted after each rebuild)" >&2
  IDENTITY="-"
fi
codesign --force --sign "$IDENTITY" --identifier local.koi.capture "$APP" >/dev/null
codesign --verify "$APP"
echo "built $APP ($(du -sh "$APP" | cut -f1)), signed $( [[ $IDENTITY == "-" ]] && echo ad-hoc || echo 'with Apple Development identity')"
