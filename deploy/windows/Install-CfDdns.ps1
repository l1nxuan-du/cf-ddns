param(
    [Parameter(Mandatory = $false)]
    [string]$BinarySource = (Join-Path $PSScriptRoot "..\..\target\release\cf-ddns.exe"),
    [Parameter(Mandatory = $false)]
    [string]$InstallDir = (Join-Path $env:ProgramData "cf-ddns"),
    [Parameter(Mandatory = $false)]
    [string]$TaskName = "cf-ddns"
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path -LiteralPath $BinarySource -PathType Leaf)) {
    throw "Binary not found: $BinarySource. Build with: cargo build --release"
}

function Resolve-ManagedPath([string]$Value, [string]$Default) {
    if ([string]::IsNullOrWhiteSpace($Value)) { $Value = $Default }
    $Value = $Value.Trim().Replace('/', '\')
    if ($Value -match '^[A-Za-z]:\\') {
        $path = $Value
    } elseif ($Value -match '^(~|\\)|:') {
        throw "Use a local drive path or a path relative to config.json."
    } else {
        $path = [IO.Path]::Combine($InstallDir, $Value)
    }
    if ($path.Substring(2).Contains(':')) { throw "Alternate data streams are unsupported." }
    return [IO.Path]::GetFullPath($path)
}

function Assert-PlainPath([string]$Path) {
    while ($Path) {
        if (Test-Path -LiteralPath $Path) {
            $item = Get-Item -Force -LiteralPath $Path
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $item.LinkType -eq 'HardLink') {
                throw "Refusing linked path: $Path"
            }
        }
        $Path = [IO.Path]::GetDirectoryName($Path)
    }
}

function Protect-ManagedPath([string]$Path, [bool]$Directory) {
    $acl = Get-Acl -LiteralPath $Path
    $flags = if ($Directory) { 'OICI' } else { '' }
    $sddl = "O:BAD:P(A;$flags;FA;;;SY)(A;$flags;FA;;;BA)"
    $acl.SetSecurityDescriptorSddlForm($sddl, [System.Security.AccessControl.AccessControlSections]'Owner,Access')
    Set-Acl -LiteralPath $Path -AclObject $acl
}

# Never reset the ACL of an external directory. Newly created state, lock and
# temporary files must inherit the same restrictions as the destination.
function Assert-PrivatePath([string]$Path, [bool]$Directory) {
    $acl = Get-Acl -LiteralPath $Path
    $sid = [System.Security.Principal.SecurityIdentifier]
    $trusted = @('S-1-5-18', 'S-1-5-32-544')
    $systemFull = $false
    foreach ($rule in $acl.GetAccessRules($true, $true, $sid)) {
        if ($rule.IdentityReference.Value -notin $trusted -or $rule.AccessControlType -ne 'Allow') {
            throw "Unexpected access rule on $Path. Use a private directory for cf-ddns."
        }
        if ($rule.IdentityReference.Value -eq 'S-1-5-18' -and
            $rule.FileSystemRights -eq 'FullControl' -and $rule.PropagationFlags -eq 'None' -and
            (!$Directory -or $rule.InheritanceFlags.HasFlag([Security.AccessControl.InheritanceFlags]::ObjectInherit))) {
            $systemFull = $true
        }
    }
    if (!$systemFull -or $acl.GetOwner($sid).Value -notin $trusted) {
        throw "Expected SYSTEM access and SYSTEM or Administrators ownership: $Path"
    }
}

$InstallDir = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
if ($InstallDir -notmatch '^[A-Za-z]:\\.' -or $InstallDir -eq $env:ProgramData) {
    throw "InstallDir must be a dedicated local directory."
}
$cfgPath = Join-Path $InstallDir 'config.json'
$binDest = Join-Path $InstallDir 'cf-ddns.exe'
$logFile = Join-Path $InstallDir 'cf-ddns.log'
Assert-PlainPath $cfgPath
if (!(Test-Path -LiteralPath $cfgPath -PathType Leaf)) {
    throw "Config not found: $cfgPath. Copy config.example.json there and edit it first."
}
try {
    $cfg = Get-Content -Raw -LiteralPath $cfgPath -Encoding UTF8 | ConvertFrom-Json -ErrorAction Stop
} catch {
    throw "Invalid JSON in $cfgPath"
}

$state = Resolve-ManagedPath $cfg.state_file 'state.json'
$files = @($cfgPath, $binDest, $logFile, $state, "$state.lock")
if (![string]::IsNullOrWhiteSpace($cfg.api_token_file)) {
    $token = Resolve-ManagedPath $cfg.api_token_file ''
    $files += $token
}
if (($files | Sort-Object -Unique).Count -ne $files.Count) {
    throw "Conflicting configuration, binary, log, token or state paths."
}
$dirs = @($InstallDir)
foreach ($file in $files) {
    Assert-PlainPath $file
    if (Test-Path -LiteralPath $file -PathType Container) { throw "Expected file: $file" }
    $parent = [IO.Path]::GetDirectoryName($file)
    if ($file.StartsWith("$InstallDir\", [StringComparison]::OrdinalIgnoreCase)) {
        while ($parent -ne $InstallDir) {
            $dirs += $parent
            $parent = [IO.Path]::GetDirectoryName($parent)
        }
    } else {
        Assert-PrivatePath $parent $true
        if (Test-Path -LiteralPath $file) { Assert-PrivatePath $file $false }
    }
}

foreach ($dir in ($dirs | Sort-Object -Unique)) {
    if (!(Test-Path -LiteralPath $dir)) { [void][IO.Directory]::CreateDirectory($dir) }
    Protect-ManagedPath $dir $true
    Assert-PrivatePath $dir $true
}
foreach ($file in $files) {
    if ($file.StartsWith("$InstallDir\", [StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $file)) {
        Protect-ManagedPath $file $false
        Assert-PrivatePath $file $false
    }
}

$existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($existing) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 500
}

Copy-Item -Force -LiteralPath $BinarySource -Destination $binDest
Protect-ManagedPath $binDest $false
Assert-PrivatePath $binDest $false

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
