#!/usr/bin/env bash
# Start the x86_64 build and verify the selected kernel before testing Android navigation.
set -euo pipefail
cd "$(dirname "$0")/.."
kernel=${AICLAW_MOBILE_KERNEL:-go}
if [[ "$kernel" == rust ]]; then
  source scripts/rust-smoke-db.sh
  fixture=$(mktemp -d)
  trap 'rm -rf "$fixture"' EXIT
  seed_rust_session_db "$fixture/sessions.db"
  bash scripts/build-android-apk.sh --debug --target x86_64 --features rust-kernel
  apk=$(find src-tauri/gen/android/app/build/outputs/apk -name '*debug*.apk' -print | while IFS= read -r path; do
    if unzip -Z1 "$path" | grep -Fx 'lib/x86_64/libaiclaw_mobile_lib.so' >/dev/null; then
      echo "$path"
      break
    fi
  done)
else
  bash scripts/build-kernel.sh android-sim
  libs=src-tauri/gen/android/app/src/main/jniLibs/x86_64
  mkdir -p "$libs"
  cp src-tauri/native/x86_64-linux-android/libagent.so "$libs/"
  bash scripts/build-android-apk.sh --debug --target x86_64
  apk=$(find src-tauri/gen/android/app/build/outputs/apk -name '*debug*.apk' -print -quit)
fi
test -s "$apk"
adb install -r "$apk"
if [[ "$kernel" == rust ]]; then
  adb shell run-as com.aiclaw.mobile mkdir -p private
  adb shell -T "run-as com.aiclaw.mobile sh -c 'set -C; cat > private/sessions.db'" < "$fixture/sessions.db"
  adb exec-out run-as com.aiclaw.mobile cat private/sessions.db > "$fixture/installed.db"
  cmp "$fixture/sessions.db" "$fixture/installed.db"
fi
adb shell monkey -p com.aiclaw.mobile -c android.intent.category.LAUNCHER 1
kernel_ready() {
  if [[ "$kernel" == rust ]]; then
    adb exec-out run-as com.aiclaw.mobile cat private/sessions.db > "$fixture/started.db" &&
      rust_session_was_restored "$fixture/started.db"
  else
    adb shell "run-as com.aiclaw.mobile sh -c 'test -s private/sessions.db && test -s private/aiclaw.db'"
  fi
}
diagnose() {
  adb shell run-as com.aiclaw.mobile ls -l private workspace || true
  adb shell dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' || true
  adb shell uiautomator dump /sdcard/aiclaw-window.xml >/dev/null &&
    adb shell cat /sdcard/aiclaw-window.xml | head -c 8000 || true
  adb logcat -b crash -d | tail -80 || true
  adb logcat -d | grep -Ei 'com.aiclaw.mobile|tauri|console|SIGSEGV|SIGABRT|panic:|FATAL' | tail -100 || true
}
fail() {
  echo "$1" >&2
  diagnose
  exit 1
}
for _ in {1..60}; do
  if kernel_ready; then
    if [[ "$kernel" == go ]]; then
      # Exercise the scratch root created by the native host with the app's UID.
      adb shell "run-as com.aiclaw.mobile sh -c 'cd \"\$(find cache -type d -name sessions)\" && mkdir aiclaw-smoke && rmdir aiclaw-smoke'"
    fi
    echo "Android started its embedded $kernel kernel"
    if [[ "$kernel" == rust ]]; then
      visible_message() {
        adb shell uiautomator dump /sdcard/aiclaw-window.xml >/dev/null &&
          adb shell cat /sdcard/aiclaw-window.xml | grep -F 'Restore this message' >/dev/null
      }
      for _ in {1..10}; do
        if visible_message; then break; fi
        sleep 1
      done
      visible_message || fail "The restored chat message did not appear in the WebView"
      echo "Android restored an existing chat in the WebView"
    fi
    # At the root chat page, Back should background the app.
    home=$(adb shell cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME | tail -1 | tr -d '\r')
    home_package=${home%%/*}
    test "$home" != "$home_package"
    focused() { adb shell dumpsys window | grep 'mCurrentFocus='; }
    pid=$(adb shell pidof com.aiclaw.mobile) || fail "AIClaw stopped before the Back test"
    adb shell input keyevent KEYCODE_BACK
    for _ in {1..20}; do
      if focused | grep -F "$home_package/"; then break; fi
      sleep 0.5
    done
    focused | grep -F "$home_package/" || fail "Back did not return to the Android launcher"
    adb shell monkey -p com.aiclaw.mobile -c android.intent.category.LAUNCHER 1
    for _ in {1..20}; do
      if focused | grep -F 'com.aiclaw.mobile/'; then break; fi
      sleep 0.5
    done
    focused | grep -F 'com.aiclaw.mobile/' || fail "Android did not resume AIClaw"
    test -n "$pid" && test "$(adb shell pidof com.aiclaw.mobile)" = "$pid" ||
      fail "Back replaced or stopped the AIClaw process"
    echo "Android backgrounded and resumed the app after Back"
    # Deliver a real system share to the running app and verify the durable handoff.
    adb shell am start -W -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT share-fixture \
      -n com.aiclaw.mobile/com.aiclaw.permissions.ReceiveShareActivity
    for _ in {1..20}; do
      if adb shell "run-as com.aiclaw.mobile sh -c 'cat files/share-inbox/*/manifest.json'" 2>/dev/null | grep -q share-fixture; then
        echo "Android received a shared draft"
        exit 0
      fi
      sleep 0.5
    done
    fail "Android did not receive the system share"
  fi
  sleep 1
done
fail "The app did not initialize the session database and restore the fixture"
