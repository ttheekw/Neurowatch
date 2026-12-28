# NeuroWatch on TrueNAS

An app for the TrueNAS apps catalog (*community* train): the headless recorder
(`ghcr.io/ttheekw/neurowatch`). It has no web page of its own; cameras are
added, watched and managed in [NeuroWatch Cloud](https://neurowatch.app) after
linking it from the app's shell:

```
neurowatch cloud link CODE --name "My TrueNAS"
```

Then pair the browser that will add cameras and change settings
(NeuroWatch 0.3.0 or newer): run this, and scan the QR code or open the link
it prints.

```
neurowatch cloud pair
```

| File | What it is |
|---|---|
| `neurowatch/` | The app: description, defaults, compose template, test values |
| `build_app.py` | Puts it into a checkout of [truenas/apps](https://github.com/truenas/apps) |

`build_app.py` also writes the install form (`questions.yaml`) there, from the
catalog's own standard parts. Those are under the catalog's licence (LGPL-3.0),
so they are not kept here.

## Build and try it

```bash
git clone https://github.com/truenas/apps truenas-apps
python3 packaging/truenas/build_app.py truenas-apps
cd truenas-apps
./.github/scripts/ci.py --app neurowatch --train community --test-file basic-values.yaml
./.github/scripts/ci.py --app neurowatch --train community --test-file host-network-values.yaml
```

The tests need Docker and write under `/opt/tests/mnt/neurowatch`.

## Submitting (the project owner)

1. Fork truenas/apps, run `build_app.py` on the fork, commit
   `ix-dev/community/neurowatch` and open a pull request.
2. The icon address in `app.yaml` is on TrueNAS's own server: attach
   `scripts/installer/linux/icons/neurowatch-256.png` to the pull request and ask
   the reviewer to upload it.

After that TrueNAS's own bot proposes new image versions.
