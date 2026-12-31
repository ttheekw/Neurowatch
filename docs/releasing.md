# Release builds

The [release workflow](../.github/workflows/release.yml) produces these downloads:

| Platform | Artifacts |
|---|---|
| Linux x86_64 | `.deb`, `.rpm`, Arch `.pkg.tar.zst`, portable `.tar.gz` |
| Linux arm64 | `.deb`, `.rpm`, portable `.tar.gz` (no Arch package: Arch Linux is x86_64 only) |
| Windows x86_64 | Inno Setup `-setup.exe`, portable `.zip` |
| All | `SHA256SUMS` |
| Docker (x86_64, arm64) | `ghcr.io/<owner>/neurowatch`: headless (`:latest`, `:<version>`) and gui (`:gui`, `:<version>-gui`) images from the official `.deb` ([NeuroWatch in Docker](docker.md)); a release candidate gets only its `:<version>` tags |

There is one official build of every package, attached to the GitHub Release.
The camera limit is not a build choice: it comes from the license at run time
(Free: 16 cameras, free forever; licenses for 32, 64, 96, 128 or 256 cameras;
see [Licensing](licensing.md)). The smoke checks assert that a new install is
the Free tier (`camera_limit` 16, no license). A release candidate
is never offered on the downloads page (`https://neurowatch.app/downloads`).

## Checking a release

`SHA256SUMS` lists every file attached to the release. The `publish` job signs it
keylessly with [Sigstore cosign](https://docs.sigstore.dev/cosign/signing/overview/):
the workflow's GitHub OIDC identity (`id-token: write`, on that job only) gets a
short-lived certificate, and the signature, certificate and transparency-log proof
are written to `SHA256SUMS.sigstore.json`, uploaded next to `SHA256SUMS`. No signing
key or certificate is stored anywhere. Verify with cosign 3 or newer (the bundle is Sigstore's
v0.3 format, which cosign 2.4 cannot read without `--new-bundle-format`):

```bash
sha256sum --ignore-missing -c SHA256SUMS
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity-regexp '^https://github\.com/<owner>/<repo>/\.github/workflows/release\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS
```

The first command proves the downloaded file is the one listed; the second proves
the list was produced by this repository's release workflow for a `v*` tag. Use the
exact tag (`...@refs/tags/v1.2.3`) in the identity to pin one release. Every
package and the checksum list are covered. The Windows files are not Authenticode-signed,
so the installer shows an "unknown publisher" warning ([Windows code signing](code-signing.md)).

The packages are workflow artifacts and GitHub Release assets. Each is also
published under a version-free name (for example
`neurowatch-windows-x86_64-setup.exe`), so
`https://github.com/ttheekw/Neurowatch/releases/latest/download/<name>` always
gives the latest one. In a fork, the jobs that need the project's own accounts
(the downloads page, Docker Hub) are skipped or only warn.

Ordinary branch pushes run CI. A `vMAJOR.MINOR.PATCH` tag (a stable release) or
a `vMAJOR.MINOR.PATCH-rc.N` tag (a release candidate) runs the release build; any
other tag fails at once. No self-hosted runner is required. GitHub Actions must
be enabled, with repository policy allowing the publish job's `contents: write`
permission. Only that job receives write permission.

**A release needs a passing CI run of its commit.** The workflow's first job
(`ci-passed`, `scripts/release_ci_gate.py`) looks up the CI workflow's runs for
the tagged commit and builds nothing unless the newest one passed. Manual runs
publish nothing, are never code-signed and are not gated.

A release candidate (`vX.Y.Z-rc.N`) is a GitHub prerelease: it is not marked
Latest, not offered by the downloads page or the app's update check, and gets no
Docker `latest`, `headless` or `gui` tag.

## Official builds and NeuroWatch Cloud

Every build includes the NeuroWatch Cloud client: it is part of the
`nw-backend` binary and of the `neurowatch` UI package. Linux builds install
clang 21, which the cloud's libwebrtc needs.

Every release build links to NeuroWatch Cloud at `https://neurowatch.app`
and nowhere else (`NEUROWATCH_CLOUD` in `crates/nw-backend/src/cloud/link/mod.rs`);
there is no build or run-time setting for it.

## What the checks cover

- Both Linux architectures build natively. x86_64 uses Ubuntu 22.04 (glibc 2.35);
  arm64 uses Ubuntu 24.04 (glibc 2.39). Packages declare these minimums and the
  matching GLib floor. A local build on a newer OS can raise the actual floor.
  [System requirements](system-requirements.md) lists the resulting minimum
  version for each distribution and download.
- Portable Linux bundles must start the packaged UI's service command, start a
  backend with zero cameras, answer IPC, load the required media elements,
  decode generated JPEG/H.264/H.265 streams, and stop cleanly.
- Clean containers install and remove the actual packages: Ubuntu 22.04/24.04,
  Debian 12/13, Fedora 43 and Arch (x86_64); Ubuntu 24.04, Debian 13 and
  Fedora 43 (arm64). Every generated Linux package therefore has a native
  install, packaged-service/media, update, removal and residue check: the
  update reinstalls the package over planted stale files (an old
  `neurowatch-*.dist-info`, an old plugin) and requires them gone.
- Both Docker images (headless, gui) are built from the official `.deb` on both
  architectures and run with `scripts/docker_smoke.sh`: healthy backend as a
  non-root user on mounted volumes, the expected mode and the Free tier, the gui
  window on Xvfb, and a clean `docker stop`. The release waits for them;
  `publish-docker` tags the multi-architecture images after it.
- Windows silently installs into a path with spaces, exercises the installed
  service and media runtime with the build SDK removed from `PATH` and temporarily
  renamed on the disposable runner, installs again over planted stale files
  (they must be gone and the setup log must report the update), and uninstalls.
- Checks use temporary configuration and IPC locations, no cameras, and
  `--no-autostart`. Linux data/cache locations are also temporary. Windows checks
  run only on the disposable Actions account because Rust uses Windows Known
  Folders for its database directory.

These are installation and runtime checks: they use no real GPU, monitor or
camera.
Windows ARM, macOS, Alpine, RHEL and openSUSE are not qualified by this
workflow.

## Bundled media runtime

Every bundle also includes `THIRD_PARTY_NOTICES.md`: the LiveKit bindings'
licence and notices, plus the native libwebrtc SDK's dependency licences for
that build target. Cargo exports these during the build; packaging fails if
they are missing. The vendored bindings omit the separately licensed NVIDIA
SDK samples and disable their optional CUDA/Jetson codec build paths (desktop
hardware decoding still uses GStreamer).

Linux builds matched GStreamer core/base/good/bad/libav **1.28.8**, including the
fixed `va` plugin, Orc **0.4.44** (1.28 needs Orc ≥ 0.4.34; Ubuntu 22.04 has 0.4.32)
and a minimal LGPL FFmpeg **6.1.5**, with Meson **1.6.1** (1.28 needs ≥ 1.4).
GStreamer was moved from 1.24.13 to 1.28.8 for the parser, RTP and RTSP security
fixes that exist only in the 1.28 series. See
[`scripts/build_release_gstreamer.sh`](../scripts/build_release_gstreamer.sh) and
[`scripts/packaging/media-sources.sha256`](../scripts/packaging/media-sources.sha256).

Windows uses the upstream MSVC **1.28.8** Inno Setup installer (one `.exe`
since 1.28, no MSIs; installed silently with `/TYPE=devel` into
`C:\gstreamer\1.0\msvc_x86_64`; checksum pinned in `release.yml`) and
ships the runtime DLLs, plugins, GIO TLS modules, scanner and app-local MSVC runtime. The Inno
Setup compiler is available on the Windows hosted runner. Installed builds
select `<bundle>/gstreamer` in the service manager, including when started by
the tray, and keep plugin caches in the user's writable cache directory.

Linux keeps host GLib/GIO (including TLS), graphics drivers, VA driver loading,
audio clients, and other declared system dependencies. It bundles JPEG and
RTMP libraries where distribution package/SONAME differences would otherwise
break compatibility. Notices are included under `gstreamer/share/licenses`.
Keep the source versions, checksums, build recipe, dependency notices and any
required corresponding-source distribution together when updating the runtime.
The pin is a fixed, tested version, not a claim that 1.28.8 is the newest
GStreamer release.

## Building packages yourself

For local Linux builds, install the build prerequisites listed in the workflow,
then use `scripts/package_release_linux.sh --version v0.1.0 --arch x86_64
--format portable,deb,rpm,arch` (`arch` is x86_64 only). Build inside the oldest target OS. Windows
requires Python 3.12, Rust/MSVC, the GStreamer MSVC SDK and Inno Setup 6; run
`scripts/package_windows.ps1 -Version v0.1.0` in an MSVC developer shell. On
Linux set `CXX=clang++-21` first.
