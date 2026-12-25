# Licensing

Every NeuroWatch download is the same build. Without a license it is the
**Free tier**: up to 16 cameras, free forever. An unlicensed install stays on
the Free tier; no trial starts by itself. A license raises how many cameras
can be added:

| Tier | Cameras | Price |
|---|---|---|
| Free | 16 | free forever |
| 32 | 32 | $99 |
| 64 | 64 | $299 |
| 96 | 96 | $499 |
| 128 | 128 | $699 |
| 256 | 256 | $999 |
| More than 256 | — | [contact sales](mailto:hello@neurowatch.app) |

Current prices: [neurowatch.app/pricing](https://neurowatch.app/pricing).
NeuroWatch Cloud plans are separate.

## Trial licenses

A **trial license** unlocks a paid tier for 30 days. It is a signed license
like a purchased one, issued by the license portal for this recorder's
machine ID, and it is activated the same way:

- **Online**: enter the trial activation key in **Settings → License →
  Activate online**.
- **Offline**: send the machine ID to get the trial license file (`.nwlic`),
  then paste its text or import the file under **Activate offline**.

While the trial runs, its tier applies exactly as a paid license's does.
**Settings → License** shows a **Trial** badge beside the tier, the date the
trial ends and the days left.

When the trial ends (from the second in its signed `expires_at`, checked on
the recorder's clock, without a restart):

- New cameras can be added up to the Free tier's 16 again.
- **Every camera keeps recording for 14 more days.** The status bar and
  **Settings → License** say which cameras are over the limit and the day they
  stop. An alert (*Recording problem*) goes to your alert channels at the end
  of the trial, 3 days before the stop, and at the stop.
- **After those 14 days the cameras over the limit stop.** The limit is 16, or
  the tier of a license you bought. Cameras the recorder already had before
  its first trial never stop; the other places go to the cameras that come
  first on the video wall.
- Stopped cameras keep their settings, and their recordings stay viewable in
  Playback until normal cleanup deletes the oldest. They start again by
  themselves once a license (or a removed camera) leaves room.

Only days the recorder is running count, so a computer that was off, or whose
clock was wrong for a moment, still gets all 14. Removing the trial license
does not cancel its end. What the recorder remembers about its trials is in
`license-trial.json` beside the license.

A trial license that has already ended is refused when activated, and the
current license stays as it was.

## What a license limits, and what it never does

A license only decides whether a camera may be **added**: from the camera
dialog, from **Search Network**, or from the web portal. When the limit is
reached, adding another camera is refused with an upgrade prompt.

Apart from the end of a trial (above), a license **never stops, pauses or
removes a camera**:

- A recorder with more cameras than its tier (for example 20 cameras on the
  Free tier, or after a paid license is removed) keeps every camera running
  and recording. They are *grandfathered*; only new cameras are refused.
- A license file that is missing, damaged, signed by an unknown key or made
  for another machine is logged and shown as a warning in **Settings →
  License**. The last license that was valid (or the Free tier) then applies
  to new cameras only; startup, live view and recording carry on.
- Online activation runs in the background with a 15-second limit. A slow or
  unreachable license portal never affects live view, recording or the
  window.

Cameras held back, after a trial or by an older free version of NeuroWatch, are
kept as they were and start again by themselves when a license leaves room.

## Settings → License

- **Machine ID**: the ID a license is bound to, shown as
  `XXXX-XXXX-XXXX-XXXX`, with a **Copy** button.
- **Current license**: the tier, cameras in use against the limit, the
  status, when a trial ends (a **Trial** badge, the end date and the days
  left, or *Trial ended* with an upgrade banner once it has), how it was
  activated (online or offline) and its license ID.
- **Activate online**: enter the activation key from the purchase. The
  recorder sends the key, its machine ID, an install label (the host name
  with only letters, digits, spaces and `._()'#&+,-` kept, at most 64
  characters, or `NeuroWatch` if nothing is left), operating system, CPU
  architecture and NeuroWatch version to the license portal
  (`POST https://neurowatch.app/v1/licenses/activate`) and stores the signed
  license it gets back.
- **Activate offline**: for a recorder without internet access. Send the
  machine ID to get a license file (`.nwlic`), then paste its text or choose
  **Import .nwlic File…** and **Activate Offline**.
- **Check for Changes**: after an upgrade on the website, fetches the new
  license at once. A recorder activated online also asks by itself once a day.
  It sends the license and activation IDs, the signed license, the machine ID,
  the install label and the NeuroWatch version to
  `POST https://neurowatch.app/v1/licenses/heartbeat`. The answer can only give
  the recorder more: it never lowers or removes a license, and no answer changes
  nothing. A recorder activated offline never asks by itself.
- **Remove License**: deletes the license. No camera stops because of it; new
  cameras are limited to the Free tier again.

The **≡** menu's **License** entry shows the status in one line, for example
*Free (16 cameras)*, *64-Camera · Active*, *64-Camera Trial · 12 days left*,
*Trial Expired · Free 16-camera limit for new adds* or *License File Invalid ·
Free 16-camera limit*. Every account sees it; administrators also get
**Manage License…**, which opens **Settings → License**. The line comes from
the status the app already polls in the background, so opening the menu never
waits on the recorder.

## The machine ID

On first start NeuroWatch derives the machine ID from the operating system's
own identifier (Linux `/etc/machine-id`, Windows `MachineGuid`, macOS
`IOPlatformUUID`), hashed with SHA-256 so the identifier itself never leaves
the computer. Without one, and always in a container (its `/etc/machine-id` is
the image's, the same for everyone), a random ID is made. Either way
it is saved as `install-id` beside the configuration and used from then on,
so recreating a Docker container on the same `/data` volume, or an operating
system change, keeps the activation.

## Where the license is kept

`license.nwlic` (and a backup copy of the last valid license,
`license.nwlic.last-good`) sit beside `config.json`: on Linux
`~/.config/neurowatch/`, on Windows `%APPDATA%\neurowatch\`, in Docker
`/data/config/neurowatch/`. Both files are written atomically and readable by
the recorder's account only.

## License format

A license is one line of text:
`NW1-<base64url(payload)>.<base64url(signature)>`. The payload is JSON:

```json
{ "v": 1, "kid": "k1", "license_id": "...", "tier": 32, "max_cameras": 32,
  "machine_id": "XXXX-XXXX-XXXX-XXXX", "activation_id": "...", "serial": 1,
  "issued_at": 1798070400, "mode": "online" }
```

`issued_at` is Unix seconds (UTC), as the license portal signs it; an
ISO-8601 (RFC 3339) text is accepted too. A trial license also carries
`"kind": "trial"` and `"expires_at"`, the second it ends (Unix seconds, or
RFC 3339 text). A paid license carries neither (or `"kind": "paid"` without
`expires_at`) and never ends. A trial without `expires_at`, and an
`expires_at` on a license that is not a trial, are refused.

The signature is Ed25519 over the payload bytes as encoded in the token, made
with the key named by `kid`. NeuroWatch carries the license service's public
keys (`crates/nw-backend/src/license/token.rs`): the current one and, ahead of
a key rotation, the next one. It checks the signature, `v` (1), the tier (32,
64, 96, 128 or 256, equal to `max_cameras`), `kind` and `expires_at` as
above, and that `machine_id` is this machine's (compared without dashes or
case).

The recorder's `license.status` reports, besides the tier and cameras,
`status` (`free`, `active`, `expired` for an ended trial, or `invalid`),
`kind` (`paid` or `trial`, `null` without a license), `expires_at` (RFC 3339
UTC, `null` for a paid license), `days_remaining` (whole days left, a part
day counted as one; 0 once ended) and `is_expired`. `system.status` carries
the short form: `license_status`, `license_tier`, `license_warning`,
`license_kind`, `license_days_remaining` and `license_is_expired`.

`license.status` also names the cameras an ended trial will stop (`trial_stop`:
`stops_at` and `cameras`, `null` when none), and `system.status` how many
(`license_trial_stop`).

NeuroWatch Cloud plays no part in this: a linked recorder's reports to the
cloud carry nothing about its license.
