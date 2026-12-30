#!/usr/bin/env bash
# Build a self-contained Breve.app bundle at dist/Breve.app.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release

APP="dist/Breve.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp target/release/breve "$APP/Contents/MacOS/breve"
cp packaging/Info.plist "$APP/Contents/Info.plist"
chmod +x "$APP/Contents/MacOS/breve"

# Ad-hoc signature: required so macOS TCC can attribute and remember Screen
# Recording permission for the bundle.
codesign --force --sign - --identifier com.matthewghuang.breve "$APP" >/dev/null 2>&1 \
  || echo "warning: ad-hoc codesign failed; the app still runs but TCC may re-prompt" >&2

echo "Built $APP"
