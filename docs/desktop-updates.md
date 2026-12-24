# Desktop update notices

The desktop checks the public release catalog at
`https://neurowatch.app/v1/downloads?version=latest` when it starts and every
hour. It offers a newer stable semantic version; development commit labels
are not comparable and prereleases are not advertised as stable upgrades.

The Windows installer describes this check (and the plugin downloads below) on its **Internet use** page, shown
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

## Plugin downloads, only when you ask

NeuroWatch Motion and NeuroWatch Detect can be installed, updated and
uninstalled from the desktop Plugins page (administrators only). Unlike the
update notice above, nothing here happens by itself: NeuroWatch goes online for
a plugin only when an administrator clicks **Install and Enable**, **Update**,
**Reinstall** or **Check for Update**. Opening the Plugins page, listing the
plugins and **Enable** (for a copy already installed) make no internet request,
and the portal cannot start any of them.

- **Where it connects:** GitHub only, over HTTPS: `github.com` (the plugin's
  latest release, its `SHA256SUMS` and `SHA256SUMS.sigstore.json`) and, through
  GitHub's redirects, `objects.githubusercontent.com` or
  `release-assets.githubusercontent.com`, where GitHub serves release files. No
  other host is followed. **Check for Update** sends one request to `github.com`.
- **What it sends:** the request addresses and the user agent
  `NeuroWatch-PluginInstall`, which carries no version. No camera, recording,
  account or computer data is sent; GitHub sees your IP address. Proxy settings
  (`HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`; on Windows also the system proxy) are
  used.
- **What it installs:** the downloaded file must match the checksum in
  `SHA256SUMS`, and `SHA256SUMS` must be signed by the plugin repository's own
  release workflow for that release (checked offline against a Sigstore trust
  root built into NeuroWatch). Anything else is refused before installing.
- **Where:** on Linux, for the current user, under
  `~/.local/share/neurowatch/plugins/<program>/` (`$XDG_DATA_HOME`), started by
  a systemd user unit NeuroWatch writes, `~/.config/systemd/user/<program>.service`
  (a systemd user session is required). On Windows, the plugin's own per-user
  installer runs silently and installs into
  `%LOCALAPPDATA%\Programs\NeuroWatch Motion` (or `NeuroWatch Detect`), with
  its own start at sign-in and its own entry in Windows' installed apps.
- **Approval:** after the administrator's click, NeuroWatch approves the plugin
  without asking only when every check passes (its usual local address, a
  signed greeting naming the plugin at a version with signed releases or later,
  a program run by the same user that is the Linux package's copy or the copy
  NeuroWatch installed, unchanged since, and no permission beyond what that
  plugin needs). Otherwise it is added and waits for an administrator to approve
  it, with the reason. On Windows that includes a copy you installed with the
  plugin's own installer or one changed since NeuroWatch installed it. Its
  folder belongs to the user, so only NeuroWatch's record of its own install
  vouches for the program in it.
- **Uninstalling NeuroWatch** leaves plugins installed and running. Choose
  **Uninstall…** on the Plugins page first, or remove them afterwards (Windows:
  installed apps; Linux: see [Analytics plugins](analytics-plugins.md#one-click-setup-of-neurowatch-motion-and-neurowatch-detect)).

The Windows installer's **Internet use** page says this in its "Installing
plugins when you ask" paragraph. Details:
[Analytics plugins](analytics-plugins.md#one-click-setup-of-neurowatch-motion-and-neurowatch-detect).

## Tests

Tests in `tests/ui/test_update_notice.py` cover version comparison, malformed
catalogs, bounded requests, the hourly timer, offline behaviour, window
integration and keyboard navigation. `tests/ui/test_update_check_setting.py`
covers the setting, the stored file, the variable and turning the check off
and on while the window runs. UI test fixtures block real update
requests. The web app shares the catalog with its normal downloads page;
every download is the same build (the camera limit comes from the license,
see [Licensing](licensing.md)).
