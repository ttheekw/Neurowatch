# NeuroWatch on Chocolatey

The package downloads the official Windows installer from the GitHub release,
checks its SHA-256 and runs it silently. Nothing is bundled in the package.

NeuroWatch installs for one Windows user, the one whose account runs `choco`.
From another administrator's prompt it would install for that administrator.

## Build and try it

On Windows, in an administrator PowerShell:

```powershell
cd packaging\chocolatey\neurowatch
choco pack
choco install neurowatch --source . -y
choco upgrade neurowatch --source . -y --force   # while it records
choco uninstall neurowatch -y
```

`choco pack` also works without Windows:

```bash
docker run --rm -v "$PWD/packaging/chocolatey/neurowatch:/w" -w /w chocolatey/choco:latest-linux choco pack
```
