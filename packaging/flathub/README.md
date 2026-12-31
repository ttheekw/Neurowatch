# NeuroWatch on Flathub

`io.github.ttheekw.neurowatch.yml` repackages the official .deb on the
freedesktop runtime. Its GStreamer, WebRTC and Qt are the ones every other
NeuroWatch download carries.

| What | Where |
|---|---|
| Recordings | `~/Videos/neurowatch`, or a drive under `/media`, `/run/media` or `/mnt` |
| Settings, recording index, logs | `~/.var/app/io.github.ttheekw.neurowatch` |

NeuroWatch starts at sign-in through the desktop's Background portal, which
asks first. Recording goes on after the window closes: the recorder then runs
in the first sandbox, and `--allow=per-app-dev-shm` lets a window opened later
show its live pictures.

NeuroWatch Motion and Detect cannot be installed from the Plugins page inside
the sandbox: they run as systemd user services.

## Build, run and check it

```bash
flatpak install -y flathub org.flatpak.Builder
cd packaging/flathub
flatpak run --command=flathub-build org.flatpak.Builder --install io.github.ttheekw.neurowatch.yml
flatpak run io.github.ttheekw.neurowatch
flatpak run --command=flatpak-builder-lint org.flatpak.Builder manifest io.github.ttheekw.neurowatch.yml
flatpak run --command=flatpak-builder-lint org.flatpak.Builder repo repo
```

The screenshot is `docs/images/store-video-wall.png`, read from `main` through
the app's metadata.
