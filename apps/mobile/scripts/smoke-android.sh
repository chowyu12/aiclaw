#!/usr/bin/env bash
# Start the x86_64 build under Android and verify that its Go databases exist.
set -euo pipefail
cd "$(dirname "$0")/.."
bash scripts/build-kernel.sh android-sim
libs=src-tauri/gen/android/app/src/main/jniLibs/x86_64
mkdir -p "$libs"
cp src-tauri/native/x86_64-linux-android/libagent.so "$libs/"
bash scripts/build-android-apk.sh --debug --target x86_64
apk=$(find src-tauri/gen/android/app/build/outputs/apk -name '*debug*.apk' -print -quit)
test -s "$apk"
adb install -r "$apk"
adb shell monkey -p com.aiclaw.mobile -c android.intent.category.LAUNCHER 1
for _ in {1..60}; do
  if adb shell "run-as com.aiclaw.mobile sh -c 'test -s private/sessions.db && test -s private/aiclaw.db'"; then
    # Exercise the scratch root created by the native host with the app's UID.
    adb shell "run-as com.aiclaw.mobile sh -c 'cd \"\$(find cache -type d -name sessions)\" && mkdir aiclaw-smoke && rmdir aiclaw-smoke'"
    # Swipe inside the app's left touch region, beyond the system Back inset.
    density=$(adb shell wm density | awk '/density:/ { value=$NF } END { print value+0 }')
    height=$(adb shell wm size | tr -d '\r' | awk '/size:/ { split($NF, size, "x") } END { print size[2]+0 }')
    test "$density" -gt 0 && test "$height" -gt 0
    x=$((56 * density / 160))
    y=$((height / 4))
    dump_window() {
      adb shell uiautomator dump /sdcard/aiclaw-smoke.xml >/dev/null &&
        adb shell cat /sdcard/aiclaw-smoke.xml
    }
    sidebar_open() {
      local xml
      xml=$(dump_window) || return 1
      [[ "$xml" =~ Close\ sidebar|关闭侧栏 ]] && [[ "$xml" =~ New\ chat|新对话 ]]
    }
    for _ in {1..3}; do
      adb shell input swipe "$x" "$y" "$((x + 100 * density / 160))" "$((y + 16 * density / 160))" 250
      if sidebar_open; then break; fi
    done
    sidebar_open
    adb shell input keyevent KEYCODE_BACK
    for _ in {1..10}; do
      xml=$(dump_window) || continue
      if [[ ! "$xml" =~ Close\ sidebar|关闭侧栏 ]]; then break; fi
    done
    [[ -n "$xml" && ! "$xml" =~ Close\ sidebar|关闭侧栏 ]]
    echo "Android swipe opened the chat sidebar and Back dismissed it"

    # At the root chat page, Back should background the app.
    home=$(adb shell cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME | tail -1 | tr -d '\r')
    home_package=${home%%/*}
    test "$home" != "$home_package"
    focused() { adb shell dumpsys window | grep 'mCurrentFocus='; }
    pid=$(adb shell pidof com.aiclaw.mobile)
    adb shell input keyevent KEYCODE_BACK
    for _ in {1..20}; do
      if focused | grep -F "$home_package/"; then break; fi
      sleep 0.5
    done
    focused | grep -F "$home_package/"
    adb shell monkey -p com.aiclaw.mobile -c android.intent.category.LAUNCHER 1
    for _ in {1..20}; do
      if focused | grep -F 'com.aiclaw.mobile/'; then break; fi
      sleep 0.5
    done
    focused | grep -F 'com.aiclaw.mobile/'
    test "$(adb shell pidof com.aiclaw.mobile)" = "$pid"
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
    exit 1
  fi
  sleep 1
done
adb shell run-as com.aiclaw.mobile pwd
adb shell run-as com.aiclaw.mobile find . -maxdepth 5 | head -80 || true
adb shell dumpsys activity activities | grep -E 'mResumedActivity|topResumedActivity' || true
adb shell uiautomator dump /sdcard/window.xml && adb shell cat /sdcard/window.xml | head -c 6000 || true
adb logcat -b crash -d | tail -180
adb logcat -d | grep -Ei 'com.aiclaw.mobile|tauri|console|go runtime|SIGSEGV|SIGABRT|panic:|FATAL' | tail -160 || true
exit 1
