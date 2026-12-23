#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
BIN_SRC="${1:-$REPO_DIR/target/release/cf-ddns}"
BIN_DST="/usr/local/bin/cf-ddns"
CFG_DIR="/etc/cf-ddns"
STATE_DIR="/var/lib/cf-ddns"
UNIT_SRC="$REPO_DIR/deploy/linux/cf-ddns.service"
UNIT_DST="/etc/systemd/system/cf-ddns.service"

if [[ "$(id -u)" -ne 0 ]]; then
  echo "error: run with sudo" >&2
  exit 1
fi

if [[ ! -x "$BIN_SRC" ]]; then
  echo "error: binary not found: $BIN_SRC" >&2
  exit 1
fi

install -d -m 700 "$CFG_DIR" "$STATE_DIR"
install -m 755 "$BIN_SRC" "$BIN_DST"
install -m 644 "$UNIT_SRC" "$UNIT_DST"

if [[ ! -f "$CFG_DIR/config.json" ]]; then
  echo "Created directories. Now write $CFG_DIR/config.json (chmod 600), then run:"
  echo "  systemctl daemon-reload && systemctl enable --now cf-ddns"
  exit 0
fi

chmod 600 "$CFG_DIR/config.json"
if [[ -f "$CFG_DIR/token" ]]; then
  chmod 600 "$CFG_DIR/token"
fi

systemctl daemon-reload
systemctl enable cf-ddns
systemctl restart cf-ddns
systemctl status cf-ddns --no-pager
