$ErrorActionPreference = 'Stop'

# "NeuroWatch version X": the plugins (NeuroWatch Motion, NeuroWatch Detect)
# have entries of their own, which this must not match.
$softwareName = 'NeuroWatch version *'
[array] $keys = Get-UninstallRegistryKey -SoftwareName $softwareName

if ($keys.Count -eq 0) {
  Write-Warning "$env:ChocolateyPackageName is already uninstalled, or was installed by another Windows user."
  return
}
if ($keys.Count -gt 1) {
  Write-Warning "$($keys.Count) programs match '$softwareName'; none was uninstalled:"
  $keys | ForEach-Object { Write-Warning "- $($_.DisplayName)" }
  throw "More than one program matches '$softwareName'."
}

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  fileType       = 'exe'
  file           = $keys[0].UninstallString.Trim('"')
  silentArgs     = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
  validExitCodes = @(0)
}
Uninstall-ChocolateyPackage @packageArgs
