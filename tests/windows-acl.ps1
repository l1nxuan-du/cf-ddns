# Run in an elevated Windows CI sandbox. No real task is registered or started.
$ErrorActionPreference = 'Stop'
function Get-ScheduledTask {}
function New-ScheduledTaskAction {}
function New-ScheduledTaskTrigger {}
function New-ScheduledTaskPrincipal {}
function New-ScheduledTaskSettingsSet {}
function Register-ScheduledTask {}
function Start-ScheduledTask { $global:CfDdnsTestStarts++ }

$global:CfDdnsTestStarts = 0
$root = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$install = Join-Path $root 'test install'
$data = Join-Path $install 'private'
$src = Join-Path $root 'source.exe'
$config = Join-Path $install 'config.json'
$installer = Join-Path $PSScriptRoot '..\deploy\windows\Install-CfDdns.ps1'
try {
    [void][IO.Directory]::CreateDirectory($data)
    [IO.File]::WriteAllText($src, 'stub')
    $paths = @('cf-ddns.exe','cf-ddns.log','private\api.token','config.json.lock') |
        ForEach-Object { Join-Path $install $_ }
    foreach ($path in $paths) { [IO.File]::WriteAllText($path, 'stub') }
    [IO.File]::WriteAllText($config, '{"state_file":"../unused-state.json","api_token_file":"private/api.token"}')
    $managed = @($install, $data, $config) + $paths
    foreach ($path in $managed) {
        icacls $path /grant '*S-1-1-0:R' | Out-Null
        if ($LASTEXITCODE) { throw "Unable to prepare fixture" }
    }
    1..2 | ForEach-Object { & $installer -InstallDir $install -BinarySource $src }
    if ($global:CfDdnsTestStarts -ne 2) { throw 'Expected both installs to complete' }
    foreach ($unused in 'unused-state.json','unused-state.json.lock') {
        if (Test-Path -LiteralPath (Join-Path $root $unused)) { throw 'Legacy state path was touched' }
    }
    $fresh = Join-Path $data 'new-token.tmp'
    [IO.File]::WriteAllText($fresh, 'stub')
    foreach ($path in ($managed + $fresh)) {
        $acl = Get-Acl -LiteralPath $path
        $rules = $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
        $ids = ($rules | ForEach-Object { $_.IdentityReference.Value } | Sort-Object -Unique) -join ','
        if ($ids -ne 'S-1-5-18,S-1-5-32-544') { throw "Unexpected ACL $ids on $path" }
    }
    [IO.File]::WriteAllText($config, '{"api_token_file":"../unprotected.token"}')
    $denied = $false
    try { & $installer -InstallDir $install -BinarySource $src } catch { $denied = $true }
    if (!$denied -or $global:CfDdnsTestStarts -ne 2) { throw 'Unsafe external token accepted' }
} finally {
    Remove-Item -LiteralPath $root -Force -Recurse
    Remove-Variable CfDdnsTestStarts -Scope Global
}
