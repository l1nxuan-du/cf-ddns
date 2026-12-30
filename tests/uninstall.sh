#!/usr/bin/env bash
# All commands in the uninstall scripts resolve to stubs, including rm.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

cat >"$root/stub" <<'STUB'
#!/bin/bash
echo "${0##*/} $*" >> "$HOME/calls"
case "${0##*/} $1" in
  "id -u") echo 0 ;;
  "launchctl print")
    case "$scenario" in missing) exit 113 ;; query_error) exit 5 ;; esac ;;
  "systemctl show")
    case "$scenario:$3" in
      query_error:*) exit 5 ;;
      missing:LoadState) echo LoadState=not-found ;;
      *:LoadState) echo LoadState=loaded ;;
      still_active:ActiveState) echo ActiveState=active ;;
      *:ActiveState) echo ActiveState=inactive ;;
    esac ;;
  "launchctl bootout"|"systemctl disable")
    if [[ "$scenario" == stop_error ]]; then exit 5; fi ;;
  "systemctl daemon-reload"|"rm -f") ;;
  *) exit 99 ;;
esac
STUB
chmod +x "$root/stub"
for tool in launchctl systemctl rm id; do ln -s stub "$root/$tool"; done

for os in macos linux; do
  for scenario in success missing stop_error query_error still_active; do
    if [[ "$os:$scenario" == macos:still_active ]]; then continue; fi
    : >"$root/calls"
    rc=0
    HOME="$root" PATH="$root" scenario="$scenario" /bin/bash "deploy/$os/uninstall.sh" >"$root/log" 2>&1 || rc=$?
    case "$scenario" in
      success|missing)
        [[ "$rc" == 0 ]]
        grep -q '^rm -f .*cf-ddns' "$root/calls" ;;
      *)
        [[ "$rc" != 0 ]]
        if grep -q '^rm ' "$root/calls"; then exit 1; fi ;;
    esac
    if [[ "$scenario" == success || "$scenario" == stop_error ]]; then
      grep -Eq '^(launchctl bootout|systemctl disable --now) ' "$root/calls"
    fi
    echo "Passed $os $scenario"
  done
done
