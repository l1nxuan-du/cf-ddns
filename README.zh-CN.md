# cf-ddns

[English](README.md)

`cf-ddns` 在网卡 IP 地址变化时自动更新 Cloudflare DNS 记录。它监听 macOS、Linux 和 Windows 的网络事件，无需轮询，也不占用监听端口。

公网 IPv6 使用 `AAAA` 记录，公网 IPv4 使用 `A` 记录。地址必须直接分配给本机网卡；位于 IPv4 NAT 后面时，无法获取路由器公网地址。

## 从源构建

安装稳定版 Rust，并确保运行时可调用系统 `curl`。在仓库根目录执行以下命令（Windows PowerShell 请使用 `.\target\release\cf-ddns.exe`）。

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

选择 `GLOBAL` 为 `yes` 且不含 `temporary` 标记的地址，用对应的网卡名替换配置示例的 `en0`。

## 配置

[创建 Cloudflare API 令牌](https://developers.cloudflare.com/fundamentals/api/get-started/create-token/)，限定到目标区域并授予 **区域 → DNS → 编辑**（使用 `zone` 而非 `zone_id` 时还需授予 **区域 → 区域 → 读取**）。将令牌保存为纯文本文件 `token`，与 `config.json` 放在同一目录并限制权限。

| 平台 | 命令行默认配置路径 |
| --- | --- |
| macOS 和 Linux | `~/.config/cf-ddns/config.json` |
| Windows | `%APPDATA%\cf-ddns\config.json` |

在 Unix 上将目录权限设为 `700`，两个文件设为 `600`。

将 [config.example.json](config.example.json) 复制到上表的配置路径，填入自己的区域、域名和网卡名。默认示例使用 IPv6，使用 IPv4 时将 `type` 改为 `A`。

## 启动

每次启动都会核对 Cloudflare，可能覆盖手动修改或重建已删除的记录。默认 `proxied: false` 会关闭代理，可能暴露源站 IP。要保留代理，请在记录中设置 `"proxied": true`。

```sh
./target/release/cf-ddns watch
```

看到 `CREATED`、`UPDATED` 或 `SYNCED` 表示该记录已同步。保持进程运行，网卡地址变化后会自动更新。若显示 `SKIP`，请用 `interfaces` 检查网卡名和地址类型，原有 DNS 记录会保留。

[后台安装、配置与故障排查](docs/guide.zh-CN.md)

## 许可证

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
