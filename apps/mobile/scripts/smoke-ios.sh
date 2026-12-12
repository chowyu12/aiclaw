#!/usr/bin/env bash
# Boot the app and verify the WebView initialized the embedded Rust kernel.
set -euo pipefail
cd "$(dirname "$0")/.."
[ "$(uname -m)" = arm64 ]
device=$(xcrun simctl list devices available -j | python3 -c 'import json,sys; print(next(d["udid"] for runtime,devices in sorted(json.load(sys.stdin)["devices"].items(),reverse=True) if ".iOS-" in runtime for d in devices if "iPhone" in d["name"]))')
xcrun simctl boot "$device" || xcrun simctl bootstatus "$device" -b
trap 'xcrun simctl shutdown "$device" || true' EXIT
source scripts/rust-smoke-db.sh
npx --no-install tauri ios build --ci --no-sign --target aarch64-sim
app=$(find src-tauri/gen/apple -path '*/aarch64-sim/*.app' -type d -print -quit)
if [ -z "$app" ]; then
  app=$(find src-tauri/gen/apple -name '*.app' -type d | while read -r path; do
    if plutil -extract DTPlatformName raw "$path/Info.plist" 2>/dev/null | grep -qx iphonesimulator; then echo "$path"; fi
  done | head -1)
fi
test -d "$app"
test -x "$app/PlugIns/AIClawShare.appex/AIClawShare"
xcrun simctl bootstatus "$device" -b
xcrun simctl install "$device" "$app"
data=$(xcrun simctl get_app_container "$device" com.aiclaw.mobile data)
home="$data/Library/Application Support/com.aiclaw.mobile/private"
mkdir -p "$home"
seed_rust_session_db "$home/sessions.db"
xcrun simctl launch "$device" com.aiclaw.mobile
for _ in {1..60}; do
  if rust_session_was_restored "$home/sessions.db"; then
    echo "Installed app started its embedded Rust kernel"
    exit 0
  fi
  sleep 1
done
echo "The app did not initialize the session database and restore the fixture" >&2
exit 1
