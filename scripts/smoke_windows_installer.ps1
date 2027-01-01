param([Parameter(Mandatory = $true)][string]$OutDir)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$Setup = @(Get-ChildItem "$OutDir/*-setup.exe")
if ($Setup.Count -ne 1) { throw 'Expected exactly one Windows installer' }
$Destination = Join-Path $env:RUNNER_TEMP 'NeuroWatch install test'
$InstallLog = Join-Path $env:RUNNER_TEMP 'neurowatch-install.log'
$Process = Start-Process $Setup[0].FullName -Wait -PassThru -ArgumentList @(
    '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-',
    "/DIR=`"$Destination`"", "/LOG=`"$InstallLog`""
)
if ($Process.ExitCode -ne 0) { Get-Content $InstallLog; throw "Installer failed: $($Process.ExitCode)" }
if (-not (Test-Path (Join-Path $Destination 'THIRD_PARTY_NOTICES.md'))) { throw 'Installer omitted third-party notices' }
# The wizard of a new install ticks "record from boot"; a silent one does not.
if ((Get-Content $InstallLog -Raw) -match 'records from boot') { throw 'A silent install turned on recording from boot' }

# An update says so and removes what the old version left behind (here the
# same installer again over the installation it made).
$StaleMeta = Join-Path $Destination 'app\neurowatch-ui\_internal\neurowatch-0.0.1.dist-info'
$StalePlugin = Join-Path $Destination 'gstreamer\lib\gstreamer-1.0\gstneurowatchold.dll'
New-Item -ItemType Directory -Force -Path $StaleMeta | Out-Null
Set-Content -Path (Join-Path $StaleMeta 'METADATA') -Value "Name: neurowatch`nVersion: 0.0.1" -Encoding ascii
Set-Content -Path $StalePlugin -Value '' -Encoding ascii
$UpdateLog = Join-Path $env:RUNNER_TEMP 'neurowatch-update.log'
# The update also ticks "record from boot": NeuroWatch registers its startup
# task (an administrator's permission; Actions runners run elevated).
$BootTask = 'NeuroWatch Recorder'
$Process = Start-Process $Setup[0].FullName -Wait -PassThru -ArgumentList @(
    '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', '/TASKS="bootrecord"',
    "/DIR=`"$Destination`"", "/LOG=`"$UpdateLog`""
)
if ($Process.ExitCode -ne 0) { Get-Content $UpdateLog; throw "Update failed: $($Process.ExitCode)" }
if ((Test-Path $StaleMeta) -or (Test-Path $StalePlugin)) { Get-Content $UpdateLog; throw 'The update left old files behind' }
$Updated = Get-Content $UpdateLog -Raw
if ($Updated -match 'Not only NeuroWatch in ') { throw 'The installer mistook its own bundle files for unrelated content' }
if ($Updated -notmatch 'Updating NeuroWatch .+ to ') { throw 'The update did not notice the installed version' }
if ($Updated -notmatch 'Removed [1-9][0-9]* file\(s\) left over') { throw 'The update did not report the removed files' }
if (-not (Test-Path (Join-Path $Destination 'bin/nw-backend.exe'))) { throw 'The update removed the backend' }
if (-not (Test-Path (Join-Path $Destination 'THIRD_PARTY_NOTICES.md'))) { throw 'The update removed third-party notices' }
if ($Updated -notmatch 'NeuroWatch records from boot') { Get-Content $UpdateLog; throw 'The installer did not register the startup task' }
$TaskText = (& schtasks.exe /Query /TN $BootTask /XML | Out-String)
if ($LASTEXITCODE -ne 0) { throw 'The startup task is not registered' }
[xml]$TaskXml = $TaskText
# The task XML leaves out an optional element that holds its default value
# (RunLevel when it is LeastPrivilege), and strict mode throws on reading a
# missing property: read optional elements through this, with their default.
function Get-TaskValue($Node, [string]$Name, [string]$Default) {
    if ($null -ne $Node -and $null -ne $Node.PSObject.Properties[$Name]) { return [string]$Node.$Name }
    return $Default
}
$Me = [System.Security.Principal.WindowsIdentity]::GetCurrent()
$Principal = $TaskXml.Task.Principals.Principal
$TaskUser = Get-TaskValue $Principal 'UserId' '(no user)'
$TaskLogon = Get-TaskValue $Principal 'LogonType' '(no logon type)'
$TaskRunLevel = Get-TaskValue $Principal 'RunLevel' 'LeastPrivilege'
# Registered with the SID; Windows may show the account's name instead.
$MeNames = @($Me.User.Value, $Me.Name, $env:USERNAME)
if ($MeNames -notcontains $TaskUser -or $TaskLogon -ne 'S4U' -or $TaskRunLevel -ne 'LeastPrivilege') {
    throw "The startup task runs as $TaskUser $TaskLogon $TaskRunLevel"
}
# Left out, the limit is the default of 72 hours.
$TaskTimeLimit = Get-TaskValue $TaskXml.Task.Settings 'ExecutionTimeLimit' 'PT72H'
if ($TaskTimeLimit -ne 'PT0S') { throw "The startup task would be stopped after a time limit ($TaskTimeLimit)" }
if ($null -eq $TaskXml.Task.Actions.PSObject.Properties['Exec']) { throw 'The startup task does not run a program' }
$Action = $TaskXml.Task.Actions.Exec
$TaskCommand = Get-TaskValue $Action 'Command' '(no command)'
$TaskArguments = Get-TaskValue $Action 'Arguments' ''
if ($TaskCommand -ne (Join-Path $Destination 'app\neurowatch-ui\neurowatch-ui.exe') -or $TaskArguments -ne 'service boot') {
    throw "The startup task runs $TaskCommand $TaskArguments"
}
# The administrator step above made NeuroWatch's folders: the user's own app,
# which does not run as administrator, must be let in by name.
$Sid = [System.Security.Principal.SecurityIdentifier]
foreach ($Folder in @((Join-Path $env:LOCALAPPDATA 'Neurowatch'), (Join-Path $env:LOCALAPPDATA 'Neurowatch\logs'))) {
    if (-not (Test-Path $Folder)) { throw "The startup task's registration made no $Folder" }
    $Mine = @((Get-Acl $Folder).GetAccessRules($true, $true, $Sid) | Where-Object {
        $_.IdentityReference.Value -eq $Me.User.Value -and $_.AccessControlType -eq 'Allow' -and
        ($_.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::Modify) -eq [System.Security.AccessControl.FileSystemRights]::Modify
    })
    if ($Mine.Count -eq 0) { throw "The user's own app cannot write to $Folder" }
}
# The build SDK must not satisfy missing runtime DLLs or plugins during testing.
$env:PATH = ($env:PATH -split ';' | Where-Object { $_ -notmatch 'gstreamer' }) -join ';'
$Sdk = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
$HiddenSdk = if ($Sdk) { "$Sdk.hidden-for-neurowatch-test" } else { $null }
$SdkMoved = $false
Remove-Item Env:GSTREAMER_1_0_ROOT_MSVC_X86_64 -ErrorAction SilentlyContinue
Remove-Item Env:GST_PLUGIN_PATH -ErrorAction SilentlyContinue
try {
    # Only on disposable Actions runners: also hide hard-coded SDK paths used
    # by dynamically loaded modules. PATH removal alone cannot catch those.
    if ($env:GITHUB_ACTIONS -eq 'true' -and $Sdk -and (Test-Path $Sdk)) {
        Move-Item $Sdk $HiddenSdk
        $SdkMoved = $true
    }
    & python (Join-Path $PSScriptRoot 'smoke_release.py') $Destination
    if ($LASTEXITCODE -ne 0) { throw 'Installed bundle smoke check failed' }
} finally {
    if ($SdkMoved) { Move-Item $HiddenSdk $Sdk }
    # The tray icon is running, as on any computer NeuroWatch is used on.
    $Tray = Start-Process (Join-Path $Destination 'app\neurowatch-ui\neurowatch-ui.exe') -PassThru -ArgumentList '--tray'
    $TrayRan = -not $Tray.WaitForExit(8000)
    $Uninstall = Start-Process (Join-Path $Destination 'unins000.exe') -Wait -PassThru -ArgumentList @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'
    )
    if ($Uninstall.ExitCode -ne 0) { throw "Uninstall failed: $($Uninstall.ExitCode)" }
}
if (Test-Path (Join-Path $Destination 'bin/nw-backend.exe')) { throw 'Uninstaller left the backend installed' }
if (-not $TrayRan) { throw 'The tray did not stay running: the uninstall was not checked with it' }
if (-not $Tray.HasExited) { Stop-Process -Id $Tray.Id -Force; throw 'Uninstaller left the tray icon running' }
# The uninstaller removes itself last, a moment after it ends.
for ($Wait = 0; $Wait -lt 20 -and (Test-Path $Destination); $Wait++) { Start-Sleep -Milliseconds 500 }
if (Test-Path $Destination) {
    $Left = @(Get-ChildItem $Destination -Recurse -File -Force | Select-Object -First 5 -ExpandProperty FullName)
    throw "Uninstaller left files behind: $($Left -join ', ')"
}
& schtasks.exe /Query /TN $BootTask 2>$null | Out-Null
if ($LASTEXITCODE -eq 0) { throw 'Uninstaller left the startup task registered' }
$global:LASTEXITCODE = 0
