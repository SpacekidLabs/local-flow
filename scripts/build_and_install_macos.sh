#!/bin/zsh

set -euo pipefail

ROOT_DIR="${0:A:h:h}"
SIGNING_IDENTITY="${LOCALFLOW_SIGNING_IDENTITY:-LocalFlow Local Code Signing}"
BUILT_APP="$ROOT_DIR/src-tauri/target/debug/bundle/macos/LocalFlow.app"
INSTALLED_APP="/Applications/LocalFlow.app"

IDENTITIES="$(security find-identity -v -p codesigning)"
if [[ "$IDENTITIES" != *"\"$SIGNING_IDENTITY\""* ]]; then
  print -u2 "Missing code-signing identity: $SIGNING_IDENTITY"
  print -u2 "Create or restore that identity before installing LocalFlow."
  exit 1
fi

cd "$ROOT_DIR"
npm run tauri build -- --debug

codesign \
  --force \
  --deep \
  --options runtime \
  --sign "$SIGNING_IDENTITY" \
  --identifier dev.localflow.desktop \
  --entitlements "$ROOT_DIR/src-tauri/Entitlements.plist" \
  "$BUILT_APP"

codesign --verify --deep --strict --verbose=2 "$BUILT_APP"

killall localflow 2>/dev/null || true
ditto --rsrc --extattr "$BUILT_APP" "$INSTALLED_APP"
codesign --verify --deep --strict --verbose=2 "$INSTALLED_APP"
open "$INSTALLED_APP"

print "Installed a consistently signed LocalFlow at $INSTALLED_APP"
