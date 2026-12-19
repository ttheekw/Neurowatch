# Floor plans

A floor plan is a picture of your site, such as a scan of a building plan or a
drawing, with your cameras placed on it. Open the **Floor plans** tab in the
desktop app to see where each camera is and to open one live with a click.

## Adding a plan

Floor plans are added and changed by an administrator (anyone, when local
accounts are off).

1. Open the **Floor plans** tab and choose **Add plan…**.
2. Drop a PNG or JPEG image on the dialog, or use **Choose image…**: up to
   5 MB, between 16 and 8192 pixels wide and high. The dialog shows the image.
   Give the plan a name (the file's name is offered).
3. Choose **Add plan**.

A recorder holds up to 50 plans. Beside the list of plans, the pencil renames
the plan shown and the bin removes it, with its image and the cameras placed on
it (the cameras themselves stay). To use a new picture for a plan, remove the plan and
add it again.

## Placing cameras

1. Choose the plan in the list at the top left, then **Place cameras**. The
   cameras not yet on this plan are listed on the right.
2. Choose a camera in that list (it follows the pointer over the plan), then
   click the plan where the camera is. (Or
   double-click the camera in the list to put it in the middle of the plan.)
3. Drag a camera to move it.
4. Click a camera to select it, then drag its round handle to turn it the way
   the camera faces. Two lines show what it looks at. Hold Shift to turn in
   steps of 15 degrees. A camera you have just placed is already selected.
5. Set **Camera size** (40% to 300%) so the cameras suit the plan: smaller on a
   large site with many cameras, larger on a single room. Each plan keeps its
   own size, and every app shows the plan with it.
6. Right-click a camera on the plan: **Facing** picks one of eight directions,
   or none; **Take off this plan** removes it from the plan.

Each change is saved at once. A camera can be on several plans, and a plan
holds up to 256 cameras. Places are stored as shares of the picture's width and
height, so they stay right at any window size.

Choose **Done placing** to finish.

## Looking closer

Turn the mouse wheel over the plan to zoom in where the pointer is, up to eight
times, or pinch on a touchpad. The buttons at the top right of the plan do the
same, and the last one shows the whole plan again. While zoomed in, drag the
plan to move around it.

Cameras stay the same size while you zoom, so cameras that are close together
come apart. Choosing another plan shows all of it.

## Using a plan

- Click a camera to watch it live, on its own and full screen, as a
  double-click on the wall does. Escape goes back to the wall.
- A camera's symbol is green while it is online, amber while it connects and red
  while it is offline; grey means its state is not known yet. A small red dot
  shows that it is recording, and an amber ring shows something going on now
  (the same activity the wall marks, such as motion). Hover over a camera for
  its name and state. The line under the plan says what the colours mean and
  how many of the plan's cameras are in each state.
- The Floor plans tab shows no video itself, so while it is open the computer
  decodes no live video for the wall.

## Who sees what

Plans are stored by the recorder, so every desktop app connected to it shows
the same plans. Changes made in another app show the next time you open the
tab.

With local accounts on, viewers and operators see the plans and open cameras
from them, but cannot change them. A user limited to some cameras sees only
those cameras, and only the plans that have at least one of them.

The NeuroWatch Cloud web portal does not show floor plans.

## Where plans are kept

Plans are kept in a `floor-plans` folder next to the recorder's `config.json`
(on Linux, `~/.config/neurowatch/floor-plans`): a list of the plans and one
image file for each. They are not part of `config.json`, so **Export Config…**
and **Import Config…** do not include them; copy that folder to keep them. An
earlier NeuroWatch version leaves the folder as it is.
