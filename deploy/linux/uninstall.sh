#!/usr/bin/env bash
set -euo pipefail

if [[ "$(id -u)" -ne 0 ]]; then
  echo "error: run with sudo" >&2
  exit 1
fi

systemctl disable --now cf-ddns 2>/dev/null || true
rm -f /etc/systemd/system/cf-ddns.service /usr/local/bin/cf-ddns
systemctl daemon-reload

echo "Stopped and removed cf-ddns systemd service and binary."
echo "Config and state in /etc/cf-ddns and /var/lib/cf-ddns were preserved."
