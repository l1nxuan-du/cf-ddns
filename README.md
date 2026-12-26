# cf-ddns

[简体中文](README.zh-CN.md)

`cf-ddns` updates Cloudflare DNS records when an interface changes address. It listens for network events on macOS, Linux and Windows without polling or opening a listening port.

Use `AAAA` for global IPv6 or `A` for public IPv4. The address must belong to the interface itself. Behind IPv4 NAT, `cf-ddns` cannot discover the router's public address.

## First sync

### 1. Build and find your interface

Install stable Rust and make sure the system `curl` is available at runtime. Run these commands from the repository root. In PowerShell, use `.\target\release\cf-ddns.exe` for the executable.

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

Find your address in a row with `GLOBAL` set to `yes` and copy the interface name. By default, `cf-ddns` skips addresses the OS marks as temporary.

### 2. Configure one record

[Create a Cloudflare API token](https://developers.cloudflare.com/fundamentals/api/get-started/create-token/) scoped to your zone. Grant **Zone → DNS → Edit**. For the `zone` lookup below, also grant **Zone → Zone → Read**. Supply `zone_id` instead of `zone` to skip the lookup.

Create the configuration directory and save the token in a plain text file named `token` beside `config.json`. Keep both files private.

| Platform | Default CLI configuration |
| --- | --- |
| macOS and Linux | `~/.config/cf-ddns/config.json` |
| Windows | `%APPDATA%\cf-ddns\config.json` |

On Unix, use mode `700` for the directory and `600` for both files. To use another configuration, append `--config <path>` to `sync`, `status` or `watch`.

Save this as `config.json`, replacing the zone, full hostname and interface. Set `type` to `A` for IPv4.

```json
{
  "zone": "example.com",
  "api_token_file": "token",
  "records": [
    {
      "name": "home.example.com",
      "type": "AAAA",
      "interface": "en0"
    }
  ]
}
```

### 3. Preview, publish and verify

Preview the selected address against the local cache, then read the record from Cloudflare. Neither command writes DNS.

```sh
./target/release/cf-ddns sync --dry-run
./target/release/cf-ddns status --remote
```

`[REMOTE MISSING]` is expected for a new hostname. **The example sets a 120-second TTL and disables proxying**, exposing the address even if the record was previously proxied. To keep proxying enabled, set `"proxied": true` on the record.

Once you have checked the settings, publish the address and verify it through the Cloudflare API.

```sh
./target/release/cf-ddns sync
./target/release/cf-ddns status --remote --check
```

Look for `[REMOTE SYNCED]` on each record. If you see `[NO ELIGIBLE IP]` or `SKIP`, check the interface, address family and flags with `interfaces`. A skipped record keeps its existing DNS value.

## Keep DNS up to date

Run `./target/release/cf-ddns watch` in the foreground or install a service below. The watcher syncs once at startup, then waits for network events.

### macOS · LaunchAgent

Run as the signed-in user, without `sudo`. The agent uses the default CLI configuration path.

```sh
./deploy/macos/install.sh
tail -n 20 ~/Library/Logs/cf-ddns/stderr.log
```

### Linux · systemd

Create `/etc/cf-ddns` and copy both files there as root with mode `600`. In `/etc/cf-ddns/config.json`, set `"state_file": "/var/lib/cf-ddns/state.json"` at the top level.

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

### Windows · Scheduled Task

Use an elevated PowerShell session. Put `config.json` and `token` in a dedicated, private `%ProgramData%\cf-ddns` directory. The installer restricts managed files to SYSTEM and Administrators and starts the task as SYSTEM.

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

Use relative paths or absolute local drive paths. The installer rejects links and `~/`. External token and state files and their parent directories must already be private.

**Before changing file paths** in an installed configuration, run `Stop-ScheduledTask -TaskName cf-ddns` in an elevated PowerShell session. Edit the paths, then rerun the installer so it checks permissions before restarting the task.

## Checks and recovery

For Linux and Windows services, pass the service configuration to `--config` and run checks as root or Administrator.

| Command | Behavior |
| --- | --- |
| `status` | `[LOCAL MATCH; UNVERIFIED]` confirms a cache match without contacting Cloudflare. |
| `status --remote` | Checks Cloudflare for manual edits without writing DNS. |
| `status --remote --check` | Returns `0` if all match or `3` for drift, missing records or no eligible IP. Errors (`1`) and invalid flags (`2`) take precedence. |
| `sync --force` | Bypasses the cache and writes every eligible record, even if it already matches. |

A normal sync skips records that match the cache. Before writing, `cf-ddns` looks up the full name and type. It creates a missing record or updates a unique match. If several match, set `record_id` to choose one. A missing or mismatched pinned ID causes an error and never triggers a replacement.

`watch` rereads the configuration, token and state on network events, retries and forced refreshes. A failed reload suspends writes. After a failure, retries wait 5, 15, 45 and 120 seconds, then repeat every 300 seconds.

To reload and force a write immediately on Unix, send `SIGHUP`.

- On macOS, run `launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`.
- On Linux, run `sudo systemctl reload cf-ddns`.

## Configuration reference

See [config.example.json](config.example.json) for more options. Use one zone per configuration and one entry per hostname and type. For dual stack, add separate `A` and `AAAA` entries with the same name. Use Punycode for internationalized names.

| Record option | Default | Effect |
| --- | --- | --- |
| `type` | `AAAA` | Selects IPv6 or, with `A`, IPv4. |
| `ttl` | `120` | Seconds. Use `1` for Auto. |
| `proxied` | `false` | Enables Cloudflare proxying and forces Auto TTL when true. |
| `comment` | Omitted | Preserves the existing comment unless you supply one. |
| `exclude_temporary` | `true` | Skips temporary addresses. |
| `prefer_eui64` | `false` | When true, ranks EUI-64 addresses above secured addresses. Permanent addresses still take priority. |

- **Credentials.** `CF_DDNS_API_TOKEN` takes precedence over `api_token`, then `api_token_file`. If you copy the template, remove its `api_token` placeholder before using a token file.
- **Files.** Relative token, state and log paths in JSON resolve from the configuration directory. Give each configuration its own `state_file` (default `state.json`). Keep all paths distinct and leave the adjacent `.lock` file in place. If another writer holds the lock, `sync` fails and `watch` retries.
- **Logging.** `watch` writes to stderr unless you set `log_file`. The CLI option `--log-file <path>` takes precedence.
- **Network events.** `debounce_ms` groups events that arrive close together. The default is `2000` milliseconds.
- **HTTP requests.** `curl_path` selects the executable and `curl_extra_args` adds arguments. User curl configuration files are disabled. Use a trusted executable and avoid tracing requests that contain your token.

## Upgrade or uninstall

To upgrade, rebuild with `cargo build --locked --release` and rerun your platform's installer.

Uninstalling removes the service and binary. Configuration, credentials, state and DNS records remain in place.

| Platform | Uninstall command |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows (elevated PowerShell) | `.\deploy\windows\Uninstall-CfDdns.ps1` |

## License

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
