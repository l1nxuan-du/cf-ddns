#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
BIN_SRC="${1:-$REPO_DIR/target/release/cf-ddns}"
BIN_DST="$HOME/.local/bin/cf-ddns"
CFG_DIR="$HOME/.config/cf-ddns"
CFG_PATH="$CFG_DIR/config.json"
LOG_DIR="$HOME/Library/Logs/cf-ddns"
PLIST_PATH="$HOME/Library/LaunchAgents/local.cf-ddns.plist"
LABEL="local.cf-ddns"

if [[ ! -x "$BIN_SRC" ]]; then
  echo "error: binary not found or not executable: $BIN_SRC" >&2
  echo "run: cargo build --release" >&2
  exit 1
fi

if [[ ! -f "$CFG_PATH" ]]; then
  echo "error: config not found: $CFG_PATH" >&2
  echo "copy $REPO_DIR/config.example.json to $CFG_PATH and edit it first." >&2
  exit 1
fi

mkdir -p "$(dirname "$BIN_DST")" "$CFG_DIR" "$LOG_DIR" "$HOME/Library/LaunchAgents"
chmod 700 "$CFG_DIR"
chmod 600 "$CFG_PATH"
if [[ -f "$CFG_DIR/token" ]]; then
  chmod 600 "$CFG_DIR/token"
fi

# Atomic binary install
cp "$BIN_SRC" "${BIN_DST}.new"
chmod 755 "${BIN_DST}.new"
mv -f "${BIN_DST}.new" "$BIN_DST"

cat >"$PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>${LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>${BIN_DST}</string>
    <string>watch</string>
    <string>--config</string>
    <string>${CFG_PATH}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>5</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>${LOG_DIR}/stdout.log</string>
  <key>StandardErrorPath</key>
  <string>${LOG_DIR}/stderr.log</string>
</dict>
</plist>
EOF
chmod 644 "$PLIST_PATH"

UID_NUM="$(id -u)"
launchctl bootout "gui/${UID_NUM}/${LABEL}" 2>/dev/null || true
launchctl bootstrap "gui/${UID_NUM}" "$PLIST_PATH"
launchctl kickstart -k "gui/${UID_NUM}/${LABEL}"

echo "Installed and started ${LABEL}"
echo "  binary: ${BIN_DST}"
echo "  config: ${CFG_PATH}"
echo "  plist:  ${PLIST_PATH}"
echo "  logs:   ${LOG_DIR}/stderr.log"
