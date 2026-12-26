# Signed exports

Clips saved with **Export Video** (and **Export Clip…** on an event) are signed
by the recorder that made them. Next to the MP4 the recorder writes a manifest
listing the SHA-256 checksum of every file in the export, the camera, the
recorded time range, when the export was made, which recorder and NeuroWatch
version made it, and that recorder's public key, and it signs the manifest with
the recorder's own private key. Anyone who later receives the files can check
that they are exactly what that recorder exported, with NeuroWatch, with a short
Python script, or with `openssl` and `sha256sum`.

## What a valid signature proves, and what it does not

A **Valid** result, which needs the signer's key fingerprint to be the one
you expect (this recorder's own, or the one you give the checker), means:

- **The files have not changed since the recorder exported them.** Not one byte
  of the MP4 (or the drawings file, when there is one) differs, no listed file is
  missing, and no file named like part of the export was added.
- **Which key signed them.** The manifest was signed with the private key whose
  public half it names. The key's fingerprint is the recorder's identity; the
  recorder name in the manifest is its site name, which anyone can set, and
  proves nothing.

It does **not** prove:

- **That the recording was never altered before the export.** The recorder signs
  what it exports, from the recordings on its disk at that moment. Someone with
  access to the recorder's files could have changed a recording earlier, and the
  export of it would still be signed.
- **That the recorder's clock was right.** The times in the manifest (the
  recorded range and the export time) come from the recorder's own clock and
  recordings. A wrong clock gives a correctly signed wrong time.
- **That the key never left the machine.** Whoever has a copy of the key file
  (see [The signing key](#the-signing-key)) can sign files that verify exactly
  like the recorder's own.
- **That the key belongs to the recorder you think it does.** The public key
  travels inside the export, so anyone can make an export with their own key that
  verifies as "signed". Only comparing the **fingerprint** with one obtained
  separately (from the recorder itself, or from whoever is responsible for it)
  ties the export to that recorder.
- **Who the operator was.** The manifest says which recorder exported the clip,
  not which person did. A watermarked export's manifest names the user the
  recorder's watermark shows (see [Export watermark](watermark.md)): what the
  recorder was told, signed by it, not proof of who sat at the keyboard.

## The files of an export

For an export saved as `Front_door_2026-12-01_10-55-31.mp4` the folder holds:

| File | What it is |
|---|---|
| `Front_door_2026-12-01_10-55-31.mp4` | the clip |
| `Front_door_2026-12-01_10-55-31.analytics.jsonl` | the plugin drawings, when the camera had any |
| `Front_door_2026-12-01_10-55-31.manifest.json` | the manifest (the signed bytes) |
| `Front_door_2026-12-01_10-55-31.manifest.sig` | the signature: 64 bytes, Ed25519 |

Keep all of them together when you hand an export over. Copying them to another
folder or computer is fine: the manifest names the files without a path, relative
to its own folder.

After an export, the Export Video window says whether it was signed and shows the
key's fingerprint, for example:

> Saved Front_door_2026-12-01_10-55-31.mp4 (0:31, 1.2 MB). Signed by this
> recorder: Front_door_2026-12-01_10-55-31.manifest.json lists every file's
> checksum (key fingerprint 3475 0f98 bd59 fcfc 946d a45a aabe 933b e154 a4b5
> 094e 1c4a bf42 8665 05f3 c97e).

If the recorder could not sign (its key file cannot be read, or the manifest
cannot be written), the clip is **still saved**, and the window says "Not
signed:" with the reason. The footage matters more than the proof, so a broken
key never costs the user their clip; the missing signature is visible straight
away, and checking such an export reports it as unsigned.

Clips exported from the **web portal** are not signed yet: the portal receives
the MP4 alone.

## Checking an export

Each way below reports one of:

| Result | Meaning |
|---|---|
| **Valid** | the signature holds, every file is as exported, and the key is the expected one |
| **Signer not confirmed** (in NeuroWatch: **Signed by a different recorder**) | the files are as the key signed them, but the key is not this recorder's, not the fingerprint you gave, or there was nothing to compare it with. On its own this proves nothing: anyone can sign a file with a key of their own |
| **Modified** | the signature holds, but a file changed, is missing, or was added; the file is named |
| **Unsigned** | there is no manifest, no signature file, or the manifest beside the file does not list it: nothing vouches for the file |
| **Bad signature** | the manifest was edited after signing, or the signature is not the key's |
| **Invalid manifest** | the manifest cannot be read as one (not JSON, not in the exact form the recorder writes, unknown version, unsafe file names) |

A file is "added" when it is named like part of the export (`<name>.mp4` or
`<name>.analytics.jsonl` next to `<name>.manifest.json`) but the manifest does
not list it. Other files in the folder are not looked at.

### In NeuroWatch

**≡ → Export Video… → Verify Export…**, then choose the clip (or its manifest).
The result names the signer's key fingerprint and, when it is not this
recorder's, this recorder's own fingerprint for comparison. Users who are not
administrators can check files in NeuroWatch's own exports folder only, as they
can only export there.

### On the recorder's command line

```bash
nw-backend --verify-export /path/to/clip.mp4          # or the .manifest.json
nw-backend --verify-export /path/to/clip.mp4 --json   # the same, as JSON
nw-backend --verify-export /path/to/clip.mp4 --expect-fingerprint "3475 0f98 bd59 fcfc 946d a45a aabe 933b e154 a4b5 094e 1c4a bf42 8665 05f3 c97e"
```

(The Linux packages install it as `/opt/neurowatch/bin/nw-backend`.) This does
not start the recorder and never creates a key. It compares the
signer with this computer's recorder key (when it has one, under the same
`NW_CONFIG` as the recorder), or with `--expect-fingerprint` when given. The
exit status is 0 only for **Valid**; 1 for every other result, including a
signer that is not confirmed; and 2 for a wrong command line.

### Without NeuroWatch: the standalone script

[`scripts/verify_export.py`](../scripts/verify_export.py) is one file that needs
only Python 3 (tested with 3.12 and 3.13), no packages:

```bash
python3 verify_export.py clip.mp4 --expect-fingerprint "3475 0f98 bd59 fcfc 946d a45a aabe 933b e154 a4b5 094e 1c4a bf42 8665 05f3 c97e"
```

It exits with 0 only when the signature holds, every file is as signed and the
signer's fingerprint is the one given. Without `--expect-fingerprint` it still
checks the files and the signature and prints the signer's fingerprint, but
reports "intact, signer not confirmed" and exits with 1: a signature by an
unknown key proves nothing.

### By hand, with common tools

On Linux with OpenSSL 3, `jq` and GNU coreutils, in the export's folder:

```bash
M=clip.manifest.json
KEY=$(jq -r .signer.public_key "$M")

# 1. The signature: OpenSSL wants the public key as DER, which for Ed25519 is
#    a fixed 12-byte header followed by the 32-byte key.
printf '302a300506032b6570032100%s' "$KEY" | tr a-f A-F | basenc --base16 -d > signer.der
openssl pkeyutl -verify -pubin -inkey signer.der -keyform DER \
    -rawin -in "$M" -sigfile clip.manifest.sig
#    -> "Signature Verified Successfully"

# 2. The key's fingerprint, to compare with the recorder's.
printf '%s' "$KEY" | tr a-f A-F | basenc --base16 -d | sha256sum

# 3. The files.
jq -r '.files[] | "\(.sha256)  \(.name)"' "$M" | sha256sum -c -
#    -> "clip.mp4: OK" for each file
```

Step 3 does not look for added files: check by eye that no other
`clip.mp4`-like or `clip.analytics.jsonl` file sits next to the manifest
unlisted, and that the file you were given is one that step 3 printed as OK.

## The manifest (version 1)

The manifest is UTF-8 JSON in canonical form: object keys sorted by their bytes,
no spaces or line breaks, whole numbers only. **The signed bytes are the
manifest file's bytes, exactly as stored**; a verifier checks the signature over
the file as it is, and then refuses a manifest that is not in exactly this form,
so that every JSON reader sees the same fields. The signature is Ed25519
([RFC 8032](https://www.rfc-editor.org/rfc/rfc8032)), stored raw (64 bytes) in
`<name>.manifest.sig`.

```json
{
  "app": {"name": "NeuroWatch", "version": "0.2.4"},
  "camera": {"id": "cam0", "name": "Front door"},
  "exported_at": "2026-12-09T13:36:49.786Z",
  "exported_at_ms": 1796823409786,
  "files": [
    {"name": "clip.mp4", "sha256": "4d20f51b…", "size": 9100}
  ],
  "format": "neurowatch-export-manifest",
  "kind": "clip",
  "range": {
    "first": "2026-12-01T10:55:30.066Z", "first_ms": 1796122530066,
    "last": "2026-12-01T10:55:31.999Z", "last_ms": 1796122531999,
    "requested_end": "2026-12-01T10:55:32.000Z", "requested_end_ms": 1796122532000,
    "requested_start": "2026-12-01T10:55:31.000Z", "requested_start_ms": 1796122531000
  },
  "recorder": {"name": "Test Site"},
  "signer": {
    "algorithm": "ed25519",
    "fingerprint": "34750f98…",
    "public_key": "8a88e3dd…"
  },
  "version": 1
}
```

(Shown spread out for reading; the file itself has no whitespace.)

| Field | Meaning |
|---|---|
| `format`, `version` | always `neurowatch-export-manifest` and `1` for this layout; a verifier refuses other values |
| `app` | the NeuroWatch version that exported |
| `recorder.name` | the recorder's site name (**Settings → General → Site Name**); a label, not proof of anything |
| `signer.public_key` | the Ed25519 public key, 64 lowercase hex digits |
| `signer.fingerprint` | SHA-256 of the 32 key bytes, lowercase hex; NeuroWatch shows it in groups of four |
| `camera` | the camera's id and its name at export time |
| `kind` | `clip`, or `timelapse` (then `timelapse` holds `interval_sec` and `fps`) |
| `range` | the requested start and end, and the recording time of the first and last picture in the file (a clip starts at the keyframe at or before the requested start); UTC text and milliseconds since 1970 |
| `exported_at` | when the manifest was signed, by the recorder's clock |
| `files` | every file of the export: name (no path), size in bytes, SHA-256 in lowercase hex. The first is the MP4 |
| `watermark` | only in the manifest of an export that carries the [export watermark](watermark.md): `user` (the name the watermark shows), `position` and `opacity`. Manifests of other exports have no such field |

## Evidence packs

An **evidence pack** gathers one incident's footage from several cameras into
one folder (or one `.zip` file) for handing over: each camera's clip, a contact
sheet of stills, and a summary, all covered by **one** signed manifest. Make one
with **Evidence Pack…** in the Export Video window, beside an event's **Export
Clip…**, or on a bookmark: choose the cameras (up to 16), the time range, a
title and notes. The pack is made in the background at low priority while live
view and recording carry on; the window shows each step and can cancel it. A
cancelled or failed pack leaves nothing behind.

For a pack saved as `Evidence_2026-12-01_10-55-31_Back_door` the folder holds:

| File | What it is |
|---|---|
| `clips/Front_door_2026-12-01_10-55-31.mp4` | one clip per camera that has recordings in the range |
| `clips/Front_door_2026-12-01_10-55-31.analytics.jsonl` | the plugin drawings, when the camera had any |
| `contact-sheet.jpg` | up to three stills per camera, each labelled with the camera and its recording time; left out (and the summary says why) when the stills cannot be decoded in time |
| `summary.json`, `summary.txt` | the incident: title, notes, range in the recorder's time zone, who exported it, each camera's recorded span, gaps, codecs and notes, the events in the range, and each camera's clock compared with the recorder's |
| `evidence-pack.manifest.json` | the manifest (the signed bytes), listing every file above by its path in the pack |
| `evidence-pack.manifest.sig` | the signature: 64 bytes, Ed25519 |

Saved as a `.zip`, the same files are stored uncompressed at the top of the
archive; it can be checked as it is, without unpacking. A pack is never written
over an existing folder or file, and finished packs are never deleted by
**Settings → Recording → Exported clips**; only a half-written pack left by a
crash (a folder ending `.evidence-pack.part`, or a `.zip.part` file) is removed,
wherever it was being saved, when NeuroWatch starts again. A pack stops before it
fills the drive it is saved to, and never holds up a restart the recorder needs.

**Choices in the window:**

- **Original video** (the default) copies each camera's video as recorded.
  **Play anywhere** makes every clip H.264, so any player opens it: H.264
  cameras are copied as recorded, H.265 cameras are converted.
- **Burn in timestamp** draws each picture's recording time into the clip.
  This converts the clip to H.264 in either mode. Without an H.264 encoder the
  clip is copied as recorded and the summary says so.
- A camera with the [export watermark](watermark.md) is always watermarked, and
  needs an H.264 encoder as for a single export. Without one it is left out of
  the pack (never exported without its watermark), and the summary says so.
- **Clock check:** for cameras added with ONVIF, the recorder asks the camera
  for its time (for at most 3 seconds) and the summary says how far its clock
  was from the recorder's, for example "camera clock 1.8 s ahead of the
  recorder's (± 1.2 s)". A camera that does not answer is marked "not checked";
  the pack is made either way.

When the recorder's key cannot be used, the pack is still made, with the
manifest (checksums, no `signer`) but no signature: checking it reports
**Unsigned**, and the window says why it was not signed.

### Checking a pack

Every way of checking an export also checks a pack: give it the pack folder,
any file in it (a clip, the summary, the manifest) or the `.zip`.

```bash
nw-backend --verify-export /path/to/Evidence_2026-12-01_10-55-31_Back_door
python3 verify_export.py Evidence_2026-12-01_10-55-31_Back_door.zip --expect-fingerprint "3475 0f98 …"
```

The results are the same as for one export. A file in the pack that the
manifest does not list is reported as **extra**, making the pack **Modified**,
wherever it is in the pack. A `.zip` with two entries of the same name, or an
entry whose path leads out of the pack, is an **Invalid manifest**. NeuroWatch
cannot check a `.zip` that was compressed again after it was made: unpack it
and check the folder (the standalone script reads either).

By hand, in the pack folder (`.zip`: unpack it first), the commands of
[By hand, with common tools](#by-hand-with-common-tools) work with
`M=evidence-pack.manifest.json` and `-sigfile evidence-pack.manifest.sig`; step
3 prints each file with its path (`clips/…: OK`). Check by eye that the pack
holds no file that step 3 did not print.

### The pack manifest (version 2)

The same canonical JSON as [version 1](#the-manifest-version-1), with
`version` 2 and `kind` `evidence-pack`. A single export's manifest is still
version 1, unchanged.

```json
{
  "app": {"name": "NeuroWatch", "version": "0.2.4"},
  "cameras": [
    {"clip": "clips/Front_door_2026-12-01_10-55-31.mp4", "id": "cam0", "name": "Front door"},
    {"clip": null, "id": "cam1", "name": "Yard"}
  ],
  "exported_at": "2026-12-09T13:36:49.786Z",
  "exported_at_ms": 1796823409786,
  "files": [
    {"name": "clips/Front_door_2026-12-01_10-55-31.mp4", "sha256": "4d20f51b…", "size": 9100},
    {"name": "contact-sheet.jpg", "sha256": "…", "size": 51234},
    {"name": "summary.json", "sha256": "…", "size": 2310},
    {"name": "summary.txt", "sha256": "…", "size": 1204}
  ],
  "format": "neurowatch-export-manifest",
  "incident": {"notes": "Side gate found open", "title": "Back door"},
  "kind": "evidence-pack",
  "range": {
    "requested_end": "2026-12-01T10:57:00.000Z", "requested_end_ms": 1796122620000,
    "requested_start": "2026-12-01T10:55:31.000Z", "requested_start_ms": 1796122531000,
    "time_zone": "Europe/London"
  },
  "recorder": {"name": "Test Site"},
  "signer": {"algorithm": "ed25519", "fingerprint": "34750f98…", "public_key": "8a88e3dd…"},
  "version": 2
}
```

| Field | Meaning |
|---|---|
| `kind` | always `evidence-pack` |
| `incident` | the title and notes typed when the pack was made |
| `range` | the requested start and end (UTC text and milliseconds) and the recorder's time zone; each clip's own recorded span is in `summary.json` |
| `cameras` | every camera asked for: id, name at export time, and its clip's path in the pack, or `null` when it had no recordings in the range or was left out (the summary says why). A watermarked clip's camera also has `watermark` (`user`, `position`, `opacity`), as in a single export |
| `files` | every file of the pack except the manifest and signature: the path in the pack (`/` between folders, at most one folder deep), size, SHA-256 |
| `signer` | as in version 1; absent from an unsigned pack's manifest |

## The signing key

- **One per recorder**, made the first time it signs an export. It signs export
  manifests and nothing else; it is not the key the recorder uses for
  NeuroWatch Cloud.
- **Where:** `export-signing.key` next to the recorder's settings file
  (`config.json`; on Linux `~/.config/neurowatch/`). On Linux it is a file only
  the recorder's user can read (mode 0600); the recorder refuses
  to use it if other users could read it, and then saves exports unsigned with
  that reason. On Windows it is encrypted for the Windows account the recorder
  runs as (DPAPI), like the recorder's other keys.
- **Never sent anywhere and never logged.** Only the public key and its
  fingerprint appear in exports, the app and the log.
- **Backups:** a backup of the settings folder includes the key, and so does
  anyone who can read that backup. Protect it like the recorder itself.
- **Rotation:** stop the recorder, delete (or move away) `export-signing.key`,
  and start it again: the next export makes a new key. Exports signed with the
  old key still verify, as signed by a different recorder; keep a record of each
  fingerprint a recorder has used and when, so you can tell an old key of yours
  from someone else's. There is no revocation list: if a key may have been
  copied, rotate it and treat exports signed with the old key after that time
  with suspicion.
- **A reinstall or a new computer** makes a new key unless the settings folder
  (with the key) is restored. A key file the recorder cannot open (on Windows,
  one encrypted for another Windows account) is never replaced: exports are
  saved unsigned, naming the key file, until it is moved away.

Exporting again over an existing file removes the earlier export's manifest,
signature and drawings file first, so an old signature never seems to vouch
for a new clip. When
**Settings → Recording → Exported clips** deletes old clips from NeuroWatch's
exports folder, their manifests and signatures go with them.
