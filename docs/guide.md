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

As root, create `/etc/cf-ddns` with mode `700`, then copy `config.json` and `token` there with mode `600`.

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

### Windows · Scheduled Task

In an elevated PowerShell session, place `config.json` and `token` in a dedicated private `%ProgramData%\cf-ddns` directory. The installer restricts managed files to SYSTEM and Administrators and runs the task as SYSTEM.

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-ScheduledTaskInfo -TaskName cf-ddns | Select-Object LastRunTime,LastTaskResult
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

The task starts asynchronously. Compare log timestamps with the latest start. Configuration and path validation errors go to stderr only. If the task exits without a fresh log entry, stop the task and run `& "$env:ProgramData\cf-ddns\cf-ddns.exe" watch --config "$env:ProgramData\cf-ddns\config.json" --log-file "$env:ProgramData\cf-ddns\cf-ddns.log"` in an elevated PowerShell session for diagnostics. A valid configuration will sync real DNS records.

For the token file, use a relative path or a local drive absolute path. The installer rejects links and `~/`. External token files and their parent directories must already be private. Before changing paths in an installed configuration, run `Stop-ScheduledTask -TaskName cf-ddns`, edit the paths, and rerun the installer.

## Configuration

See [config.example.json](../config.example.json). Use one zone per configuration and one entry per hostname and type (add separate `A` and `AAAA` entries for dual stack). Use Punycode for IDNs. Unknown or misplaced fields are rejected. See the upgrade notes for supported legacy fields.

| Record option | Default | Effect |
| --- | --- | --- |
| `type` | `AAAA` | `AAAA` for IPv6 or `A` for IPv4. |
| `ttl` | `120` | Seconds (`1` for Auto). |
| `proxied` | `false` | Enables Cloudflare proxying and forces Auto TTL when `true`. |
| `comment` | Omitted | Preserves existing remote comment unless specified. |
| `record_id` | Omitted | Pins a specific Cloudflare DNS record ID. |

- **Address selection.** Automatically excludes temporary, deprecated, tentative, duplicated, detached and anycast addresses. Ranks permanent > secured > EUI-64 > other, then newer creation time and longer preferred lifetime.
- **Credentials.** `CF_DDNS_API_TOKEN` takes precedence over `api_token`, then `api_token_file`.
- **Files and locking.** Relative token and log paths in the configuration resolve from its directory. The lock allows one `watch` process per resolved configuration path. Do not start separate instances through different hard links to the same file. Keep that directory writable and leave `<config filename>.lock` (normally `config.json.lock`) in place while running. When using a symlink, the lock resides beside the target file. Restart after retargeting the link. Keep config, lock, token and log paths distinct.
- **Logging.** Logs go to stderr unless you set `log_file`. The CLI option `--log-file <path>` takes precedence and resolves relative to the working directory. Once the configuration and paths pass validation, token errors also go to the selected log.
- **HTTP requests.** Set `curl_path` to a trusted executable. A relative path with a directory (such as `./bin/curl`) resolves from the config directory. A bare name uses system lookup rules. `curl_extra_args` appends arguments. User curl configuration files are disabled (`-q`). Avoid tracing requests containing tokens.

## Reloading and troubleshooting

- **Startup and restart.** Each record is checked against Cloudflare as soon as an eligible address is available. Only missing or differing records are written. Before deleting a record in Cloudflare, remove its entry and confirm the reload succeeded. If it is the last entry, disable the service first.
- **Reload.** Network events, retries and Unix `SIGHUP` reload the configuration and token. Failed reloads suspend writes. With no pending retries or changes to the zone, effective record settings or addresses, a reload leaves remote edits unchecked and untouched. On stop or reload, the current request can finish, but outstanding writes from the old batch are discarded. After sending `SIGHUP`, check the log for `configuration reloaded`. Check each record separately for sync results.
  - On macOS, run `launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`.
  - On Linux, run `sudo systemctl reload cf-ddns`.
- **Record safety.** Without `record_id`, `cf-ddns` creates a record only when confirmed missing, updates only a unique match, and refuses to write if multiple matches exist. With `record_id`, a missing ID, identity mismatch or lookup error refuses to write that record.
- **Query or write errors.** Check record names, token permissions and connectivity. Failed queries never trigger creation. Each failed request retries after 5, 15, 45 and 120 seconds, then every 300 seconds. Reloads and network events do not shorten the delay for unchanged requests. A longer `Retry-After` in seconds takes precedence. HTTP 429 with a delay pauses API calls for this process.

## Upgrading and uninstalling

`sync`, `--force` and `status` have been removed. Disable any scheduled one-off calls, run one `watch` process and check its logs. The first start after an upgrade also reconciles remote records.

- **Older installations.** Disk caching has been removed. The legacy `state_file` setting is ignored. Old snapshots and lock files are left untouched. Stop the old process before upgrading because the lock now lives beside the configuration. Check relative paths to custom curl binaries previously located in the working directory.
- **Selection options removed.** The top-level `debounce_ms` and record fields `exclude_temporary` and `prefer_eui64` are accepted but ignored. Interfaces with only temporary or non-global special-purpose addresses keep their existing DNS records. Records that previously used `prefer_eui64: true` may select a different address.

To upgrade, run `cargo build --locked --release` and rerun your platform installer. Uninstalling removes the service and binary while preserving config, credentials, lock files and DNS records. If the service cannot be confirmed stopped, resolve the reported error before retrying.

| Platform | Uninstall command |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows (elevated PowerShell) | `.\deploy\windows\Uninstall-CfDdns.ps1` |
