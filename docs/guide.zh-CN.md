# cf-ddns 使用手册

[English](guide.md) · [构建与首次配置](../README.zh-CN.md)

在仓库根目录执行以下命令。前台运行时可用 `cf-ddns watch --config <path>` 指定配置。安装后台服务前，用 Ctrl+C 停止前台进程，避免重复运行。

## 后台服务

### macOS · LaunchAgent

以当前登录用户运行（无需 `sudo`），使用默认 CLI 配置路径。

```sh
./deploy/macos/install.sh
tail -n 20 ~/Library/Logs/cf-ddns/stderr.log
```

### Linux · systemd

以 root 创建 `/etc/cf-ddns`，复制 `config.json` 和 `token` 并设权限为 `600`，在配置顶层设置 `"state_file": "/var/lib/cf-ddns/state.json"`。

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

### Windows · 计划任务

在管理员 PowerShell 中，将 `config.json` 和 `token` 放在私有的 `%ProgramData%\cf-ddns` 目录。安装脚本会将所管理文件权限限定为 SYSTEM 和 Administrators，并以 SYSTEM 身份运行任务。

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

可使用相对路径或本地磁盘绝对路径；脚本拒绝链接和 `~/`。外部令牌或状态文件及其父目录必须预先限制权限。修改已安装服务的路径前，先运行 `Stop-ScheduledTask -TaskName cf-ddns`，修改后重跑安装脚本。

## 配置

基础配置见 [config.example.json](../config.example.json)。每份配置对应一个区域，同一域名和类型只能配置一次（双栈请分别添加 `A` 和 `AAAA`，国际化域名使用 Punycode）。

| 记录选项 | 默认值 | 作用 |
| --- | --- | --- |
| `type` | `AAAA` | IPv6 使用 `AAAA`，IPv4 使用 `A`。 |
| `ttl` | `120` | 单位为秒，`1` 表示自动。 |
| `proxied` | `false` | 设为 `true` 时启用代理并强制自动 TTL。 |
| `comment` | 省略 | 省略时保留远端已有备注。 |
| `record_id` | 省略 | 绑定指定的 Cloudflare DNS 记录 ID。 |

- **选址策略。** 自动排除临时、弃用、暂定、重复、分离和任播地址。按永久 > secured > EUI-64 > 其他排序，其次优先创建更晚和剩余 preferred lifetime 更长的地址。
- **令牌优先级。** `CF_DDNS_API_TOKEN` > `api_token` > `api_token_file`。
- **文件路径。** 相对路径以配置目录为基准。每份配置应使用独立的 `state_file`（默认 `state.json`），各路径不得重复，请保留旁边的 `.lock` 文件。
- **日志。** `watch` 默认输出到标准错误，可通过 `log_file` 或命令行 `--log-file <path>`（优先）指定文件。
- **HTTP 请求。** `curl_path` 指定程序，`curl_extra_args` 追加参数。已禁用用户 curl 配置文件（`-q`）。请使用可信程序，避免跟踪包含令牌的请求。

## 重载与排障

- **启动或重启。** 每条记录首次有可用地址时都会核对 Cloudflare，即使本地缓存命中。只有远端缺失或与配置不符时才写入。若要永久删除记录，先从配置中移除该项并重载。如果只剩最后一条，请先停用服务。
- **配置重载。** 网络事件、重试和 Unix `SIGHUP` 都会重读配置与令牌。重载失败时暂停写入。没有待重试任务且记录配置与地址未变时，重载不会检查或覆盖远端改动。运行中以进程内的同步结果为准，删除缓存文件不会触发远端核对。
  - macOS 可运行 `launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`。
  - Linux 可运行 `sudo systemctl reload cf-ddns`。
- **记录安全。** 未指定 `record_id` 时，仅在确认无匹配时创建、唯一匹配时更新，多条匹配拒写。指定 `record_id` 时，ID 失效、身份不符或查询失败都会拒写该条。
- **查询或写入失败。** 检查日志中的记录名、令牌权限和网络。查询失败时不会创建记录。运行中失败后依次等待 5、15、45、120 秒，之后每 300 秒重试。修复后查看日志确认同步结果。

## 升级与卸载

已移除 `sync`、`--force` 和 `status`。请停用旧的定时任务，改为持续运行 `watch` 并查看日志。升级后首次启动也会按配置恢复远端记录。

- **移除的配置项。** `exclude_temporary`、`prefer_eui64` 和 `debounce_ms` 会被忽略。原先允许临时地址的网卡若只剩临时地址，升级后将停止更新并保留原 DNS 值；原先使用 `prefer_eui64: true` 的记录可能改用其他地址。

升级时运行 `cargo build --locked --release` 并重跑对应平台安装脚本。卸载会移除服务和二进制文件，保留配置、凭据、状态和 DNS 记录。

| 平台 | 卸载命令 |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows（管理员 PowerShell） | `.\deploy\windows\Uninstall-CfDdns.ps1` |
