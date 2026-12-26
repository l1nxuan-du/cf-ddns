# cf-ddns

[简体中文](README.zh-CN.md)

`cf-ddns` updates Cloudflare DNS records when an interface address changes. It listens for OS network events on macOS, Linux and Windows without polling or opening a listening port.

Use `AAAA` for global IPv6 or `A` for public IPv4. The address must belong to the interface itself; behind IPv4 NAT, `cf-ddns` cannot discover the router's public address.

## First sync

### 1. Build and choose an interface

Install stable Rust and make sure `curl` is available at runtime. Run commands from the repository root (on Windows PowerShell, use `.\target\release\cf-ddns.exe`).

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

Pick a row with `GLOBAL` set to `yes` and copy the interface name. Temporary addresses are skipped automatically.

### 2. Minimal configuration

[Create a Cloudflare API token](https://developers.cloudflare.com/fundamentals/api/get-started/create-token/) scoped to your zone with **Zone → DNS → Edit** (plus **Zone → Zone → Read** if using `zone` instead of `zone_id`). Save the token in a private plain text file named `token` beside `config.json`.

| Platform | Default CLI configuration |
| --- | --- |
| macOS and Linux | `~/.config/cf-ddns/config.json` |
| Windows | `%APPDATA%\cf-ddns\config.json` |

On Unix, set mode `700` on the directory and `600` on both files. To use another file, pass `--config <path>` to `sync`, `status` or `watch`.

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

Set `type` to `A` for IPv4.

### 3. Sync and verify

> **Warning before writing:** The minimal config uses `ttl: 120` and `proxied: false`. Disabling proxying can expose your origin IP, even if the record was previously proxied. To keep or enable proxying, set `"proxied": true` on the record. Manual `sync` checks Cloudflare even on a cache hit and writes whenever remote values differ, which may overwrite manual remote edits or recreate intentionally deleted records.

```sh
./target/release/cf-ddns sync
./target/release/cf-ddns status
```

Look for `[REMOTE SYNCED]` on every record. `status` is read-only, contacts Cloudflare, requires credentials, and displays the local selected IP, local cache and remote value (preserving local info and marking remote `<unknown>` if the query fails). If you see `[NO ELIGIBLE IP]` or `SKIP`, check the interface, family and flags with `interfaces`; skipped records keep their existing DNS value.

## Commands

| Command | Behavior |
| --- | --- |
| `sync` | Verifies every eligible record against Cloudflare (even on cache hit) and writes only on diff. Skips records without an eligible IP. |
| `status` | Read-only check combining local selection, cache and Cloudflare. Exit `0` all match; `3` drift, missing or no eligible IP; `1` runtime/remote error; `2` invalid arguments. |
| `watch` | Event-driven daemon using the cache to skip redundant checks; retries on failure. |
| `interfaces` | Lists interface addresses and flags. |

## Expandable guides

<details>
<summary>Platform installation (background service)</summary>

Run `./target/release/cf-ddns watch` in the foreground, or install one of the services below. `watch` syncs once at startup, then waits for network events.

#### macOS · LaunchAgent

Run as the signed-in user (no `sudo`). Uses the default CLI configuration path.

```sh
./deploy/macos/install.sh
tail -n 20 ~/Library/Logs/cf-ddns/stderr.log
```

#### Linux · systemd

Create `/etc/cf-ddns`, copy `config.json` and `token` there as root with mode `600`, and set `"state_file": "/var/lib/cf-ddns/state.json"` in `config.json`.

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

#### Windows · Scheduled Task

In an elevated PowerShell session, place `config.json` and `token` in a dedicated private `%ProgramData%\cf-ddns` directory. The installer restricts managed files to SYSTEM and Administrators and runs the task as SYSTEM.

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

Use relative paths or local drive absolute paths. Links and `~/` are rejected. External token/state files and their parent directories must already be private. Before changing file paths in an installed config, run `Stop-ScheduledTask -TaskName cf-ddns`, edit the paths, and rerun the installer.

</details>

<details>
<summary>Checks, troubleshooting and recovery</summary>

For Linux and Windows services, run checks as root or Administrator with `--config` pointing to the service config.

- **Record safety.** Without `record_id`, `cf-ddns` creates a record only when confirmed missing, updates only a unique match, and refuses to write if multiple matches exist. With `record_id`, a missing ID, identity mismatch or lookup error refuses to write that record.
- **Force rewrite.** `sync --force` writes eligible records even when remote values already match. Daily syncing does not require `--force`.
- **Watch reload and retries.** `watch` rereads config, token and state on network events, retries and forced refreshes; failed reloads suspend writes. After a failure, retries back off at `5`, `15`, `45`, `120` seconds, then every `300` seconds.
- **Manual reload on Unix.** Sending `SIGHUP` reloads and forces a write:
  - macOS: `launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`
  - Linux: `sudo systemctl reload cf-ddns`

</details>

<details>
<summary>Low-frequency configuration reference</summary>

See [config.example.json](config.example.json). Use one zone per configuration and one entry per hostname and type (add separate `A` and `AAAA` entries for dual stack; use Punycode for IDNs).

| Record option | Default | Effect |
| --- | --- | --- |
| `type` | `AAAA` | `AAAA` for IPv6 or `A` for IPv4. |
| `ttl` | `120` | Seconds (`1` for Auto). |
| `proxied` | `false` | Enables Cloudflare proxying and forces Auto TTL when `true`. |
| `comment` | Omitted | Preserves existing remote comment unless specified. |
| `record_id` | Omitted | Pins a specific Cloudflare DNS record ID. |

- **Address selection.** Automatically excludes temporary, deprecated, tentative, duplicated, detached and anycast addresses. Ranks permanent > secured > EUI-64 > other, then newer creation time and longer preferred lifetime.
- **Debounce.** Event coalescing uses an internal default of `2000` ms.
- **Credentials.** `CF_DDNS_API_TOKEN` takes precedence over `api_token`, then `api_token_file`. Remove the `api_token` placeholder when using a token file.
- **Files.** Relative paths resolve from the config directory. Give each config its own `state_file` (default `state.json`), keep all paths distinct, and leave the adjacent `.lock` file in place.
- **Logging.** `watch` logs to stderr unless `log_file` or `--log-file <path>` (takes precedence) is set.
- **HTTP requests.** `curl_path` picks the executable; `curl_extra_args` appends arguments. User curl config files are disabled (`-q`). Use a trusted binary and avoid tracing requests containing tokens.

</details>

<details>
<summary>Upgrade notes and uninstall</summary>

Before upgrading:

- **Removed flags.** `sync --dry-run`, `status --remote` and `status --check` are removed and now exit with code `2` before any write. Update scripts accordingly.
- **Selection options removed.** `exclude_temporary`, `prefer_eui64` and `debounce_ms` are removed from the config schema (unknown keys are ignored when loading old files, and `debounce_ms` is fixed at `2000` ms). Interfaces that previously allowed temporary addresses and now only have temporary addresses will stop updating and keep the existing DNS value. Records that previously used `prefer_eui64: true` may select a different address.
- **Behavior changes.** `status` now contacts Cloudflare and requires API credentials. Manual `sync` checks Cloudflare even on a cache hit and may overwrite manual remote edits or recreate intentionally deleted records.

To upgrade, run `cargo build --locked --release` and rerun your platform installer. Uninstalling removes the service and binary while keeping config, credentials, state and DNS records.

| Platform | Uninstall command |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows (elevated PowerShell) | `.\deploy\windows\Uninstall-CfDdns.ps1` |

</details>

## License

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
