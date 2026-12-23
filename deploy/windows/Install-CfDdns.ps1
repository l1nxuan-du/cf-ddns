param(
    [Parameter(Mandatory = $false)]
    [string]$BinarySource = (Join-Path $PSScriptRoot "..\..\target\release\cf-ddns.exe"),
    [Parameter(Mandatory = $false)]
    [string]$InstallDir = (Join-Path $env:ProgramData "cf-ddns"),
    [Parameter(Mandatory = $false)]
    [string]$TaskName = "cf-ddns"
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $BinarySource)) {
    throw "Binary not found: $BinarySource. Build with: cargo build --release"
}

$cfgPath = Join-Path $InstallDir "config.json"
if (-not (Test-Path $cfgPath)) {
    throw "Config not found: $cfgPath. Copy config.example.json there and edit it first (set state_file, and api_token_file if used, to absolute paths under $InstallDir)."
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

# Restrict directory ACL to SYSTEM (S-1-5-18) and Administrators (S-1-5-32-544), language-independent.
icacls $InstallDir /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "icacls directory setup failed with exit code $LASTEXITCODE"
}

# Reset explicit ACEs on sensitive files (e.g. if config.json was moved from a user folder on the same volume).
foreach ($f in @($cfgPath, (Join-Path $InstallDir "state.json"), (Join-Path $InstallDir "cf-ddns.log"))) {
    if (Test-Path $f) {
        icacls $f /reset | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "icacls /reset failed on $f with exit code $LASTEXITCODE"
        }
    }
}

$binDest = Join-Path $InstallDir "cf-ddns.exe"
$logFile = Join-Path $InstallDir "cf-ddns.log"

$existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($existing) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 500
}

Copy-Item -Force -Path $BinarySource -Destination $binDest

$action = New-ScheduledTaskAction `
    -Execute $binDest `
    -Argument "watch --config `"$cfgPath`" --log-file `"$logFile`"" `
    -WorkingDirectory $InstallDir

$trigger = New-ScheduledTaskTrigger -AtStartup
$principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 1) `
    -StartWhenAvailable

Register-ScheduledTask `
    -TaskName $TaskName `
    -Action $action `
    -Trigger $trigger `
    -Principal $principal `
    -Settings $settings `
    -Force | Out-Null

Start-ScheduledTask -TaskName $TaskName
Write-Host "Installed and started Scheduled Task '$TaskName'"
Write-Host "  binary: $binDest"
Write-Host "  config: $cfgPath"
Write-Host "  log:    $logFile"
