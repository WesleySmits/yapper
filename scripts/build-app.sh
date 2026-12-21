#!/usr/bin/env bash
# Builds, assembles and signs "Yapper.app". Prints the bundle path last.
#
# Identity (docs/identity.md):
#   T3VOICE_BUNDLE_ID         CFBundleIdentifier. Keep an existing installation's
#                             identifier, so macOS keeps its microphone permission.
#   T3VOICE_KEYCHAIN_SERVICE  Keychain service the app uses; defaults to the
#                             bundle identifier and is written into the bundle.
# Both unset on an account where T3 Voice never ran: local.t3-voice. Unset after
# an earlier run: the build stops until you choose, so a rebuild never silently
# changes identity, microphone permission or Keychain items.
set -euo pipefail

project_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$project_dir"

source "$project_dir/scripts/identity.sh"

if [[ -z "${T3VOICE_BUNDLE_ID+set}" ]]; then
  for marker in "Library/Application Support/T3 Voice" "Library/Logs/T3 Voice"; do
    if [[ -e "$HOME/$marker" ]]; then
      echo "T3VOICE_BUNDLE_ID ontbreekt en er draaide al eerder een T3 Voice op dit account." >&2
      echo "Kies de identiteit van die installatie of een nieuwe: zie docs/identity.md." >&2
      exit 2
    fi
  done
fi
bundle_id="${T3VOICE_BUNDLE_ID-local.t3-voice}"
keychain_service="${T3VOICE_KEYCHAIN_SERVICE-$bundle_id}"
if ! valid_identifier "$bundle_id"; then
  echo "T3VOICE_BUNDLE_ID is ongeldig (zie docs/identity.md)" >&2
  exit 2
fi
if ! valid_identifier "$keychain_service"; then
  echo "T3VOICE_KEYCHAIN_SERVICE is ongeldig (zie docs/identity.md)" >&2
  exit 2
fi
echo "Bundle-ID: $bundle_id · Keychain-service: $keychain_service" >&2
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"

# Cargo.lock is committed. After an intended dependency change, run one
# `cargo build` without --locked and commit the new lockfile.
cargo build --release --locked -p t3-voice

release_dir="$project_dir/target/release"
bundle="$release_dir/Yapper.app"
rm -rf "$bundle"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp assets/Yapper.icns "$bundle/Contents/Resources/Yapper.icns"
cp "$release_dir/t3-voice" "$bundle/Contents/MacOS/t3-voice"
cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleDevelopmentRegion</key><string>nl</string>
  <key>CFBundleDisplayName</key><string>Yapper</string>
  <key>CFBundleExecutable</key><string>t3-voice</string>
  <key>CFBundleIconFile</key><string>Yapper.icns</string>
  <key>CFBundleIdentifier</key><string>$bundle_id</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Yapper</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>15.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>Yapper gebruikt de microfoon voor je spraakgesprek met GPT-Live.</string>
</dict></plist>
PLIST
environment="\"T3VOICE_KEYCHAIN_SERVICE\":\"$keychain_service\""
if [[ "${T3VOICE_CORE_SUMMARIES:-}" == 1 ]]; then
  environment+=',"T3VOICE_CORE_SUMMARIES":"1","T3VOICE_CORE_SHADOW":"1","T3VOICE_CORE_ENVIRONMENT_ID":"local","T3VOICE_SUMMARIZER_MODEL":"gpt-6.1-terra"'
fi
plutil -insert LSEnvironment -json "{$environment}" "$bundle/Contents/Info.plist"
plutil -lint -s "$bundle/Contents/Info.plist"

# A stable identity keeps the microphone permission across rebuilds. It is
# looked up by hash here and never stored in the repository.
identity="$(security find-identity -v -p codesigning | awk '/"Apple Development/ { print $2; exit }')"
if [[ -n "$identity" ]]; then
  echo "Ondertekenen: Apple Development" >&2
else
  identity="-"
  echo "Ondertekenen: ad-hoc (microfoontoestemming vervalt bij elke nieuwe build)" >&2
fi
codesign --force --timestamp=none --sign "$identity" "$bundle"
codesign --verify --strict "$bundle"

printf '%s\n' "$bundle"
