#!/usr/bin/env bash
set -euo pipefail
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
