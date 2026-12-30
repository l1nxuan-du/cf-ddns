#!/usr/bin/env bash
set -euo pipefail

if [[ "$(id -u)" -ne 0 ]]; then
  echo "error: run with sudo" >&2
  exit 1
fi

unit=cf-ddns.service
load=$(systemctl show -p LoadState "$unit")
if [[ "$load" != LoadState=not-found ]]; then
  systemctl disable --now "$unit"
fi
# A missing unit file alone does not prove that its process stopped.
active=$(systemctl show -p ActiveState "$unit")
if [[ "$active" != ActiveState=inactive ]]; then
  echo "error: cannot confirm $unit stopped ($active); keeping files" >&2
  exit 1
fi
rm -f /etc/systemd/system/cf-ddns.service /usr/local/bin/cf-ddns
systemctl daemon-reload

echo "Removed cf-ddns systemd service and binary."
echo "Config, credentials, lock files and any legacy cache were preserved."
