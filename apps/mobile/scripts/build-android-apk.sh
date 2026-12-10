#!/usr/bin/env bash
set -euo pipefail
for argument in "$@"; do
  if [[ "$argument" == *rust-kernel* && -z "${BINDGEN_EXTRA_CLANG_ARGS:-}" ]]; then
    ndk=${NDK_HOME:-${ANDROID_NDK_HOME:-${ANDROID_NDK_LATEST_HOME:-}}}
    if [[ -z "$ndk" && -n "${ANDROID_HOME:-}" ]]; then
      ndk=$(find "$ANDROID_HOME/ndk" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort -V | tail -1 || true)
    fi
    if [[ -n "$ndk" ]]; then
      for sysroot in "$ndk"/toolchains/llvm/prebuilt/*/sysroot; do
        if [[ -d "$sysroot" ]]; then
          export BINDGEN_EXTRA_CLANG_ARGS="--sysroot=\"$sysroot\""
          break
        fi
      done
    fi
    break
  fi
done
log=$(mktemp)
trap 'rm -f "$log"' EXIT
for attempt in 1 2 3; do
  if npx --no-install tauri android build --apk --ci "$@" 2>&1 | tee "$log"; then
    exit 0
  else
    status=$?
  fi
  if [[ $attempt == 3 ]] || ! grep -Fq 'Received status code 429' "$log"; then
    exit "$status"
  fi
  delay=$((30 * attempt))
  echo "Gradle dependency download was rate limited. Retrying in ${delay}s." >&2
  sleep "$delay"
done
