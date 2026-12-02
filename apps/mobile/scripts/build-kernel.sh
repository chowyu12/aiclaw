#!/usr/bin/env bash
set -euo pipefail
mobile_dir=$(cd "$(dirname "$0")/.." && pwd)
cd "$mobile_dir/../.."
export CGO_ENABLED=1 GOARCH=arm64
case "${1:-}" in
 ios)
  export GOOS=ios
  mode=c-archive
  library=libagent.a
  target=aarch64-apple-ios
  export CC="$(xcrun --sdk iphoneos --find clang) -target arm64-apple-ios14.0 -isysroot $(xcrun --sdk iphoneos --show-sdk-path)"
  ;;
 ios-sim)
  export GOOS=ios
  mode=c-archive
  library=libagent.a
  target=aarch64-apple-ios-sim
  export CC="$(xcrun --sdk iphonesimulator --find clang) -target arm64-apple-ios14.0-simulator -isysroot $(xcrun --sdk iphonesimulator --show-sdk-path)"
  ;;
 android|android-sim)
  export GOOS=android
  mode=c-shared
  library=libagent.so
  target=aarch64-linux-android
  compiler=aarch64-linux-android24-clang
  if [[ "$1" = android-sim ]]; then
    export GOARCH=amd64
    target=x86_64-linux-android
    compiler=x86_64-linux-android24-clang
  fi
  ndk_bin=$(find "${NDK_HOME:?Set NDK_HOME}/toolchains/llvm/prebuilt" -name "$compiler" -print -quit)
  export CC="${ndk_bin:?Android ARM64 clang not found}"
  ;;
 *) echo "expected ios, ios-sim or android" >&2; exit 2;;
esac
out="$mobile_dir/src-tauri/native/$target"
mkdir -p "$out"
go build -trimpath -buildmode="$mode" -o "$out/$library" ./tools/claw-agent/mobile/native
