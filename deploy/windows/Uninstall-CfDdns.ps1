param(
    [Parameter(Mandatory = $false)]
    [string]$InstallDir = (Join-Path $env:ProgramData "cf-ddns"),
    [Parameter(Mandatory = $false)]
    [string]$TaskName = "cf-ddns"
)

$ErrorActionPreference = "Stop"

# Select the root task registered by Install-CfDdns. A failed query must abort.
$existing = Get-ScheduledTask | Where-Object { $_.TaskPath -eq '\' -and $_.TaskName -eq $TaskName }
if ($existing) {
    Stop-ScheduledTask -InputObject $existing
    $task = Get-ScheduledTask -TaskPath '\' -TaskName $TaskName
    if ($task.State -notin 'Ready', 'Disabled') {
        throw "Cannot confirm task '$TaskName' stopped. Keeping the task and binary."
    }
    Unregister-ScheduledTask -InputObject $task -Confirm:$false
}

$binDest = Join-Path $InstallDir "cf-ddns.exe"
if (Test-Path -LiteralPath $binDest) {
    Remove-Item -Force -LiteralPath $binDest
}

Write-Host "Removed Scheduled Task '$TaskName' and binary."
Write-Host "Config, credentials, lock files and any legacy cache were preserved."
