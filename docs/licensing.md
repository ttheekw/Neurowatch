# Licensing

Every NeuroWatch download is the same build. Without a license it is the
**Free tier**: up to 16 cameras, free forever. A license raises how many
cameras can be added:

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

## What a license limits, and what it never does

A license only decides whether a camera may be **added**: from the camera
dialog, from **Search Network**, or from the web portal. When the limit is
reached, adding another camera is refused with an upgrade prompt.

A license **never stops, pauses or removes a camera**:

- A recorder with more cameras than its tier (for example 20 cameras on the
  Free tier, or after a license is removed) keeps every camera running and
  recording. They are *grandfathered*; only new cameras are refused.
- A license file that is missing, damaged, signed by an unknown key or made
  for another machine is logged and shown as a warning in **Settings →
  License**. The last license that was valid (or the Free tier) then applies
  to new cameras only; startup, live view and recording carry on.
- Online activation runs in the background with a 15-second limit. A slow or
  unreachable license portal never affects live view, recording or the
  window.

Cameras that an older free version of NeuroWatch held back over its limit are
kept as they were and start again by themselves when a license leaves room.

## Settings → License

- **Machine ID**: the ID a license is bound to, shown as
  `XXXX-XXXX-XXXX-XXXX`, with a **Copy** button.
- **Current license**: the tier, cameras in use against the limit, how it
  was activated (online or offline) and its license ID.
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
- **Remove License**: deletes the license. Every camera keeps running; only
  new cameras are limited to the Free tier again.

## The machine ID

On first start NeuroWatch derives the machine ID from the operating system's
own identifier (Linux `/etc/machine-id`, Windows `MachineGuid`, macOS
`IOPlatformUUID`), hashed with SHA-256 so the identifier itself never leaves
the computer. Without one (a container, say) a random ID is made. Either way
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
  "issued_at": "2026-12-24T00:00:00Z", "mode": "online" }
```

The signature is Ed25519 over the payload bytes as encoded in the token, made
with the key named by `kid`. NeuroWatch carries the license service's public
keys (`crates/nw-backend/src/license/token.rs`): the current one and, ahead of
a key rotation, the next one. It checks the signature, `v` (1), the tier (32,
64, 96, 128 or 256, equal to `max_cameras`) and that `machine_id` is this
machine's (compared without dashes or case).

When NeuroWatch is linked to NeuroWatch Cloud, its check-in carries the
license ID, activation ID and the signed license, so the portal can show the
recorder's tier. A cloud refusal or outage has no effect on the local license
or on recording.
