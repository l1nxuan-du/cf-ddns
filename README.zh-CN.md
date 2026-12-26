<h1 align="center">cf-ddns</h1>

<p align="center">面向 macOS、Linux、Windows 的事件驱动、零轮询 Cloudflare DDNS。</p>

<p align="center"><a href="README.md">English</a></p>

`cf-ddns` 直接监听操作系统网卡地址变化事件而非定时轮询，按配置的网卡名读取地址（避开无关 TUN/代理接口），默认排除系统标记的临时 IPv6 地址（`exclude_temporary: true`，可关闭），并在首次发现、本机地址或记录配置（`ttl`、`proxied`、显式 `comment`）与本地缓存不一致、失败重试、`status --remote` 只读核验或手动强制刷新（`sync --force` / `SIGHUP` / `systemctl reload`）时调用系统 `curl`。零监听端口。

> 资源说明：本机 macOS arm64 实测（`v0.1.0`，空闲 128 秒），父进程 RSS 约 944 KiB（`top` MEM 1648K）；以模拟 `curl` 执行强制刷新时，第 250、500 次采样 MEM 均为 1808K（2 线程）。该数据不含瞬态 `curl` 子进程，也不代表跨平台私有内存上限。

适用于拥有公网 IPv6 或直接分配公网 IPv4 的设备（家宽 IPv6、VPS、路由器），不适用于纯 IPv4 NAT 后的内网主机。

## 快速开始

构建需要 Rust stable，运行需要系统 `curl`，并在 Cloudflare 创建限定目标域名的 API Token（权限：`区域 -> DNS -> 编辑`；若不填 `zone_id` 另加 `区域 -> 区域 -> 读取`）。

1. 构建并查看物理网卡名称：

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

2. 创建 `config.json`（Unix 默认 `~/.config/cf-ddns/config.json`，Windows 默认 `%APPDATA%\cf-ddns\config.json`；Unix 建议 `chmod 600`）：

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

3. 预演并完成首次同步（`status` 默认只核对本地缓存；加 `--remote` 可只读核验 Cloudflare 远端记录，不会写入 DNS）：

```sh
./target/release/cf-ddns sync --dry-run
./target/release/cf-ddns sync
./target/release/cf-ddns status           # 仅比对本地缓存：[LOCAL MATCH; UNVERIFIED]
./target/release/cf-ddns status --remote  # 只读核验远端：[REMOTE SYNCED]
```

### 同步与恢复

- 同一个 Zone 内，按完整域名和类型识别记录。写入前先查 Cloudflare，查不到时创建，唯一匹配时更新，有多条时停止该条同步。要管理其中一条，可在该记录中填写 `"record_id": "实际记录 ID"`。指定 ID 后会校验 ID、名称和类型，目标丢失或不符时报错，不会创建替代记录。国际化域名使用 Punycode。
- `sync --dry-run` 仅根据本机地址和缓存预演。缓存命中时不会主动发现远端手动修改，使用 `status --remote` 检查，使用 `sync --force` 修复。若未配置 `zone_id`，远端检查和强制刷新会重新查询 Zone。
- 监控脚本使用 `status --remote --check`。全部匹配返回 0，查询失败或目标冲突返回 1，参数错误返回 2，记录缺失、配置或地址不匹配、无可用本地地址返回 3。查询失败优先。省略 `--check` 时差异仅显示在输出中。
- `watch` 在网络事件、重试和强制刷新时重新读取配置、令牌和状态。Unix 修改配置后可立即发送 SIGHUP（Linux 服务使用 `systemctl reload cf-ddns`）。配置无效时保留上次有效配置，暂停写入并记录错误。失败后依次等待 5、15、45、120、300 秒，此后每 300 秒重试，恢复后停止计时。无可用地址时保留原 DNS，等待新的网络事件。
- 每份配置使用独立的状态文件。写入进程使用相邻的 `.lock` 文件互斥，锁被占用时 `sync` 报错，`watch` 稍后重试。请保留锁文件，并确保配置、令牌、日志和状态使用不同路径。

<details>
<summary>完整配置项与 CLI 参数</summary>

完整示例见 [config.example.json](config.example.json)。

- `zone` / `zone_id`：主域名或 Cloudflare Zone ID（填写 `zone_id` 可跳过首次区域查询）。
- `api_token` / `api_token_file`：内联 Token 或令牌文件路径（支持 `~/`）；环境变量 `CF_DDNS_API_TOKEN` 优先。
- `state_file` / `log_file`：可选路径（默认在 `config.json` 同目录写 `state.json`，日志输出到 stderr；`--log-file` 优先于 `log_file`）。
- `debounce_ms`：事件去抖合并窗口，单位毫秒（默认 `2000`，持续突发时总等待上限 `max(10s, debounce_ms)`）。
- `curl_path` / `curl_extra_args`：自定义 `curl` 路径或附加参数（如 `["--noproxy", "*"]`）。默认忽略用户的 curl 配置文件，只使用可信程序和参数，避免启用跟踪文件。
- `records[]`：`name`、可选 `record_id`、`type`（`"AAAA"` 或 `"A"`，默认 `"AAAA"`）、`interface`、`ttl`（默认 `120`，`1` 为自动）、`proxied`（默认 `false`）、`exclude_temporary`（默认 `true`）、`prefer_eui64`（默认 `false`）、`comment`（省略时保留远端已有备注）。

常用命令：`interfaces`、`sync [--dry-run] [--force]`、`status [--remote [--check]]`、`watch [--log-file <path>]`（均支持 `-c|--config <path>`）。

</details>

## 配置开机自启

### macOS（LaunchAgent，无需 `sudo`）

```sh
./deploy/macos/install.sh
launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"   # 手动强制刷新
./deploy/macos/uninstall.sh                          # 卸载（保留配置）
```

### Linux（systemd）

先将配置放到 `/etc/cf-ddns/config.json`（`chmod 600`）并设置 `"state_file": "/var/lib/cf-ddns/state.json"`，再执行安装：

```sh
sudo ./deploy/linux/install.sh
sudo systemctl reload cf-ddns
sudo ./deploy/linux/uninstall.sh
```

### Windows（任务计划程序，`SYSTEM`）

使用专用安装目录。安装脚本将目录、程序、配置和使用的令牌、日志、状态文件权限限制为 SYSTEM 与 Administrators。建议将令牌和状态放在该目录内。外部文件及其父目录需要事先限制权限，安装脚本会拒绝不安全路径。修改文件路径后重新运行安装脚本。

先将配置放到 `C:\ProgramData\cf-ddns\config.json` 并使用绝对路径（勿用 `~/`），再以管理员 PowerShell 执行：

```powershell
.\deploy\windows\Install-CfDdns.ps1
.\deploy\windows\Uninstall-CfDdns.ps1
```

各平台升级只需重新 `cargo build --locked --release` 后再次执行对应安装脚本即可。

## 许可证

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
