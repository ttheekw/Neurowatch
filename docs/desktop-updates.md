# Desktop update notices

The desktop checks the public release catalog at
`https://neurowatch.app/v1/downloads?version=latest` when it starts and every
hour. It offers a newer stable semantic version; development commit labels
are not comparable and prereleases are not advertised as stable upgrades.

The Windows installer describes this check on its **Internet use** page, shown
after the license and before anything is installed, on new installs and
updates alike. Silent installs (`/SILENT`, `/VERYSILENT`) skip it like every
other wizard page. The page text lives in `AddInternetUsePage` in
`scripts/installer/windows.iss`: keep it in step with this file.

`models/updates.py` bounds the HTTPS request to 8 seconds and 256 KiB.
`widgets/update_notice.py` runs one check at a time on a worker and installs a
keyboard-accessible status-bar button next to the current version. Clicking
opens the downloads page with the new version and recorder edition selected.
No account, cloud link, camera data or cookies are required for the check.
There is no automatic installation or restart. A failed check is quiet and
retains a previously found update. Window shutdown stops the timer and retires
an outstanding bounded worker without blocking recording.

The request sends only the URL above and the user agent
`NeuroWatch-UpdateCheck`; the site also sees your IP address. No camera,
recording or account data is sent. Only the desktop window checks: the tray,
`neurowatch --headless` and the other command-line commands, and the headless
Docker image never make an update request.

To turn the check off, untick **Check for updates every hour** in
**Settings > General > Updates** (ticked by default). It takes effect when
Settings is saved, with no restart: the hourly timer stops, no further request
is made, and the result of a check still running at that moment is ignored. An
update button that is already showing stays until the app restarts. Ticking
the box again checks straight away and restarts the hourly timer.

The choice is stored in `updates.json` in the per-user state folder
(`%LOCALAPPDATA%\Neurowatch` on Windows, `$XDG_STATE_HOME/neurowatch` or
`~/.local/state/neurowatch` on Linux). The file holds only
`{"check_for_updates": false}` or `true`; a missing or unreadable file means on.

`NW_UPDATE_CHECK=0` (also `false`, `no` or `off`, in any case) turns the check
off whatever was saved. Settings then shows the box unticked and locked with
"Turned off by NW_UPDATE_CHECK", and saving Settings leaves the stored choice
as it is. Any other value, or no variable, uses the stored choice. The variable
is read by the desktop window only and is not passed to the backend service.

Tests in `tests/ui/test_update_notice.py` cover version comparison, malformed
catalogs, bounded requests, the hourly timer, offline behaviour, window
integration and keyboard navigation. `tests/ui/test_update_check_setting.py`
covers the setting, the stored file, the variable and turning the check off
and on while the window runs. UI test fixtures block real update
requests. The web app shares the catalog with its normal downloads page;
Unlimited is currently USD 0 (normally USD 50) after account sign-up.
