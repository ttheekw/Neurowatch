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

Check before submitting that the recorder is not left running as administrator
after the upgrade (Task Manager, **Details**, the **Elevated** column): the
installer starts it again itself, with the rights `choco` has.

`choco pack` also works without Windows:

```bash
docker run --rm -v "$PWD/packaging/chocolatey/neurowatch:/w" -w /w chocolatey/choco:latest-linux choco pack
```

The installer is not signed ([code signing](../../docs/code-signing.md)).
Chocolatey's automatic checks (including VirusTotal) look at it.

## Submitting (the project owner)

1. Create an account at <https://community.chocolatey.org/account/Register>.
2. `choco apikey add --source https://push.chocolatey.org/ --key <your key>`
3. `choco push neurowatch.<version>.nupkg --source https://push.chocolatey.org/`

A moderator reviews the first version. For each later release, run
`scripts/update_store_packages.py` ([releasing](../../docs/releasing.md#stores)),
then pack and push.
