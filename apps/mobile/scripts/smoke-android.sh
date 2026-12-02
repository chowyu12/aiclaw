#!/usr/bin/env bash
# Start the x86_64 build under Android and verify that its Go databases exist.
set -euo pipefail
cd "$(dirname "$0")/.."
bash scripts/build-kernel.sh android-sim
libs=src-tauri/gen/android/app/src/main/jniLibs/x86_64
mkdir -p "$libs"
cp src-tauri/native/x86_64-linux-android/libagent.so "$libs/"
npx --no-install tauri android build --apk --debug --target x86_64 --ci
apk=$(find src-tauri/gen/android/app/build/outputs/apk -name '*debug*.apk' -print -quit)
test -s "$apk"
adb install -r "$apk"
adb shell monkey -p com.aiclaw.mobile -c android.intent.category.LAUNCHER 1
for _ in {1..60}; do
  if adb shell run-as com.aiclaw.mobile find . -name sessions.db | grep -q sessions.db; then
    echo "Android WebView started the embedded kernel"
    exit 0
  fi
  sleep 1
done
adb logcat -d -s AndroidRuntime:E chromium:E
exit 1
