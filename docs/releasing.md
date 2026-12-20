# Building and publishing releases

The [release workflow](../.github/workflows/release.yml) produces these downloads:

| Platform | Artifacts |
|---|---|
| Linux x86_64 | `.deb`, `.rpm`, Arch `.pkg.tar.zst`, portable `.tar.gz` |
| Linux arm64 | `.deb`, `.rpm`, portable `.tar.gz` (no Arch package: Arch Linux is x86_64 only) |
| Windows x86_64 | Inno Setup `-setup.exe`, portable `.zip` |
| All | `SHA256SUMS` |
| Docker (x86_64, arm64) | `ghcr.io/<owner>/neurowatch`: headless (`:latest`, `:<version>`) and gui (`:gui`, `:<version>-gui`) images from the free `.deb` ([NeuroWatch in Docker](docker.md)); a release candidate gets only its `:<version>` tags |

Every package is built twice: **free** (runs up to 16 cameras) and
**unlimited** (the backend's `unlimited` Cargo feature; `--edition` /
`-Edition` of the packaging scripts). Only the free packages are attached to
the GitHub Release. The `publish-downloads` job uploads the unlimited ones to
the private downloads bucket, under `releases/<tag>/unlimited/`, then
`releases/<tag>/manifest.json` (`scripts/release_manifest.py`: both editions;
free entries link to the GitHub Release), and adds a stable release to
`releases/index.json`, the list of versions the downloads page offers. A
release candidate is never added to that list. The downloads page
(`https://neurowatch.app/downloads`, the web portal) reads the bucket and
gives unlimited packages only to buyers, as short-lived signed links. The
smoke checks assert each package's edition (`NW_EXPECT_EDITION`).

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
exact tag (`...@refs/tags/v1.2.3`) in the identity to pin one release. Only the free
packages and the checksum list are covered; the unlimited packages are delivered
through the downloads page. Windows Authenticode signing needs a purchased code-signing
certificate and is not done: the installer shows an "unknown publisher" warning.

Unlimited packages are never uploaded as public GitHub Actions artifacts.
The build jobs stage them in the same private bucket under
`staging/<run id>/<run attempt>/unlimited/`; the publishing job reads them
there after the build and install checks pass. Keep the bucket private,
give the workflow key read/write access to both `staging/` and `releases/`,
and set a bucket lifecycle rule to expire `staging/` objects after 7 days.
Free packages remain available as workflow artifacts and GitHub Release assets.

The README's download links open the downloads page
(`?version=latest&platform=…&arch=…&kind=…`). Each free download is also
published under a version-free name (for example
`neurowatch-windows-x86_64-setup.exe`), so older
`https://github.com/ttheekw/Neurowatch/releases/latest/download/<name>` links
keep working.

| Repository secret | Value |
|---|---|
| `DOWNLOADS_S3_BUCKET` | Private bucket the downloads page reads (the portal's `NEUROWATCH_DOWNLOADS_S3_BUCKET`) |
| `DOWNLOADS_S3_ENDPOINT` | S3-compatible endpoint, e.g. Cloudflare R2's `https://<account>.r2.cloudflarestorage.com` or Wasabi's `https://s3.<region>.wasabisys.com` (host only, no bucket in the path); empty for AWS |
| `DOWNLOADS_S3_REGION` | Region (`auto` for R2, the default; anything else needs its real region, e.g. `ap-southeast-1`) |
| `DOWNLOADS_S3_ACCESS_KEY_ID`, `DOWNLOADS_S3_SECRET_ACCESS_KEY` | A key that may write to the bucket |

The official repository fails an Unlimited build if the bucket or key pair is
missing. Forks warn and retain no Unlimited artifacts without private storage.

The Docker images can also be copied to Docker Hub. The `mirror-docker-hub` job
is skipped until `DOCKERHUB_USERNAME` is set. It then copies every tag
`publish-docker` made, without rebuilding, and checks that each one is the same
image and can be pulled without a login. Nothing waits for it, so a failure
there does not hold up a release; rerun the job on its own. To switch it on,
create a public `neurowatch` repository on Docker Hub, then set (Settings →
Secrets and variables → Actions):

| Name | Kind | Value |
|---|---|---|
| `DOCKERHUB_USERNAME` | Variable | The Docker Hub account that signs in |
| `DOCKERHUB_TOKEN` | Secret | An access token of that account with read and write access |
| `DOCKERHUB_IMAGE` | Variable, optional | The repository, when it is not `<DOCKERHUB_USERNAME>/neurowatch` (an organization's, for example) |

Check the values before setting the secrets: `scripts/check_downloads_bucket.sh`
asks for any that are not in the environment, flags stray spaces, `s3://`
prefixes and a region that does not match the endpoint, checks that the bucket
exists, and lists, writes, reads back and deletes a test object under
`staging/` with the key (`--read-only` for the portal's key). It prints the
values to copy into the secrets. It needs only bash and curl.

Before offering downloads, deploy the webapp's downloads page and configure
its read-only bucket credentials, plus the live payments.lk key and signing
secret for paid orders (see the web portal's downloads documentation).
Publish a release and verify that Free downloads work signed out and
Unlimited downloads require signing in. NeuroWatch Unlimited is offered for
USD 0 for now (normally USD 50, paid once): no software camera limit
(capacity depends on hardware). Orders already paid through payments.lk keep working.
Optional Cloud plans are separate.

Ordinary branch pushes run CI. A `vMAJOR.MINOR.PATCH` tag (a stable release) or
a `vMAJOR.MINOR.PATCH-rc.N` tag (a release candidate) runs the release build; any
other tag fails at once. No self-hosted runner is required. GitHub Actions must
be enabled, with repository policy allowing the publish job's `contents: write`
permission. Only that job receives write permission.

**A release needs a passing CI run of its commit.** Changes go to `main`
directly, so the release workflow is where a broken commit is stopped: its first
job (`ci-passed`, `scripts/release_ci_gate.py`) looks up the CI workflow's runs
for the tagged commit and builds nothing unless the newest one passed. A tag
pushed together with its commit waits there while CI runs (up to 100 minutes).
It fails when CI failed or was cancelled, and when the commit has no CI run at
all after 10 minutes (CI runs on pushes to `main` and `develop`: push the commit
there first). After a failure, fix the commit and tag a new one, or re-run the
failed CI jobs and then the release. Manual runs (below) publish nothing and are
not gated.

## Stores

| Store | Folder | What it carries |
|---|---|---|
| Chocolatey | `packaging/chocolatey/` | Downloads the Windows installer |
| Snap Store | `packaging/snap/` | The .deb, strictly confined |
| Flathub | `packaging/flathub/` | The .deb on the freedesktop runtime |
| TrueNAS apps | `packaging/truenas/` | The headless Docker image |
| Unraid | `packaging/unraid/` | The headless Docker image (`:latest`, nothing to update) |

Each folder's README says how to build, try and submit it. Stores carry stable
releases only. After publishing one, check its `SHA256SUMS` (above), then:

```bash
python3 scripts/update_store_packages.py X.Y.Z SHA256SUMS
```

It writes the version, download links and checksums into the first four.
Commit that, then follow each README's submitting steps.

## First run without publishing

Commit and push the packaging changes. In **Actions → Release → Run workflow**,
select the branch and enter a version such as `v0.1.0-rc.1`. A manual run uploads
Free workflow artifacts and stages Unlimited packages privately; it never
creates or modifies a GitHub Release.

## Official builds and NeuroWatch Cloud

Every build includes the NeuroWatch Cloud client: it is part of the
`nw-backend` binary and of the `neurowatch` UI package. Linux builds install
clang 21, which the cloud's libwebrtc needs.

Every release build links to NeuroWatch Cloud at `https://neurowatch.app`
and nowhere else (`NEUROWATCH_CLOUD` in `crates/nw-backend/src/cloud/link/mod.rs`);
there is no build or run-time setting for it. Only development (debug)
builds read `NW_CLOUD_ENDPOINT`, to link to a development portal.

## Release candidates first, then the release

Every version goes out twice, from the same commit:

1. **Release candidate**, tag `vX.Y.Z-rc.N`. The workflow publishes it as a
   GitHub **prerelease**: never marked Latest, never on the downloads page or
   offered as an update by the desktop app, no Docker `latest`, `headless` or
   `gui` tag. Its notes say it is a candidate.
2. **Checked on real devices.** The candidate is installed over the existing
   setup on the test devices (a Linux PC, a Windows PC and a Raspberry Pi). On
   each, within a minute of the upgrade, it must report the new version with the
   same settings, cameras and cloud identity, record every camera, be connected
   to NeuroWatch Cloud with its inventory accepted, and still export an old
   recording. A failure stops the release: fix it and tag `-rc.N+1`.
3. **24-hour soak.** The candidate runs for a day on the Windows PC and the
   Raspberry Pi. It passes with no crash or restart, no refused cloud request, no
   recording gap over 2 seconds outside camera dropouts, every cloud link drop
   back within a minute, the recording drive under its threshold, and CPU and
   memory within 20% of the previous version's.
4. **Release**, tag `vX.Y.Z` on the **same commit**. The workflow builds it
   again (same code), marks it Latest, and the downloads page and the desktop
   update check offer it.

| Release | Tag | GitHub | Downloads page, update check | Docker |
|---|---|---|---|---|
| Release candidate | `v0.3.0-rc.1` | prerelease | not offered | `:0.3.0-rc.1`, `:0.3.0-rc.1-gui` |
| Stable | `v0.3.0` | Latest | offered as the latest version | also `:latest`, `:headless`, `:gui` |

Release CI runs its install and media checks automatically on every build. For
a stable release, the [release qualification record](release-qualification.md)
on the downloaded artifacts of this exact commit is recommended as well.

The pipeline builds GStreamer and the Rust backend, so allow time for a full
native build on all three hosted runners. The media source downloads are pinned
by SHA-256; Python runtime dependencies come from `uv.lock` and Cargo uses
`--locked`. Updating the lockfiles is a separate deliberate change.

## Publish a version

1. Update the application version in the workspace `Cargo.toml` and
   `pyproject.toml` and `ui/neurowatch/__init__.py` and refresh the corresponding
   lockfiles. Add the version's section to [`CHANGELOG.md`](../CHANGELOG.md)
   (`## 0.2.1 (date)`, breaking changes first): the release notes are that section
   and a link to the downloads page (`scripts/release_notes.py`), followed by
   GitHub's list of merged pull requests. The release fails at once without a
   section, and a test checks the current version has one. Never write a price
   into the notes: the downloads page states it. For a stable release, complete the
   qualification record from the non-publishing workflow on this exact commit
   if you can. The tag sets the artifact filenames; it does not rewrite the
   application version.
2. Push the release commit to `main` and tag that exact commit as a release
   candidate:

   ```bash
   git tag -a v0.1.0-rc.1 -m "NeuroWatch 0.1.0 release candidate 1"
   git push origin main v0.1.0-rc.1
   ```

3. The workflow waits for the commit's CI to pass, builds and checks all
   packages, generates checksums and creates a GitHub prerelease with the
   downloads attached.
4. Check the candidate on the devices and let it soak for 24 hours (see above).
5. Tag the same commit as the release:

   ```bash
   git tag -a v0.1.0 -m "NeuroWatch 0.1.0" v0.1.0-rc.1^{}
   git push origin v0.1.0
   ```

   The workflow builds it again and creates the GitHub Release (and its
   version-free copies), marked Latest; the downloads page lists it.

Alternatively, publish a release for a `v*` tag through GitHub's Releases UI.
The `release: published` event builds and attaches the same files to that
release (a release candidate published this way is made a prerelease). In that
flow the release is visible while the builds run; the tag-push flow publishes
only after the checks pass. Branch pushes never publish.

For failures, inspect the failed Actions job. Do not move an already distributed
version tag. Existing asset names are not overwritten; remove a failed draft or
use a new version for changed binaries. Prefer the tag-push flow instead of
manually publishing while its run is in progress.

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
- Both Docker images (headless, gui) are built from the free `.deb` on both
  architectures and run with `scripts/docker_smoke.sh`: healthy backend as a
  non-root user on mounted volumes, the expected mode and edition, the gui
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

These are installation/runtime checks, not GPU, monitor, camera or long-running
recording qualification. For a stable release, testing real Windows and Linux
desktops, VA/NVIDIA decoding, page cycling, recording through UI closure,
playback/audio, upgrades and uninstall is recommended (see the table above).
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
The private checkout VA workaround is not used in release builds.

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
GStreamer release. Review upstream security updates as part of release maintenance.

## Signing and local builders

The Windows installer is unsigned until an Authenticode signing identity and
CI signing step are configured. Production Windows distribution should sign
the application and installer before generating checksums. No signing secret
is included in this repository. SHA-256 checksums detect file changes; they do
not replace a publisher signature.

For local Linux builds, install the build prerequisites listed in the workflow,
then use `scripts/package_release_linux.sh --version v0.1.0 --arch x86_64
--format portable,deb,rpm,arch` (`arch` is x86_64 only). Build inside the oldest target OS. Windows
requires Python 3.12, Rust/MSVC, the GStreamer MSVC SDK and Inno Setup 6; run
`scripts/package_windows.ps1 -Version v0.1.0` in an MSVC developer shell. On
Linux set `CXX=clang++-21` first.
