# Cloud Backup: continuous or event clips

Cloud Backup (coming soon, optional, per camera, paid in the NeuroWatch Cloud
portal) copies a camera's video, and its sound if the plan includes it, to a
backup server as the recorder receives it. Footage is encrypted on the
recorder before it leaves; see [Encryption](encryption.md#neurowatch-cloud).

A camera's plan backs up one of two things:

- **Continuous** (the default): everything the camera sends.
- **Event clips**: only footage around the camera's motion and detections,
  with a few seconds before and after each one. Nothing between clips is
  sent, so a camera that is quiet most of the day sends far less.

Plans made before event clips existed are continuous, and stay so. Recorders
from before event clips back every camera up continuously, whatever its plan
says. A plan can be switched between the two at any time; the recorder follows
the change within about a minute, without interrupting the camera.

## What starts a clip

Any motion or detection event of the camera starts a clip, whoever reported
it: the camera itself (motion, a watched area entered, a line crossed) or an
analytics plugin (motion, or an object it detected). The same events show in
**Events** on the recorder. Other events (a camera going offline, a recording
problem, a bookmark) start nothing.

## How a clip is cut

- **Before the event (pre-roll):** 5 seconds by default, at most 60. The
  recorder keeps that much of the camera in memory all the time (compressed,
  as the camera sent it; never written to disk unencrypted), up to 32 MB per
  camera: a stream too large for that keeps less.
- **After the event (post-roll):** 15 seconds by default, at most 300, after
  the last event of the camera ends.
- **Keyframes.** Video can only start playing from a keyframe, so a clip
  starts at the earliest keyframe within the pre-roll; when the camera sends
  keyframes further apart than the pre-roll, at the last one before it (the
  clip starts a little earlier). Pictures before that keyframe are not sent,
  and neither is sound from before its time. A clip ends at the first
  keyframe after the post-roll (at most 10 seconds later), so the next clip
  can carry on from exactly there.
- **Events close together make one clip.** An event that starts while a clip
  is still going on, its post-roll included, extends that clip. A clip that
  starts within the pre-roll of the previous one's end carries on from where
  it ended, with nothing missing.
- **Each clip is finished at once:** when it ends, the recorder encrypts and
  sends its last part straight away instead of waiting for the next event.
- **Time between clips** is reported to the backup server as time with no
  footage (a gap), not as lost footage, so playback shows the clips with the
  quiet time between them.

## On the recorder

The desktop app's status bar shows the Cloud Backup symbol as before. When
every backed-up camera sends event clips it reads **Backup: event clips**, and
its tooltip says which cameras do. If you set a trip in NeuroWatch Cloud (time
you are away), the tooltip names it and says when it ends.
