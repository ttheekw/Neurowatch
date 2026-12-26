# Camera picture health

NeuroWatch now and then compares each camera's picture with a **reference
picture** of the same view. It warns you when the picture has changed in a way
that stops the camera being useful, on any camera, whatever its brand and
whether or not it has a tamper alarm of its own. It is **off** until you turn it
on in **Settings → General → Camera picture checks**:

| Finding | What it means |
|---|---|
| Camera may be covered | The picture went dark and flat, or turned into one flat colour: the lens may be covered, taped, sprayed or fogged |
| Camera may be blinded | The picture is flat and bright: a flashlight, a laser or white paint may be blinding the camera |
| Part of the view is blocked | A large part of the view that showed detail is now flat |
| Camera may have been moved | The view no longer matches the reference picture: the camera was moved or re-aimed, or something now stands in front of it |
| Picture may be out of focus | The picture lost much of its detail: the camera may be out of focus, or its lens dirty, fogged or wet |
| Camera may be stuck in night mode | The picture is black and white although it is bright: the day/night (IR cut) filter may be stuck |

## Where to see it

Right-click a live camera on the video wall, or a camera in the camera list,
and choose **Picture Health…**. The window shows:

- the camera's status and what was found, in plain words;
- the **Reference (before)** and **Current (after)** pictures side by side;
- when the view moved or part of it is blocked on a camera with detection zones
  or privacy masks, the warning **Zones & privacy masks may no longer line up**.
  Check the zones and masks against the current picture;
- a hint when the camera's night picture keeps showing bright blobs or strands
  near the lens: a spider web or IR glare, which often set off motion alerts at
  night. The hint counts the camera's motion events of the last hour, and is
  never an event or an alert itself;
- **Check now** (operators and administrators) compares the picture straight
  away;
- **This view is correct** (administrators) takes the current picture as the
  new reference and clears the camera's warnings. Use it after you moved a
  camera on purpose, changed its lens or its privacy masks;
- **Check this camera automatically** (administrators) turns the checks off for
  one camera.

Viewers see the status and pictures of the cameras they may see.

## Events and alerts

A confirmed finding is saved as a **Tampering** event of the camera, with the
current picture, and ends when the picture is back to normal. Alert rules for
"Camera tampering" notify you of it like any other event.

A finding has to be seen on two checks in a row, two minutes apart (three for
"out of focus" and "stuck in night mode", one more at **Low** sensitivity)
before it becomes an event. The same kind of event is raised at most once every
six hours per camera, and any kind at most once every 30 minutes per camera.
"Stuck in night mode" is only reported in the middle of the day, or after the
picture stayed black and white for 16 hours.

**Lights switched off.** A camera without night vision shows a black picture
once the lights are off, just like a covered lens. A picture that goes dark is
therefore only reported between 10:00 and 16:00, or when it stays dark for 16
hours, and a camera whose picture went dark by day and came back is taken for a
room with its lights off from then on.

**Cameras that can turn (PTZ).** For a camera whose ONVIF address offers PTZ
control, "moved", "part of the view is blocked" and "out of focus" are not
reported: it may be looking somewhere else on purpose.

## Settings

**Settings → General → Camera picture checks**:

- **Check camera pictures** turns all checks on or off (off by default).
- **Check every** sets the time between checks, 5 to 240 minutes (20 by
  default).
  With hundreds of cameras a check starts about every three seconds, and a
  camera that looks wrong is looked at again before the others.
- **Sensitivity**: **Low** reports only clear changes and waits one more check,
  **High** reports smaller ones.

## The reference picture

A camera's first reference picture is taken by itself once the camera has
streamed cleanly for 10 minutes, and only from a normal, lit and detailed
picture. Until then, the status reads **No reference picture yet**. When the
camera's privacy masks or picture shape change, the old reference no longer
fits: the status asks you to confirm the view with **This view is correct**. It
is never replaced by itself.

## What it costs

A check never opens a connection to a camera, and never wakes a USB camera. It
uses a picture the recorder already has: the latest picture of the camera's
recording, or a keyframe of a live view that is already open. A camera nobody
records or watches is not checked. Checks run one at a time, at low resolution,
only while no snapshot or event picture is being made, and never delay live view
or recording. When no
picture is at hand, the check is simply tried again later.

## Privacy

Pictures come from the same masked video as everything else NeuroWatch shows:
the reference and current pictures and the event picture never show what a
privacy mask covers, and masked areas are left out of the comparison. When you change a camera's masks,
the pictures kept under the old ones are deleted. See
[Privacy masks](privacy-masks.md).

Each camera keeps two small pictures (the reference and the latest) in the
recorder's data folder, next to its picture health settings. They are deleted
when the camera is removed.
