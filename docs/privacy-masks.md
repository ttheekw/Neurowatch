# Privacy masks

A privacy mask blacks out part of a camera's picture, such as a neighbour's
window or a public footpath. NeuroWatch applies the masks once, where it
receives the camera's video, before anything else uses it. Live view,
recordings, exports, snapshots, the web portal and analytics plugins all get
the masked picture.

If your camera has its own privacy masking built in, use that first. Use
NeuroWatch privacy masks only when the camera has no masking of its own:
NeuroWatch decodes, masks and re-encodes the video, which uses extra CPU or GPU
(see [What it costs](#what-it-costs)).

## Drawing masks

Masks are set per camera by an administrator in the desktop app: **Edit
Camera → Privacy**. The camera's current picture is shown to draw on, in its
own shape (a blank 16:9 frame when there is none, for example while adding a
camera).

- **Rectangle**: drag across the picture.
- **Polygon**: click each corner. To close it, click the first corner again,
  double-click, press Enter or use **Finish Polygon**. Right-click removes the
  last corner and Escape drops the polygon. A polygon whose sides cross is
  masked everywhere it encloses, with no holes.
- **Remove Mask** removes the mask selected in the list (or press Delete), and
  **Clear All** removes every mask.

A camera can have up to 32 masks, and a polygon up to 64 corners. Masks are
stored as shares of the picture's width and height (0 to 1). One mask therefore
fits every stream of the camera (main, sub and any other) at any resolution,
as long as the streams show the same view. Check the masks again after the
camera is moved or re-aimed.

The picture you draw on is taken through the masks already saved, so they show
black there too.

Other users see the masks but cannot change them. The web portal cannot add,
change or remove masks either. Editing a camera there keeps its masks as they
are.

## What is masked

| Output | Masked |
|---|---|
| Desktop live view: the video wall and single-camera view | Yes |
| Browser live view in the web portal | Yes |
| Recordings made after the mask was saved | Yes |
| Playback and exported clips (MP4, timelapse) of those recordings | Yes |
| Snapshots, event pictures and web portal thumbnails | Yes |
| [Event clips in alert notifications](alert-clips.md) of masked recordings | Yes |
| Analytics plugins: the video they receive and the decoded pictures they share | Yes |
| Cloud backup of the camera's video | Yes |
| [Camera picture health](picture-health.md): its reference and current pictures and the pictures of its events | Yes, and masked areas are left out of the comparison |
| Recordings made **before** the mask was saved, and their playback and exports | **No**: existing recordings are never changed |
| The **Test Connection** preview in the camera dialog (administrators only) | **No**: it shows what the address you typed sends |
| Anything that connects to the camera itself: its web page, its app, its own memory card, other software | **No**: NeuroWatch cannot change what the camera sends |

Masks change the picture only: the camera's sound is recorded and played as it
was.

When you save a change to the masks, the camera's connections restart with the
new masks. Connections opened with the old masks are closed, and so are desktop
views and browser sessions that read the camera on a connection of their own.
None of them goes on showing the picture without the new masks, and a picture
taken before the change is never reused.

## Motion and detection

Analytics plugins, the NeuroWatch Motion plugin included, only receive masked
pictures. A masked area is constant black, so nothing moving there is detected
or drawn. A plugin's own watch and ignore zones still apply to the rest of the
picture.

Desktop Playback's **Search Motion in Area…** compares the saved pictures, so
the masks baked into a recording stay in effect. It also blacks out the
camera's current masks in the drawing picture and excludes those pixels from
the comparison, including when searching older recordings. The current masks
are excluded from the brightness-shift estimate and never count as
neighbours of a changed pixel. Black pixels that stay unchanged in the
recorded picture do not count as motion. Masks baked into a recording do not
change with the lighting, so when they cover much of the rectangle a lighting
change is less likely to be discounted and can count as motion.

Motion that the camera detects itself (ONVIF camera events) comes from the
camera and is not affected by masks.

## What it costs

A camera without masks works exactly as before: its video is recorded as the
camera sent it and nothing is decoded for it.

A camera with masks is different:

- Each of its open streams is decoded, masked and encoded again as H.264 by
  this computer. Recording keeps the main stream open all the time, so that
  stream is always decoded and encoded.
- Its recordings are NeuroWatch's H.264 encoding, not the camera's own
  bitstream. An H.265 camera is recorded as H.264. The encoder is asked for a
  bit rate based on the picture size (0.08 bits per pixel per picture at 30
  pictures a second, at least 400 kbit/s) and a keyframe every 50 pictures,
  where it offers those settings.
- Encoding needs a hardware H.264 encoder: VA-API (Intel or AMD graphics on
  Linux), NVENC (NVIDIA), Quick Sync (Intel), Media Foundation (Windows) or
  V4L2 (some single-board computers). NeuroWatch does not use a software H.264
  encoder such as x264. On some Windows PCs, the Media Foundation encoder may
  run on the CPU rather than the graphics hardware.

If no encoder works on the computer, a masked camera is **not shown and not
recorded**. It stays offline and NeuroWatch keeps trying. It never falls back
to the unmasked picture.

## Sources that cannot be masked

Masks need a camera stream that NeuroWatch receives once and shares: RTSP,
RTMP, MJPEG over HTTP, or a video file. A local video device (a USB camera,
`/dev/video*` on Linux or `mfvideo:` on Windows) cannot have masks. Saving masks on one is refused.

`NW_STREAM_HUB=0` turns off shared connections for testing. It does not apply
to masked cameras, which always use their shared, masked connection.

## In the configuration file

Each camera has an optional `privacy_masks` list. A camera without masks has no
such field, so configuration files from earlier versions load and save
unchanged.

```json
"privacy_masks": [
  { "name": "Neighbour's window", "shape": "rect", "points": [[0.62, 0.10], [0.80, 0.34]] },
  { "shape": "polygon", "points": [[0.0, 0.7], [0.3, 0.6], [0.4, 1.0], [0.0, 1.0]] }
]
```

A `rect` has two opposite corners and a `polygon` has three to 64 corners, not
all on one line. A mask's optional `name` has at most 64 characters.
Every coordinate is between 0 and 1, measured from the top left. The recorder
refuses masks outside these rules when they are saved from the app. A mask
edited by hand into the file is kept and applied as far as it reaches into the
picture.
