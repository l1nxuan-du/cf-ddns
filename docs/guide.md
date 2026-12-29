# cf-ddns user guide

[简体中文](guide.zh-CN.md) · [Build and configure](../README.md)

Run the commands below from the repository root. For foreground use, specify a different configuration with `cf-ddns watch --config <path>`. Stop the foreground process with Ctrl+C before installing a service to avoid running two instances.

## Background services

### macOS · LaunchAgent

Run as the signed-in user (no `sudo`). Uses the default CLI configuration path.

```sh
./deploy/macos/install.sh
tail -n 20 ~/Library/Logs/cf-ddns/stderr.log
```

### Linux · systemd

Create `/etc/cf-ddns`, copy `config.json` and `token` there as root with mode `600`, and set `"state_file": "/var/lib/cf-ddns/state.json"` in `config.json`.

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

### Windows · Scheduled Task

In an elevated PowerShell session, place `config.json` and `token` in a dedicated private `%ProgramData%\cf-ddns` directory. The installer restricts managed files to SYSTEM and Administrators and runs the task as SYSTEM.

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

Use relative paths or local drive absolute paths. Links and `~/` are rejected. External token/state files and their parent directories must already be private. Before changing file paths in an installed config, run `Stop-ScheduledTask -TaskName cf-ddns`, edit the paths, and rerun the installer.

## Configuration

See [config.example.json](../config.example.json). Use one zone per configuration and one entry per hostname and type (add separate `A` and `AAAA` entries for dual stack). Use Punycode for IDNs.

| Record option | Default | Effect |
| --- | --- | --- |
| `type` | `AAAA` | `AAAA` for IPv6 or `A` for IPv4. |
| `ttl` | `120` | Seconds (`1` for Auto). |
| `proxied` | `false` | Enables Cloudflare proxying and forces Auto TTL when `true`. |
| `comment` | Omitted | Preserves existing remote comment unless specified. |
| `record_id` | Omitted | Pins a specific Cloudflare DNS record ID. |

- **Address selection.** Automatically excludes temporary, deprecated, tentative, duplicated, detached and anycast addresses. Ranks permanent > secured > EUI-64 > other, then newer creation time and longer preferred lifetime.
- **Credentials.** `CF_DDNS_API_TOKEN` takes precedence over `api_token`, then `api_token_file`.
- **Files.** Relative paths resolve from the config directory. Give each config its own `state_file` (default `state.json`), keep all paths distinct, and leave the adjacent `.lock` file in place.
- **Logging.** `watch` logs to stderr unless `log_file` or `--log-file <path>` (takes precedence) is set.
- **HTTP requests.** `curl_path` picks the executable. `curl_extra_args` appends arguments. User curl config files are disabled (`-q`). Use a trusted binary and avoid tracing requests containing tokens.

## Reloading and troubleshooting

- **Startup and restart.** Each record is checked against Cloudflare as soon as an eligible address is available, even on a cache hit. Only missing or differing records are written. Before deleting a record in Cloudflare, remove its entry and reload. If it is the last entry, disable the service first.
- **Reload.** Network events, retries and Unix `SIGHUP` reload the configuration and token. Failed reloads suspend writes. With no pending retries or changes to record settings or addresses, a reload leaves remote edits unchecked and untouched. The running service remembers verified records in memory. Removing the cache file does not trigger a remote check.
  - On macOS, run `launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`.
  - On Linux, run `sudo systemctl reload cf-ddns`.
- **Record safety.** Without `record_id`, `cf-ddns` creates a record only when confirmed missing, updates only a unique match, and refuses to write if multiple matches exist. With `record_id`, a missing ID, identity mismatch or lookup error refuses to write that record.
- **Query or write errors.** Check the record name in the log, token permissions and connectivity. Failed queries never trigger creation. During operation the service retries after 5, 15, 45 and 120 seconds, then every 300 seconds. Check the log for recovery.

## Upgrading and uninstalling

`sync`, `--force` and `status` have been removed. Disable any scheduled one-off calls, run one `watch` process and check its logs. The first start after an upgrade also reconciles remote records.

- **Selection options removed.** `exclude_temporary`, `prefer_eui64` and `debounce_ms` are ignored. Interfaces that previously allowed temporary addresses and now only have temporary addresses will stop updating and keep the existing DNS value. Records that previously used `prefer_eui64: true` may select a different address.

To upgrade, run `cargo build --locked --release` and rerun your platform installer. Uninstalling removes the service and binary while keeping config, credentials, state and DNS records.

| Platform | Uninstall command |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows (elevated PowerShell) | `.\deploy\windows\Uninstall-CfDdns.ps1` |
