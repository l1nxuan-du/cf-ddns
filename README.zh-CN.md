# cf-ddns

[English](README.md)

`cf-ddns` 在网卡 IP 地址变化时自动更新 Cloudflare DNS 记录。它直接监听 macOS、Linux 和 Windows 的网络事件，无需定时轮询，也不占用监听端口。

公网 IPv6 地址使用 `AAAA` 记录，公网 IPv4 地址使用 `A` 记录。地址必须直接分配给本机网卡。如果主机位于 IPv4 NAT 后面，`cf-ddns` 无法获取路由器的公网 IPv4 地址。

## 首次同步

### 1. 构建并查找网卡

安装稳定版 Rust，并确保运行时能调用系统的 `curl`。在仓库根目录执行以下命令。使用 PowerShell 时，请将可执行文件路径换成 `.\target\release\cf-ddns.exe`。

```sh
cargo build --locked --release
./target/release/cf-ddns interfaces
```

在 `GLOBAL` 为 `yes` 的行中找到要发布的地址，记下对应的网卡名。默认情况下，`cf-ddns` 会跳过操作系统标记为临时的地址。

### 2. 配置一条 DNS 记录

[创建 Cloudflare API 令牌](https://developers.cloudflare.com/fundamentals/api/get-started/create-token/)，将授权范围限定到目标区域，并授予 **区域 → DNS → 编辑** 权限。下方示例通过 `zone` 查询区域 ID，还需授予 **区域 → 区域 → 读取** 权限。如果直接用 `zone_id` 替代 `zone`，就可以跳过这一步查询。

创建配置目录，将令牌单独保存为纯文本文件 `token`，与 `config.json` 放在同一目录。请限制这两个文件的访问权限。

| 平台 | 命令行默认配置路径 |
| --- | --- |
| macOS 和 Linux | `~/.config/cf-ddns/config.json` |
| Windows | `%APPDATA%\cf-ddns\config.json` |

在 Unix 上，将目录权限设为 `700`，两个文件的权限设为 `600`。如需使用其他配置文件，在 `sync`、`status` 或 `watch` 命令后加上 `--config <path>`。

将以下内容保存为 `config.json`，并替换区域名、完整域名和网卡名。要同步 IPv4 地址，请将 `type` 改为 `A`。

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

### 3. 预演、写入并核验

先将选中的地址与本地缓存比对，再查询 Cloudflare 上的现有记录。以下两条命令都不会修改 DNS。

```sh
./target/release/cf-ddns sync --dry-run
./target/release/cf-ddns status --remote
```

对于尚未创建的记录，显示 `[REMOTE MISSING]` 属于正常情况。**示例配置会将 TTL 设为 120 秒并关闭代理，直接公开源站 IP**，即使原记录已启用 Cloudflare 代理也一样。要启用或保留代理，请在该条记录中设置 `"proxied": true`。

确认设置无误后，写入 DNS 记录并通过 Cloudflare API 核验结果。

```sh
./target/release/cf-ddns sync
./target/release/cf-ddns status --remote --check
```

每条记录都应显示 `[REMOTE SYNCED]`。如果看到 `[NO ELIGIBLE IP]` 或 `SKIP`，请运行 `interfaces`，检查网卡名、地址类型和地址标记。跳过的记录会保留原有 DNS 值。

## 持续同步

可以在前台运行 `./target/release/cf-ddns watch`，也可以按以下步骤安装后台服务。`watch` 启动时同步一次，随后等待网络事件。

### macOS · LaunchAgent

以当前登录用户的身份运行，无需 `sudo`。LaunchAgent 使用与命令行相同的默认配置路径。

```sh
./deploy/macos/install.sh
tail -n 20 ~/Library/Logs/cf-ddns/stderr.log
```

### Linux · systemd

以 root 身份创建 `/etc/cf-ddns` 目录，将 `config.json` 和 `token` 复制到该目录，并将两个文件的权限设为 `600`。在 `/etc/cf-ddns/config.json` 顶层设置 `"state_file": "/var/lib/cf-ddns/state.json"`。

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

### Windows · 计划任务

以管理员身份打开 PowerShell。将 `config.json` 和 `token` 放在专用的 `%ProgramData%\cf-ddns` 目录中，并限制目录的访问权限。安装脚本会将所管理文件的访问权限限定为 SYSTEM 和 Administrators，并以 SYSTEM 身份启动计划任务。

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

可使用相对路径或本地磁盘上的绝对路径。安装脚本不接受链接或以 `~/` 开头的路径。如果令牌文件或状态文件位于安装目录之外，请事先限制这些文件及其父目录的访问权限。

**修改已安装服务的文件路径前**，先在管理员 PowerShell 中运行 `Stop-ScheduledTask -TaskName cf-ddns`。修改配置中的路径后，重新运行安装脚本，脚本会先检查权限，再启动任务。

## 状态检查与故障恢复

检查 Linux 或 Windows 后台服务时，请以 root 或管理员身份运行命令，并用 `--config` 指定服务实际使用的配置文件。

| 命令 | 行为 |
| --- | --- |
| `status` | 仅比对本地缓存。`[LOCAL MATCH; UNVERIFIED]` 表示本地匹配，尚未查询 Cloudflare。 |
| `status --remote` | 只读查询 Cloudflare，可用于检查远端记录是否被手动修改。 |
| `status --remote --check` | 全部匹配时返回 `0`。记录不一致、记录缺失或本机没有可用地址时返回 `3`。运行错误（`1`）和参数错误（`2`）优先。 |
| `sync --force` | 对有可用地址的记录跳过缓存判断，即使远端已匹配也会强制写入。 |

普通同步会跳过与本地缓存匹配的记录。写入前，`cf-ddns` 会按完整域名和记录类型查询 Cloudflare。没有匹配项时创建记录，只有一条匹配时更新该记录。若匹配多条，需用 `record_id` 指定要管理的那一条。指定的 ID 不存在，或记录名称、类型不符时，程序会报错，不会创建替代记录。

每当收到网络事件、执行重试或强制刷新时，`watch` 都会重新读取配置、令牌和状态。重新加载失败时，程序会暂停写入。同步失败后，程序依次等待 5、15、45 和 120 秒再重试，之后每 300 秒重试一次，直到恢复。

在 Unix 上，发送 `SIGHUP` 可立即重新加载配置并强制写入。

- macOS 上运行 `launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`。
- Linux 上运行 `sudo systemctl reload cf-ddns`。

## 配置参考

更多选项见 [config.example.json](config.example.json)。每份配置对应一个 Cloudflare 区域，同一域名和记录类型的组合只能配置一次。要同时同步 IPv4 和 IPv6，请为同一域名分别添加 `A` 和 `AAAA` 记录。国际化域名请使用 Punycode。

| 记录选项 | 默认值 | 作用 |
| --- | --- | --- |
| `type` | `AAAA` | 默认使用 IPv6，设为 `A` 时使用 IPv4。 |
| `ttl` | `120` | 单位为秒，设为 `1` 表示自动。 |
| `proxied` | `false` | 设为 `true` 时启用 Cloudflare 代理，TTL 强制设为自动。 |
| `comment` | 省略 | 省略时保留远端已有备注。 |
| `exclude_temporary` | `true` | 跳过临时地址。 |
| `prefer_eui64` | `false` | 设为 `true` 时，优先选择 EUI-64 地址，其次是标记为 `secured` 的地址。永久地址始终优先。 |

- **令牌**优先从环境变量 `CF_DDNS_API_TOKEN` 读取，其次是 `api_token`，最后是 `api_token_file`。如果从模板复制配置并打算使用令牌文件，请先删除模板中的 `api_token` 占位字段。
- **文件路径**可以是绝对路径。JSON 中的令牌、状态和日志文件若使用相对路径，则以配置文件所在目录为基准。每份配置应使用独立的 `state_file`，默认为 `state.json`。各文件路径不能重复。请保留状态文件旁的 `.lock` 文件。其他进程持有锁时，`sync` 会报错，`watch` 会稍后重试。
- **日志**默认由 `watch` 写入标准错误输出，可用 `log_file` 指定日志文件。命令行选项 `--log-file <path>` 优先。
- **网络事件**会在短时间内合并处理。`debounce_ms` 控制等待时间，默认为 `2000` 毫秒。
- **HTTP 请求**使用 `curl_path` 指定的程序，可通过 `curl_extra_args` 传入额外参数。`cf-ddns` 不加载用户的 curl 配置文件。请使用可信的可执行文件，避免跟踪包含令牌的请求。

## 升级与卸载

升级时，运行 `cargo build --locked --release` 重新构建，再运行对应平台的安装脚本。

卸载脚本会移除后台服务和可执行文件，保留配置、令牌、状态和 DNS 记录。

| 平台 | 卸载命令 |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows（管理员 PowerShell） | `.\deploy\windows\Uninstall-CfDdns.ps1` |

## 许可证

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) · Copyright © 2026 linxuan-du
