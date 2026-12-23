#!/usr/bin/env bash
set -euo pipefail

LABEL="local.cf-ddns"
PLIST_PATH="$HOME/Library/LaunchAgents/local.cf-ddns.plist"
BIN_DST="$HOME/.local/bin/cf-ddns"
UID_NUM="$(id -u)"

launchctl bootout "gui/${UID_NUM}/${LABEL}" 2>/dev/null || true

if [[ -f "$PLIST_PATH" ]]; then
  rm -f "$PLIST_PATH"
fi

if [[ -f "$BIN_DST" ]]; then
  rm -f "$BIN_DST"
fi

echo "Stopped and removed ${LABEL} LaunchAgent and binary."
echo "Config and token in ~/.config/cf-ddns were preserved."
