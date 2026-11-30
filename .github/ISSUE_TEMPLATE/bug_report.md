---
name: Bug report
about: Something doesn't work as it should
labels: ["bug"]
---

**NeuroWatch version:** <!-- ≡ → About NeuroWatch, or the name of the file you downloaded -->
**Computer:** <!-- e.g. Windows 11, Ubuntu 24.04, Raspberry Pi OS (64-bit), Docker -->
**Camera:** <!-- make and model, if a camera is involved -->

## What happened

## What you expected

## How to make it happen again
1.
2.

## Log file

Please attach the log (drag the file into this box). If it is large, attach the last part.

- **Windows:** `%LOCALAPPDATA%\Neurowatch\logs\service.log`. The last part: in PowerShell, `Get-Content "$env:LOCALAPPDATA\Neurowatch\logs\service.log" -Tail 5000 > neurowatch-log.txt`
- **Linux:** `~/.local/state/neurowatch/logs/service.log`, or `journalctl --user -u neurowatch-backend --since "1 hour ago" > neurowatch-log.txt`
- **Docker:** `docker logs neurowatch > neurowatch-log.txt 2>&1`

For a problem that is hard to catch, turn on Settings → **Debug** → **Write an extended debug log**, make it happen again, and attach `backend-debug.log` from the same folder (**Open Folder**). Turn it off afterwards.

Logs can contain camera names and network addresses. Remove anything you would rather not share.
