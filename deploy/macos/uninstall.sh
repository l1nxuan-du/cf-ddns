#!/usr/bin/env bash
set -euo pipefail

LABEL="local.cf-ddns"
PLIST_PATH="$HOME/Library/LaunchAgents/local.cf-ddns.plist"
BIN_DST="$HOME/.local/bin/cf-ddns"
UID_NUM="$(id -u)"
target="gui/${UID_NUM}/${LABEL}"

if launchctl print "$target" >/dev/null 2>&1; then
  launchctl bootout "$target"
else
  status=$?
  # launchctl error 113: Could not find specified service.
  if [[ "$status" -ne 113 ]]; then
    echo "error: cannot query $target (launchctl status $status); keeping files" >&2
    exit "$status"
  fi
fi

rm -f "$PLIST_PATH" "$BIN_DST"
echo "Removed ${LABEL} LaunchAgent and binary."
echo "Config, credentials, lock files and any legacy cache were preserved."
