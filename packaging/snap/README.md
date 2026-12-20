# NeuroWatch on the Snap Store

`snap/snapcraft.yaml` repackages the official .deb, strictly confined, on
`core24` with the GNOME extension (desktop, OpenGL and Mesa come from the
shared runtime snaps).

| What | Where |
|---|---|
| Recordings | `~/Videos/neurowatch`, the real home folder |
| Settings, recording index, logs | `~/snap/neurowatch/common`, shared by all versions (snapd copies the per-version folder at every update) |

Limits inside the snap:

- NeuroWatch cannot start at sign-in: the systemd user service is out of reach.
  Recording goes on after the window closes, until you sign out.
- NeuroWatch Motion and Detect cannot be installed from the Plugins page: they
  run as systemd user services.
- These need a connection by hand unless the store grants them:
  `removable-media` (recording to another drive), `camera` (USB cameras),
  `audio-record` (talking through a camera), and `network-observe`,
  `mount-observe`, `system-observe` and `hardware-observe`
  (network list, drives, processor and memory use).

## Build and try it

```bash
cd packaging/snap
snapcraft pack
sudo snap install --dangerous ./neurowatch_*.snap
for plug in network-observe mount-observe system-observe hardware-observe removable-media camera audio-record; do
    sudo snap connect neurowatch:$plug
done
neurowatch
```

Check before submitting: a camera shows and records, closing the window keeps
recording, reopening it shows live pictures, and
`sudo journalctl -k | grep 'DENIED.*snap.neurowatch'` lists nothing that matters.

## Submitting (the project owner)

1. Create an account at <https://snapcraft.io> and accept its terms.
2. `snapcraft login`, then `snapcraft register neurowatch`.
3. `snapcraft upload --release=edge neurowatch_<version>_amd64.snap` (the same
   for arm64), then promote to `stable` once it is checked.
4. Ask for the automatic connections on <https://forum.snapcraft.io>
   (category *store-requests*).

For each later release, run `scripts/update_store_packages.py`
([releasing](../../docs/releasing.md#stores)), then build and upload.
