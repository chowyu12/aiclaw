#!/bin/bash
set -euo pipefail

case "$1" in
  prepare)
    bundle=$2 stage=$3 image=$4 version=$5 arch=$6
    identifier=com.github.chowyu12.aiclaw
    # Exit 78 lets the caller open the disk image for a local unsigned build.
    team=$(/usr/bin/codesign -d --verbose=4 "$bundle" 2>&1 | /usr/bin/sed -n 's/^TeamIdentifier=//p') || exit 78
    [[ "$team" =~ ^[A-Z0-9]{10}$ ]] || exit 78
    requirement="=anchor apple generic and identifier \"$identifier\" and certificate leaf[subject.OU] = \"$team\""
    /usr/bin/codesign --verify --strict -R "$requirement" "$bundle" || exit 78

    mount="$stage/mount"
    mkdir "$mount"
    /usr/bin/hdiutil attach -quiet -readonly -nobrowse -mountpoint "$mount" "$image" </dev/null
    trap '/usr/bin/hdiutil detach -quiet "$mount" || /usr/bin/hdiutil detach -force -quiet "$mount"' EXIT
    source="$mount/AIClaw.app"
    [[ -d "$source" && ! -L "$source" ]]
    /usr/bin/ditto "$source" "$stage/new.app"
    info="$stage/new.app/Contents/Info.plist"
    [[ "$(/usr/bin/plutil -extract CFBundleIdentifier raw "$info")" == "$identifier" ]]
    [[ "$(/usr/bin/plutil -extract CFBundleShortVersionString raw "$info")" == "$version" ]]
    [[ "$(/usr/bin/plutil -extract CFBundleExecutable raw "$info")" == AIClaw ]]
    [[ "$(/usr/bin/lipo -archs "$stage/new.app/Contents/MacOS/AIClaw")" == "$arch" ]]
    /usr/bin/codesign --verify --deep --strict -R "$requirement" "$stage/new.app"
    /usr/bin/hdiutil detach -quiet "$mount"
    trap - EXIT
    ;;
  replace)
    bundle=$2 stage=$3 pid=$4
    cleanup() {
      result=$?
      trap - EXIT
      if [[ "$result" != 0 && -d "$stage/previous.app" ]]; then
        if [[ ! -e "$bundle" ]] || /bin/mv "$bundle" "$stage/failed.app"; then
          /bin/mv "$stage/previous.app" "$bundle" && /usr/bin/open "$bundle" || true
        fi
      fi
      if [[ "$result" == 0 || ! -e "$stage/previous.app" ]]; then
        /bin/rm -rf "$stage"
      else
        echo "Previous application preserved at $stage/previous.app" >&2
      fi
      exit "$result"
    }
    trap cleanup EXIT
    for ((attempt=0; attempt<300; attempt++)); do
      if ! kill -0 "$pid" 2>/dev/null; then break; fi
      /bin/sleep 0.2
    done
    if kill -0 "$pid" 2>/dev/null; then exit 1; fi
    [[ -d "$bundle" && ! -L "$bundle" && -d "$stage/new.app" ]]
    /bin/mv "$bundle" "$stage/previous.app"
    /bin/mv "$stage/new.app" "$bundle"
    /usr/bin/open "$bundle"
    ;;
  *) exit 64 ;;
esac
