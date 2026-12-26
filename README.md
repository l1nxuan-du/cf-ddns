<h1 align="center">cf-ddns</h1>

<p align="center">Event-driven, zero-polling Cloudflare DDNS for macOS, Linux, and Windows.</p>

<p align="center"><a href="README.zh-CN.md">简体中文</a></p>

`cf-ddns` listens to OS network address events instead of polling, reads addresses directly from the configured network interface (avoiding unrelated TUN/proxy interfaces), excludes OS-marked temporary IPv6 addresses by default (`exclude_temporary: true`, configurable), and invokes system `curl` on initial discovery, when the selected IP or record settings (`ttl`, `proxied`, explicit `comment`) differ from the local state cache, on transient-failure retries, on `status --remote`, or on forced refresh (`sync --force` / `SIGHUP` / `systemctl reload`). Zero listening ports.

> Observed footprint note: on macOS arm64 (`v0.1.0`, idle 128s), parent daemon RSS was ~944 KiB (`top` MEM 1648K); with a stub `curl`, MEM was 1808K at forced refreshes 250 and 500 (2 threads). Transient `curl` subprocesses are excluded. Cross-platform private memory is not guaranteed to stay under a fixed threshold.

It is built for devices with a global IPv6 address or a direct public IPv4 address (VPS/router), not LAN hosts behind IPv4-only NAT.

## Setup

Requires Rust stable to build, system `curl` at runtime, and a Cloudflare API Token scoped to your zone with **Zone → DNS → Edit** (plus **Zone → Zone → Read** if you omit `zone_id`).

1. Build and check your physical interface name:

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

2. Create `config.json` (default: `~/.config/cf-ddns/config.json` on Unix, `%APPDATA%\cf-ddns\config.json` on Windows; set `chmod 600` on Unix):

```json
{
  "zone": "example.com",
  "api_token": "your-cloudflare-api-token",
  "records": [
    {
      "name": "device.example.com",
      "type": "AAAA",
      "interface": "en0"
    }
  ]
}
```

3. Verify and run the first sync (`status` checks local cache only; pass `--remote` for a read-only Cloudflare check without writing DNS):

```sh
./target/release/cf-ddns sync --dry-run
./target/release/cf-ddns sync
./target/release/cf-ddns status           # local cache only: [LOCAL MATCH; UNVERIFIED]
./target/release/cf-ddns status --remote  # read-only API check: [REMOTE SYNCED]
```

### Synchronization and recovery

- Records are identified by full name and type within a zone. Before writing, the client checks Cloudflare, creates a missing record, updates a unique match, and stops that record on ambiguity. To select one of several matches, set `record_id` on that entry. A pinned record must match the ID, name and type. A missing or mismatched target is an error and will never be replaced automatically. Use Punycode for internationalized names.
- `sync --dry-run` uses only local addresses and cache. A cache hit cannot detect manual remote changes. Use `status --remote` to check and `sync --force` to repair. Without `zone_id`, remote checks and forced refreshes resolve the zone again.
- For monitoring, use `status --remote --check`. Exit codes are 0 for all matched, 1 for errors including ambiguous targets, 2 for usage errors, and 3 for missing records, drift or no eligible local IP. Errors take precedence. Without `--check`, differences are informational.
- `watch` re-reads config, token and state on network events, retries and forced refreshes. On Unix, send SIGHUP after editing for immediate reload (`systemctl reload cf-ddns` on Linux). On invalid configuration it keeps the last valid settings, suspends writes and logs the error. Failures retry after 5, 15, 45, 120 and 300 seconds, then every 300 seconds until recovery. No eligible IP leaves DNS intact until a network event.
- Use a separate state file for each configuration. Writers share an adjacent `.lock` file. On contention `sync` fails and `watch` retries. Leave the lock file in place. Use distinct paths for config, token, log and state.

<details>
<summary>All configuration options & CLI flags</summary>

See [config.example.json](config.example.json) for a full template.

- `zone` / `zone_id`: root domain or Cloudflare Zone ID (setting `zone_id` skips the initial zone lookup).
- `api_token` / `api_token_file`: inline token or token file path (supports `~/`); env `CF_DDNS_API_TOKEN` takes precedence.
- `state_file` / `log_file`: optional paths (default: `state.json` next to `config.json`, logs to stderr; `--log-file` overrides `log_file`).
- `debounce_ms`: event coalescing window in ms (default `2000`; continuous bursts capped at `max(10s, debounce_ms)`).
- `curl_path` / `curl_extra_args`: custom `curl` path or extra args (e.g. `["--noproxy", "*"]`). User curl config files are disabled. Use trusted executables and options and avoid trace files.
- `records[]`: `name`, optional `record_id`, `type` (`"AAAA"` or `"A"`, default `"AAAA"`), `interface`, `ttl` (default `120`; `1` = Auto), `proxied` (default `false`), `exclude_temporary` (default `true`), `prefer_eui64` (default `false`), `comment` (when omitted, existing remote comments are preserved).

CLI commands: `interfaces`, `sync [--dry-run] [--force]`, `status [--remote [--check]]`, `watch [--log-file <path>]` (all accept `-c|--config <path>`).

</details>

## Run as a Service

### macOS (LaunchAgent, no `sudo`)

```sh
./deploy/macos/install.sh
launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"   # force refresh
./deploy/macos/uninstall.sh                          # uninstall (keeps config)
```

### Linux (systemd)

Place your config at `/etc/cf-ddns/config.json` (`chmod 600`) with `"state_file": "/var/lib/cf-ddns/state.json"`, then install:

```sh
sudo ./deploy/linux/install.sh
sudo systemctl reload cf-ddns
sudo ./deploy/linux/uninstall.sh
```

### Windows (Scheduled Task as `SYSTEM`)

Use a dedicated installation directory. The installer restricts the directory, executable, config, token, log and state to SYSTEM and Administrators. Keep token and state under this directory where possible. External files and their parent directories must already be private. Unsafe paths are rejected. Re-run the installer after changing file paths.

Place your config at `C:\ProgramData\cf-ddns\config.json` using absolute paths (do not use `~/`), then run from an elevated PowerShell:

```powershell
.\deploy\windows\Install-CfDdns.ps1
.\deploy\windows\Uninstall-CfDdns.ps1
```

To upgrade on any platform, rebuild with `cargo build --locked --release` and re-run the install script.

## License

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
