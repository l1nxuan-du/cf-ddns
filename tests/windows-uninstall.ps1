# Use a stub scheduler and a temporary directory. No tasks are registered.
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$binary = Join-Path $root 'cf-ddns.exe'
$uninstaller = Join-Path $PSScriptRoot '..\deploy\windows\Uninstall-CfDdns.ps1'

function Get-ScheduledTask {
    param($TaskName, $TaskPath)
    if ($scenario -eq 'query_error') { throw 'Failed to query scheduler' }
    if (!$TaskPath) { [pscustomobject]@{ TaskName='cf-ddns'; TaskPath='\other\'; State='Running' } }
    if ($scenario -ne 'missing') { $fixture.task }
}
function Stop-ScheduledTask {
    param($InputObject)
    $fixture.stops++
    if ($scenario -eq 'stop_error') { throw 'Failed to stop task' }
    if ($scenario -ne 'still_active') { $InputObject.State = 'Ready' }
}
function Unregister-ScheduledTask {
    param($InputObject, [switch]$Confirm)
    $fixture.removals++
}

try {
    [void][IO.Directory]::CreateDirectory($root)
    foreach ($scenario in 'success', 'missing', 'stop_error', 'query_error', 'still_active') {
        $fixture = @{
            stops = 0
            removals = 0
            task = [pscustomobject]@{ TaskName='cf-ddns'; TaskPath='\'; State='Running' }
        }
        [IO.File]::WriteAllText($binary, 'stub')
        $failed = $false
        try { & $uninstaller -InstallDir $root } catch { $failed = $true }
        $expectedFailure = $scenario -notin 'success', 'missing'
        if ($failed -ne $expectedFailure -or (Test-Path -LiteralPath $binary) -ne $expectedFailure -or
            $fixture.removals -ne [int]($scenario -eq 'success') -or
            $fixture.stops -ne [int]($scenario -notin 'query_error', 'missing')) {
            throw "Unexpected uninstall outcome for $scenario"
        }
    }
} finally {
    Remove-Item -LiteralPath $root -Force -Recurse
}
