#!/usr/bin/env bash
set -euo pipefail
mobile_dir=$(cd "$(dirname "$0")/.." && pwd)
cd "$mobile_dir/../.."
export CGO_ENABLED=1 GOARCH=arm64
case "${1:-}" in
 ios)
  export GOOS=ios
  target=aarch64-apple-ios
  export CC="$(xcrun --sdk iphoneos --find clang) -target arm64-apple-ios14.0 -isysroot $(xcrun --sdk iphoneos --show-sdk-path)"
  ;;
 android)
  export GOOS=android
  target=aarch64-linux-android
  ndk_bin=$(find "${NDK_HOME:?Set NDK_HOME}/toolchains/llvm/prebuilt" -name aarch64-linux-android24-clang -print -quit)
  export CC="${ndk_bin:?Android ARM64 clang not found}"
  ;;
 *) echo "expected ios or android" >&2; exit 2;;
esac
out="$mobile_dir/src-tauri/native/$target"
mkdir -p "$out"
go build -trimpath -buildmode=c-archive -o "$out/libagent.a" ./tools/claw-agent/mobile/native
