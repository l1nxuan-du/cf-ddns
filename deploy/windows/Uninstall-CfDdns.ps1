param(
    [Parameter(Mandatory = $false)]
    [string]$InstallDir = (Join-Path $env:ProgramData "cf-ddns"),
    [Parameter(Mandatory = $false)]
    [string]$TaskName = "cf-ddns"
)

$ErrorActionPreference = "Stop"

$existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($existing) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 500
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
}

$binDest = Join-Path $InstallDir "cf-ddns.exe"
if (Test-Path $binDest) {
    Remove-Item -Force $binDest
}

Write-Host "Stopped and removed Scheduled Task '$TaskName' and binary."
Write-Host "Config and token in $InstallDir were preserved."
