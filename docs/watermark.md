# Export watermark

NeuroWatch can burn a visible watermark into exported clips and snapshots, so a
copy that leaves the recorder says where it came from and who took it. It is
off by default; with it off, exports and snapshots are made exactly as before.

## What it shows

Two lines in a corner of the picture, white text on a dark box:

```
Front Door | 2026-12-01 19:55:31 +09:00
Warehouse | exported 2026-12-09 19:00 +09:00 by alice
```

1. The camera's name and the **recorded time of that picture**. Every picture
   carries its own time, taken from the recording's timeline, so a few seconds
   cut out of a longer clip still say when they were recorded.
2. The site name (**Settings → General**), when the clip or snapshot was made,
   and who made it.

Times are the recorder's local time with its offset from UTC. Who made it is:

| Where the export or snapshot was asked for | Name shown |
| --- | --- |
| Desktop app, local accounts on | the signed-in user's name |
| Desktop app, local accounts off | `local user` |
| Web portal (exports and camera snapshots) | `web portal` (the portal does not tell the recorder which of its users asked) |

The text is drawn with a small built-in font, so it looks the same on every
computer and needs no font files. Accented Latin letters are shown without
their accents (`é` as `e`); other characters are shown as `?`. Long names are
shortened. On a small picture the parts of a line go on lines of their own.

## Turning it on

- **For the whole recorder:** **Settings → Recording → Export watermark**. Tick
  **Watermark exports and snapshots of every camera**, then choose the corner
  (top left, top right, bottom left or bottom right; top right by default) and
  the opacity (10 to 100 %, 80 % by default).
- **For one camera:** the camera's settings, **Recording** tab, **Export
  watermark**: **Recorder setting** (the default), **Always** or **Never**.

On the recorder, only an administrator can change either setting (they are
part of the recorder and camera settings). The recorder's setting is changed
on the recorder's desktop app only. A camera's choice can also be changed from
the web portal, but only when NeuroWatch Cloud tells the recorder that the
request comes from an owner or admin of the recorder; the recorder refuses any
other request that would change it (from a viewer or an operator, or one that
does not say who sent it) and leaves the camera as it was. Editing a camera's
other settings there keeps its choice. Whoever exports cannot leave the
watermark out: the recorder decides, not the request. Turning the watermark on
or off, and each export (with whether it was watermarked), is written to the
[audit log](../README.md#audit-log). A change made from the web portal is
recorded with the portal user's id (`portal:` and the id) as who made it and
`cloud` as where it came from.

The **Export Video** window says when the chosen camera's clips will be
watermarked.

## What is watermarked

- **Exported clips** from the desktop app (**Export Video…** and an event's
  **Export Clip…**), as clips and as timelapses.
- **Clips exported from the web portal.**
- **Snapshots** asked for one at a time (`snapshot.capture`): the picture the
  desktop app and the web portal take of a camera on request. The desktop app
  also uses this picture to draw a camera's privacy masks and motion zones on,
  so with the watermark on, that picture shows it in its corner too.
- **Recordings of a camera that was removed** (they stay until cleanup
  deletes them) follow the recorder's setting when the web portal exports
  them, shown under the camera's id.

The watermark is drawn into the pictures before the file is written, so the
exported MP4 holds only watermarked pictures.

### Signed exports

A desktop export is [signed](signed-exports.md) after the watermark is drawn
in: its manifest's checksum is that of the watermarked MP4, and a changed
byte of it is reported as modified like any other. The manifest of a
watermarked export also has a `watermark` field naming the user the watermark
shows, its corner and its opacity; the manifests of other exports are
unchanged. Older NeuroWatch versions and `scripts/verify_export.py` check such
a manifest as before.

### Privacy masks

A camera with [privacy masks](privacy-masks.md) is recorded with the masks
already blacked out, so its exports start from masked pictures: the
watermark only adds its box and text and never brings back anything a mask
hid. Where the box lies over a mask, its text is drawn over the black. A
snapshot is masked first and watermarked after.

## What is not watermarked

- **The recordings themselves.** The watermark never changes them; only the
  export is made differently. Anyone with access to the recording files can
  still copy them without a watermark.
- **Live view and playback** in the desktop app and in the web portal.
- **Event pictures** (the thumbnails saved with events), **camera previews**
  shown by the web portal, and **cloud backup** copies.
- **Analytics plugins**, and anything that reads the camera directly (its own
  web page, its RTSP stream, another recorder).

## How exports are made with it

Without the watermark, an export copies the recorded video as it is. With it,
the export decodes the video, draws the watermark into every picture, and
encodes it again as H.264. This needs a **hardware H.264 encoder** that works
on the recorder: VA-API (Intel and AMD graphics on Linux), NVENC (NVIDIA),
Quick Sync (Intel), Media Foundation (Windows) or V4L2. On some Windows PCs,
the Media Foundation encoder may run on the CPU rather than the graphics
hardware. NeuroWatch does not use a software H.264 encoder such as x264.

On Windows, when none of these works, a watermarked export also tries
Windows' other Media Foundation H.264 encoders: those of other graphics
adapters first, then the encoder included in Windows, which runs on the CPU
and is slower than a hardware encoder. The file is the
same H.264 MP4 either way. This fallback has not been tested on Windows yet.
On Linux there is no such fallback: a computer without a hardware encoder that
works cannot make watermarked exports.

The watermark never silently goes missing:

- If no encoder works, a watermarked export is **refused** with a message
  saying so; no file is written. An administrator can turn the watermark off
  for that camera or for the recorder.
- If a picture cannot be watermarked, it is never written, and the export
  fails rather than finishing with a gap. A failed export leaves no file
  behind.
- A snapshot that cannot be watermarked is not given out.
- A recording whose pictures are too small for the text (about 60 × 50
  pixels or less) cannot be exported with the watermark at all.

Decoding and encoding are more work than copying: a watermarked export uses
processor time for decoding and can take longer than the same export without
the watermark. Its speed on real hardware encoders has not been measured yet.
The output is H.264 even when the recording is H.265. The sound is handled as
in any export. The export's status (`export.status`) says `watermarked`.

## What it is not

A visible watermark is a deterrent and a tracing aid. It can be cropped out,
blurred or painted over, and a picture can be filmed off a screen. It does not
prove that a clip is genuine or unchanged, and it does not stop anyone who can
read the recordings or the cameras directly.
