# Windows code signing

The Windows programs and installer are not Authenticode-signed, so Windows shows
an "unknown publisher" warning. To check a download, use its signed checksum
list: [Checking a release](releasing.md#checking-a-release).

## In the release workflow

The [release workflow](../.github/workflows/release.yml) can send NeuroWatch's
own Windows files to [SignPath](https://signpath.io) for signing. A run signs
(`SIGNPATH_SIGN`) only for the build of a release tag
(`vMAJOR.MINOR.PATCH` or `vMAJOR.MINOR.PATCH-rc.N`) of this repository whose
commit passed CI. Forks, pull requests and manual runs never sign: they build and
test the same packages unsigned.

| File | Artifact configuration |
|---|---|
| `bin/nw-backend.exe` | `windows-program-files` |
| `app/neurowatch-ui/neurowatch-ui.exe` | `windows-program-files` |
| `neurowatch-<version>-windows-x86_64-setup.exe` | `windows-installer` |

The [artifact configurations](../.signpath/artifact-configurations) list exactly
these files and require the product name `NeuroWatch` and the release version in
each. The GStreamer, Qt, Python and other upstream files in the bundle are not
signed by NeuroWatch.

## Version information in the files

Windows shows this information in a file's **Properties → Details** and in Task
Manager. It is added at build time, for Windows only. Linux builds and the
programs' behaviour are unchanged.

| File | Product name | Product and file version (text) | Set by |
|---|---|---|---|
| `bin/nw-backend.exe` | `NeuroWatch` | the release version | `crates/nw-backend/windows.rc`, compiled by `build.rs` |
| `app/neurowatch-ui/neurowatch-ui.exe` | `NeuroWatch` | the release version | `scripts/windows_version_info.py`, passed to PyInstaller as `--version-file` |
| `neurowatch-<version>-windows-x86_64-setup.exe` | `NeuroWatch` | product version: the release version | Inno Setup's defaults (see below) |

- **The two programs** also carry a company name (`NeuroWatch Project`), the
  copyright line from `NOTICE`, a file description (`NeuroWatch background service`
  for the backend, `NeuroWatch` for the app) and their original file name.
  The numeric file and product versions are `MAJOR.MINOR.PATCH.0` (each part
  at most 65535), so a release candidate and its release have the same numbers.
  The backend's `build.rs` reads the version from `NW_RELEASE_VERSION`, which
  `package_windows.ps1` sets. A plain `cargo build` for Windows uses the
  workspace version. `package_windows.ps1` stops if either program in the
  bundle lacks the product name or the release version.
- **The installer:** `scripts/installer/windows.iss` sets no `VersionInfo*`
  directive, so Inno Setup fills them in from `AppName` and `AppVersion`. The
  product name is `NeuroWatch`, the text product version is the release version
  (`0.3.0-rc.3` in the v0.3.0-rc.3 installer), the company is `NeuroWatch`
  (`AppPublisher`) and the description is `NeuroWatch Setup`. Its numeric
  versions are `0.0.0.0`, and it has no copyright line.
