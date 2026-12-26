# cf-ddns

[English](README.md)

`cf-ddns` 在网卡 IP 地址变化时自动更新 Cloudflare DNS 记录。它监听 macOS、Linux 和 Windows 的网络事件，无需轮询，也不占用监听端口。

公网 IPv6 使用 `AAAA` 记录，公网 IPv4 使用 `A` 记录。地址必须直接分配给本机网卡；位于 IPv4 NAT 后面时，无法获取路由器公网地址。

## 首次同步

### 1. 构建并选择网卡

安装稳定版 Rust，并确保运行时可调用系统 `curl`。在仓库根目录执行以下命令（Windows PowerShell 请使用 `.\target\release\cf-ddns.exe`）。

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

在 `GLOBAL` 为 `yes` 的行中找到目标地址，记下网卡名。程序会自动跳过临时地址。

### 2. 最小配置

[创建 Cloudflare API 令牌](https://developers.cloudflare.com/fundamentals/api/get-started/create-token/)，限定到目标区域并授予 **区域 → DNS → 编辑**（使用 `zone` 而非 `zone_id` 时还需授予 **区域 → 区域 → 读取**）。将令牌保存为纯文本文件 `token`，与 `config.json` 放在同一目录并限制权限。

| 平台 | 命令行默认配置路径 |
| --- | --- |
| macOS 和 Linux | `~/.config/cf-ddns/config.json` |
| Windows | `%APPDATA%\cf-ddns\config.json` |

在 Unix 上将目录权限设为 `700`，两个文件设为 `600`。如需指定其他配置，在 `sync`、`status` 或 `watch` 后加上 `--config <path>`。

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

同步 IPv4 时将 `type` 改为 `A`。

### 3. 同步与核验

> **写入前注意：** 最小配置默认使用 `ttl: 120` 和 `proxied: false`。关闭代理可能会公开源站 IP，即使原记录已启用 Cloudflare 代理也一样；要保留或启用代理，请在该条记录中设置 `"proxied": true`。手动 `sync` 即使命中缓存也会核对 Cloudflare，并在有差异时写入，可能覆盖远端人工修改或重建有意删除的记录。

```sh
./target/release/cf-ddns sync
./target/release/cf-ddns status
```

每条记录应显示 `[REMOTE SYNCED]`。`status` 为只读操作，会联网查询 Cloudflare 并需要凭据，一次列出本机选址、本地缓存和远端当前值（远端查询失败时会保留本地信息并标明远端 `<unknown>`）。若看到 `[NO ELIGIBLE IP]` 或 `SKIP`，请用 `interfaces` 检查网卡、地址类型和标记；跳过的记录会保留原有 DNS 值。

## 命令与退出码

| 命令 | 行为 |
| --- | --- |
| `sync` | 对有可用地址的记录逐条核对远端（即使缓存命中），仅在有差异时写入。无可用地址时跳过。 |
| `status` | 只读查询并列出本机选址、缓存和 Cloudflare 当前值。全部一致返回 `0`；不一致、缺失或无可用地址返回 `3`；运行/远端错误返回 `1`；参数错误返回 `2`。 |
| `watch` | 事件驱动后台服务，可用缓存跳过重复检查，失败后自动重试。 |
| `interfaces` | 列出网卡地址和标记。 |

## 按需展开

<details>
<summary>平台安装（后台服务）</summary>

可在前台运行 `./target/release/cf-ddns watch`，也可安装以下系统服务。`watch` 启动时同步一次，随后等待网络事件。

#### macOS · LaunchAgent

以当前登录用户运行（无需 `sudo`），使用默认 CLI 配置路径。

```sh
./deploy/macos/install.sh
tail -n 20 ~/Library/Logs/cf-ddns/stderr.log
```

#### Linux · systemd

以 root 创建 `/etc/cf-ddns`，复制 `config.json` 和 `token` 并设权限为 `600`，在配置顶层设置 `"state_file": "/var/lib/cf-ddns/state.json"`。

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

#### Windows · 计划任务

在管理员 PowerShell 中，将 `config.json` 和 `token` 放在私有的 `%ProgramData%\cf-ddns` 目录。安装脚本会将所管理文件权限限定为 SYSTEM 和 Administrators，并以 SYSTEM 身份运行任务。

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

可使用相对路径或本地磁盘绝对路径；脚本拒绝链接和 `~/`。外部令牌或状态文件及其父目录必须预先限制权限。修改已安装服务的路径前，先运行 `Stop-ScheduledTask -TaskName cf-ddns`，修改后重跑安装脚本。

</details>

<details>
<summary>状态检查、安全边界与故障恢复</summary>

检查 Linux 或 Windows 后台服务时，请以 root 或管理员身份运行，并用 `--config` 指定服务配置。

- **记录安全。** 未指定 `record_id` 时，仅在确认无匹配时创建、唯一匹配时更新，多条匹配拒写。指定 `record_id` 时，ID 失效、身份不符或查询失败都会拒写该条。
- **强制重写。** `sync --force` 会在远端已匹配时仍强制写入。日常同步无需 `--force`。
- **重载与重试。** `watch` 在网络事件、重试或强制刷新时重读配置、令牌和状态，重载失败则暂停写入。失败后按 `5`、`15`、`45`、`120` 秒退避，之后每 `300` 秒重试一次。
- **Unix 手动重载。** 发送 `SIGHUP` 可立即重载并强制写入：
  - macOS：`launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`
  - Linux：`sudo systemctl reload cf-ddns`

</details>

<details>
<summary>低频配置参考</summary>

完整示例见 [config.example.json](config.example.json)。每份配置对应一个区域，同一域名和类型只能配置一次（双栈请分别添加 `A` 和 `AAAA`，国际化域名使用 Punycode）。

| 记录选项 | 默认值 | 作用 |
| --- | --- | --- |
| `type` | `AAAA` | IPv6 使用 `AAAA`，IPv4 使用 `A`。 |
| `ttl` | `120` | 单位为秒，`1` 表示自动。 |
| `proxied` | `false` | 设为 `true` 时启用代理并强制自动 TTL。 |
| `comment` | 省略 | 省略时保留远端已有备注。 |
| `record_id` | 省略 | 绑定指定的 Cloudflare DNS 记录 ID。 |

- **选址策略。** 自动排除临时、弃用、暂定、重复、分离和任播地址。按永久 > secured > EUI-64 > 其他排序，其次优先创建更晚和剩余 preferred lifetime 更长的地址。
- **防抖时间。** 内部固定默认值为 `2000` 毫秒。
- **令牌优先级。** `CF_DDNS_API_TOKEN` > `api_token` > `api_token_file`。使用令牌文件时请删除模板中的 `api_token` 占位字段。
- **文件路径。** 相对路径以配置目录为基准。每份配置应使用独立的 `state_file`（默认 `state.json`），各路径不得重复，请保留旁边的 `.lock` 文件。
- **日志。** `watch` 默认输出到标准错误，可通过 `log_file` 或命令行 `--log-file <path>`（优先）指定文件。
- **HTTP 请求。** `curl_path` 指定程序，`curl_extra_args` 追加参数；已禁用用户 curl 配置文件（`-q`）。请使用可信程序，避免跟踪包含令牌的请求。

</details>

<details>
<summary>升级说明与卸载</summary>

升级前请核对以下变更：

- **移除的选项。** `sync --dry-run`、`status --remote` 和 `status --check` 已移除，旧调用会在写入前报参数错误（退出码 `2`）。请同步更新旧脚本。
- **移除的配置项。** `exclude_temporary`、`prefer_eui64` 和 `debounce_ms` 已从配置结构移除（加载旧文件时未知字段会被忽略，`debounce_ms` 固定为 `2000` 毫秒）。原先允许临时地址的网卡若只剩临时地址，升级后将停止更新并保留原 DNS 值；原先使用 `prefer_eui64: true` 的记录可能改用其他地址。
- **行为变更。** `status` 现在会联网并需要 API 凭据；手动 `sync` 即使命中缓存也会核对远端，可能覆盖远端人工修改或重建有意删除的记录。

升级时运行 `cargo build --locked --release` 并重跑对应平台安装脚本。卸载会移除服务和二进制文件，保留配置、凭据、状态和 DNS 记录。

| 平台 | 卸载命令 |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows（管理员 PowerShell） | `.\deploy\windows\Uninstall-CfDdns.ps1` |

</details>

## 许可证

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
