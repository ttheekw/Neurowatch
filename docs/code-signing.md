# Windows code signing

**Status: prepared, off.** The [release workflow](../.github/workflows/release.yml)
has steps that send the Windows program files and installer to
[SignPath](https://signpath.io) for Authenticode signing. They do nothing until
SignPath is set up as described below and the repository variable
`SIGNPATH_ENABLED` is `true`. Until then the Windows packages are built, tested
and published as before, without a signature.

## When a run signs

The `package-windows` job sets `SIGNPATH_SIGN` once, for each edition. It is
`true` only when all of these hold:

- the repository variable `SIGNPATH_ENABLED` is `true`;
- the run is in `ttheekw/Neurowatch` (forks never sign);
- the run is not for a pull request;
- the edition is `free`, or the repository variable `SIGNPATH_SIGN_UNLIMITED` is
  also `true`.

Every signing step has `if: env.SIGNPATH_SIGN == 'true'`. When it is `false` the
steps are skipped and no SignPath secret or variable is read, so a missing
secret cannot fail the run. A signing run gets a job time limit of 360 minutes
instead of 90, to leave time for approvals.

## What a signing run does

1. **Check the SignPath settings** (first step): stops the job with an error when
   the secret `SIGNPATH_API_TOKEN` or the variable `SIGNPATH_ORGANIZATION_ID` is
   not set. An enabled run never skips signing quietly.
2. `scripts/package_windows.ps1` builds the bundle, zip and installer as usual.
3. `bin/nw-backend.exe` and `app/neurowatch-ui/neurowatch-ui.exe` are uploaded as
   the workflow artifact `signpath-program-files-<edition>` (kept 1 day) and sent
   to SignPath with `signpath/github-action-submit-signing-request`, artifact
   configuration `windows-program-files`.
4. The signed files replace the unsigned ones in the bundle and each must be
   `Valid` for `Get-AuthenticodeSignature`. The zip and the installer are built
   again from that bundle, the same way `package_windows.ps1` builds them, and the
   copies in the zip are checked too.
5. The installer is uploaded as `signpath-installer-<edition>` (kept 1 day), signed
   with artifact configuration `windows-installer`, put in place of the unsigned
   one and checked the same way.
6. The existing steps then run on the signed files: the silent install test, the
   `release-windows-x86_64-free` artifact, and `SHA256SUMS` in the `publish` job.

| File | Request | Artifact configuration |
|---|---|---|
| `bin/nw-backend.exe` | 1 | `windows-program-files` |
| `app/neurowatch-ui/neurowatch-ui.exe` | 1 | `windows-program-files` |
| `neurowatch-<version>-windows-x86_64-setup.exe` | 2 | `windows-installer` |

Not signed: the GStreamer, Qt, Python and other upstream files in the bundle,
the uninstaller (`unins000.exe`) that Setup writes when it installs, and the zip
file itself (the files in it are).

Each request waits up to 2 hours for SignPath. If the signing policy requires
approval, an approver approves each request in SignPath while the job waits:
two approvals for every edition signed.

SignPath reads the files from a workflow artifact of the run. In this public
repository such an artifact is public for the day it is kept. That is why the
Unlimited edition, whose packages are otherwise only staged privately, is signed
only when `SIGNPATH_SIGN_UNLIMITED` is `true`.

## Settings

| Name | Kind | Needed | Default |
|---|---|---|---|
| `SIGNPATH_ENABLED` | repository variable | yes, `true` turns signing on | off |
| `SIGNPATH_ORGANIZATION_ID` | repository variable | yes | none |
| `SIGNPATH_API_TOKEN` | repository secret | yes | none |
| `SIGNPATH_PROJECT_SLUG` | repository variable | no | `neurowatch` |
| `SIGNPATH_POLICY_SLUG` | repository variable | no | `release-signing` |
| `SIGNPATH_SIGN_UNLIMITED` | repository variable | no, `true` also signs Unlimited | off |

The job keeps the workflow's read-only token (`contents: read`). SignPath's
documentation asks for `actions: read` as well only for a private repository
without the SignPath GitHub App.

## Turning it on

After SignPath has accepted the project:

1. In SignPath, add the predefined trusted build system **GitHub.com** to the
   organization and link it to the project. Install the SignPath GitHub App on
   this repository (SignPath uses it to evaluate the audit log). SignPath checks
   that every job before the signing request ran on GitHub-hosted runners, which
   all jobs of the release workflow do.
2. Create the project with the slug `neurowatch` (or set `SIGNPATH_PROJECT_SLUG`).
3. Create two artifact configurations from the files in
   [`.signpath/artifact-configurations/`](../.signpath/artifact-configurations),
   with the file names as slugs: `windows-program-files` and `windows-installer`.
4. Create the signing policy with the slug `release-signing` (or set
   `SIGNPATH_POLICY_SLUG`), with the user that submits requests and the approvers.
5. Create an API token for the submitting user and save it as the repository
   secret `SIGNPATH_API_TOKEN`.
6. Save the SignPath organization ID as the repository variable
   `SIGNPATH_ORGANIZATION_ID`.
7. Set the repository variable `SIGNPATH_ENABLED` to `true`.

Both artifact configurations require every signed file to have the product name
`NeuroWatch` and the release version without the `v` (for example `0.2.5` or
`0.2.5-rc.1`) as its product version. The workflow passes that version to
SignPath as the `version` parameter. `nw-backend.exe`, `neurowatch-ui.exe` and
the installer do not carry product name and version information yet; it is not
set in the build today and has to be added before signing is turned on.

## Testing with a manual run

In **Actions > Release > Run workflow**, choose the branch and enter a test
version such as `v0.2.5-rc.1`. A manual run publishes nothing. Approve both
requests in SignPath when they appear. The log of the signing steps lists each
file with `Valid` and the certificate subject, and the
`release-windows-x86_64-free` artifact holds the signed zip and installer.

## Turning it off

Set the repository variable `SIGNPATH_ENABLED` to anything other than `true`, or
delete it. The next run builds without signing, as before; the secret and the
other variables can stay. To stop a run that is waiting for an approval, cancel
the run in GitHub and deny the request in SignPath.
