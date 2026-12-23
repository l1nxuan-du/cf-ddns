<h1 align="center">cf-ddns</h1>

<p align="center">Event-driven, zero-polling Cloudflare DDNS for macOS, Linux, and Windows.</p>

<p align="center"><a href="README.zh-CN.md">简体中文</a></p>

`cf-ddns` listens to OS network address events instead of polling, reads IPs directly from your physical network interface (immune to TUN proxies and temporary privacy IPv6), and calls system `curl` only when an address actually changes (~1 MB private memory, zero listening ports).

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

3. Verify and run the first sync (`status` should report `[IN SYNC]`):

```sh
./target/release/cf-ddns sync --dry-run
./target/release/cf-ddns sync
./target/release/cf-ddns status
```

<details>
<summary>All configuration options & CLI flags</summary>

See [config.example.json](config.example.json) for a full template.

- `zone` / `zone_id`: root domain or Cloudflare Zone ID (setting `zone_id` skips the initial zone lookup).
- `api_token` / `api_token_file`: inline token or token file path (supports `~/`); env `CF_DDNS_API_TOKEN` takes precedence.
- `state_file` / `log_file`: optional paths (default: `state.json` next to `config.json`, logs to stderr; `--log-file` overrides `log_file`).
- `debounce_ms`: event coalescing window in ms (default `2000`; continuous bursts capped at `max(10s, debounce_ms)`).
- `curl_path` / `curl_extra_args`: custom `curl` path or extra args (e.g. `["--noproxy", "*"]`).
- `records[]`: `name`, `type` (`"AAAA"` or `"A"`, default `"AAAA"`), `interface`, `ttl` (default `120`; `1` = Auto), `proxied` (default `false`), `exclude_temporary` (default `true`), `prefer_eui64` (default `false`), `comment`.

CLI commands: `interfaces`, `sync [--dry-run] [--force]`, `status`, `watch [--log-file <path>]` (all accept `-c|--config <path>`).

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

Place your config at `C:\ProgramData\cf-ddns\config.json` using absolute paths (do not use `~/`), then run from an elevated PowerShell:

```powershell
.\deploy\windows\Install-CfDdns.ps1
.\deploy\windows\Uninstall-CfDdns.ps1
```

To upgrade on any platform, rebuild with `cargo build --locked --release` and re-run the install script.

## License

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
