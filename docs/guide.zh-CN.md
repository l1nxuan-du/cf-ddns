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

以 root 创建权限为 `700` 的 `/etc/cf-ddns`，将 `config.json` 和 `token` 复制到该目录并设权限为 `600`。

```sh
sudo ./deploy/linux/install.sh
sudo journalctl -u cf-ddns -n 20 --no-pager
```

### Windows · 计划任务

在管理员 PowerShell 中，将 `config.json` 和 `token` 放在私有的 `%ProgramData%\cf-ddns` 目录。安装脚本会将所管理文件权限限定为 SYSTEM 和 Administrators，并以 SYSTEM 身份运行任务。

```powershell
.\deploy\windows\Install-CfDdns.ps1
Get-ScheduledTaskInfo -TaskName cf-ddns | Select-Object LastRunTime,LastTaskResult
Get-Content "$env:ProgramData\cf-ddns\cf-ddns.log" -Tail 20
```

计划任务异步启动，请对照本次启动时间查看日志。配置文件或路径校验失败时，错误只输出到标准错误。若任务退出且没有新日志，请先停止任务，在管理员 PowerShell 中以前台方式运行 `& "$env:ProgramData\cf-ddns\cf-ddns.exe" watch --config "$env:ProgramData\cf-ddns\config.json" --log-file "$env:ProgramData\cf-ddns\cf-ddns.log"` 查看诊断。配置有效时这会实际同步 DNS。

令牌文件可使用相对路径或本地磁盘绝对路径，安装脚本拒绝链接和 `~/`。外部令牌文件及其父目录必须预先限制权限。修改已安装服务的路径前，先运行 `Stop-ScheduledTask -TaskName cf-ddns`，修改后重跑安装脚本。

## 配置

基础配置见 [config.example.json](../config.example.json)。每份配置对应一个区域。同一域名和类型只能配置一次，双栈请分别添加 `A` 和 `AAAA`，国际化域名使用 Punycode。未知字段或字段层级错误会导致配置被拒绝，兼容的旧字段见下方升级说明。

| 记录选项 | 默认值 | 作用 |
| --- | --- | --- |
| `type` | `AAAA` | IPv6 使用 `AAAA`，IPv4 使用 `A`。 |
| `ttl` | `120` | 单位为秒，`1` 表示自动。 |
| `proxied` | `false` | 设为 `true` 时启用代理并强制自动 TTL。 |
| `comment` | 省略 | 省略时保留远端已有备注。 |
| `record_id` | 省略 | 绑定指定的 Cloudflare DNS 记录 ID。 |

- **选址策略。** 自动排除临时、弃用、暂定、重复、分离和任播地址。按永久 > secured > EUI-64 > 其他排序，其次优先创建更晚和剩余 preferred lifetime 更长的地址。
- **令牌优先级。** `CF_DDNS_API_TOKEN` > `api_token` > `api_token_file`。
- **文件和锁。** 配置内的令牌文件和日志文件相对路径以配置目录为基准。每个解析后的配置路径只允许运行一个 `watch`。不要通过同一文件的不同硬链接启动多个实例。请确保配置目录可写，运行期间保留同目录的 `<配置文件名>.lock`（默认 `config.json.lock`）。通过符号链接启动时，锁位于真实配置文件旁。更换链接目标需重启。配置、锁、令牌和日志路径不得重复。
- **日志。** 默认输出到标准错误，可设置 `log_file`。命令行 `--log-file <path>` 优先，相对路径以启动目录为基准。配置和路径校验通过后，读取令牌失败也会写入日志。
- **HTTP 请求。** `curl_path` 指定可信程序。带目录的相对路径（如 `./bin/curl`）以配置目录为基准，单独的程序名使用系统搜索规则。`curl_extra_args` 追加参数。已禁用用户 curl 配置文件（`-q`）。请避免跟踪包含令牌的请求。

## 重载与排障

- **启动或重启。** 每条记录首次有可用地址时都会核对 Cloudflare，只有远端缺失或与配置不符时才写入。若要永久删除记录，先从配置中移除该项并确认重载成功，再删除远端记录。如果只剩最后一条，请先停用服务。
- **配置重载。** 网络事件、重试和 Unix `SIGHUP` 都会重读配置与令牌，重载失败时暂停写入。区域、记录的有效配置与地址未变且没有待重试任务时，不会检查或覆盖远端改动。收到停止或重载请求后，程序等待正在执行的请求结束，放弃本轮尚未发出的写入。发送 `SIGHUP` 后，请在日志中确认 `configuration reloaded`，同步结果另看各记录日志。
  - macOS 可运行 `launchctl kill SIGHUP "gui/$(id -u)/local.cf-ddns"`。
  - Linux 可运行 `sudo systemctl reload cf-ddns`。
- **记录安全。** 未指定 `record_id` 时，仅在确认无匹配时创建、唯一匹配时更新，多条匹配拒写。指定 `record_id` 时，ID 失效、身份不符或查询失败都会拒写该条。
- **查询或写入失败。** 检查日志中的记录名、令牌权限和网络。查询失败时不会创建记录。同一记录的相同请求失败后依次等待 5、15、45、120 秒，之后每 300 秒重试。重载和网络事件不会提前重试同一请求。若 Cloudflare 返回更长的 `Retry-After` 秒数，按其要求等待。HTTP 429 带等待时间时暂停本进程的 API 请求。

## 升级与卸载

已移除 `sync`、`--force` 和 `status`。请停用旧的定时任务，改为持续运行 `watch` 并查看日志。升级后首次启动也会按配置恢复远端记录。

- **升级旧配置。** 已取消磁盘缓存。旧 `state_file` 会被忽略，已有快照和旧锁文件不会被读写或清理。新锁位于配置旁，升级前请停止旧进程。若曾在启动目录放置自定义 curl，请检查相对路径。
- **移除的选址选项。** 兼容顶层 `debounce_ms` 和记录内的 `exclude_temporary`、`prefer_eui64`，这些字段不再生效。仅有临时地址或非公网特殊用途地址时会保留现有 DNS 值。曾使用 `prefer_eui64: true` 的记录可能改用其他地址。

升级时运行 `cargo build --locked --release` 并重跑对应平台安装脚本。卸载会移除服务和二进制文件，保留配置、凭据、锁文件和 DNS 记录。若无法确认服务已停用，先处理报错再重试卸载。

| 平台 | 卸载命令 |
| --- | --- |
| macOS | `./deploy/macos/uninstall.sh` |
| Linux | `sudo ./deploy/linux/uninstall.sh` |
| Windows（管理员 PowerShell） | `.\deploy\windows\Uninstall-CfDdns.ps1` |
