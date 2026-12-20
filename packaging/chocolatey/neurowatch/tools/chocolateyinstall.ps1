$ErrorActionPreference = 'Stop'

$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  softwareName   = 'NeuroWatch version *'
  fileType       = 'exe'
  url64bit       = 'https://github.com/ttheekw/Neurowatch/releases/download/v0.2.4/neurowatch-0.2.4-windows-x86_64-setup.exe'
  checksum64     = '33ab3833ae3d0d587b90b330bfd9e93c656267024476c05afff4e7d67513ae36'
  checksumType64 = 'sha256'
  # Inno Setup. No desktop shortcut and no change to what starts with Windows.
  silentArgs     = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-'
  validExitCodes = @(0)
}

Install-ChocolateyPackage @packageArgs
