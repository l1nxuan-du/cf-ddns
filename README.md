# cf-ddns

[简体中文](README.zh-CN.md)

`cf-ddns` updates Cloudflare DNS records when an interface address changes. It listens for OS network events on macOS, Linux and Windows without polling or opening a listening port.

Use `AAAA` for global IPv6 or `A` for public IPv4. The address must belong to the interface itself; behind IPv4 NAT, `cf-ddns` cannot discover the router's public address.

## Build from source

Install stable Rust and make sure `curl` is available at runtime. Run commands from the repository root (on Windows PowerShell, use `.\target\release\cf-ddns.exe`).

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

Choose an address with `GLOBAL` set to `yes` and no `temporary` flag. Replace `en0` in the example with its interface name.

## Configure a record

[Create a Cloudflare API token](https://developers.cloudflare.com/fundamentals/api/get-started/create-token/) scoped to your zone with **Zone → DNS → Edit** (plus **Zone → Zone → Read** if using `zone` instead of `zone_id`). Save the token in a private plain text file named `token` beside `config.json`.

| Platform | Default CLI configuration |
| --- | --- |
| macOS and Linux | `~/.config/cf-ddns/config.json` |
| Windows | `%APPDATA%\cf-ddns\config.json` |

On Unix, set mode `700` on the directory and `600` on both files.

Copy [config.example.json](config.example.json) to the configuration path above. Set `zone`, the record `name` and `interface` to your own values. For IPv4, change `type` to `A`.

## Start

Each start checks Cloudflare and may overwrite manual edits or recreate deleted records. The default `proxied: false` disables proxying and can expose your origin IP. To keep proxying enabled, set `"proxied": true` on the record.

```sh
./target/release/cf-ddns watch
```

Look for `CREATED`, `UPDATED` or `SYNCED` for each record. Leave the process running to update DNS when the address changes. If you see `SKIP`, check the interface name and address family with `interfaces`. The existing record is left untouched.

[Background services, configuration and troubleshooting](docs/guide.md)

## License

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
