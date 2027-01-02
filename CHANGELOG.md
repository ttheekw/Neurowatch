# Changelog

What changed in each NeuroWatch release, newest first. The release workflow
publishes each version's section as its release notes, so every version needs one
before it is tagged (`scripts/release_notes.py`). Earlier releases are listed on
the [releases page](https://github.com/ttheekw/Neurowatch/releases).

## 0.3.4 (2027-01-02)

- **Cameras that announce a wrong packet number are recorded and heard at once.** A
  camera says at the start of a connection which packet comes first. Some say a wrong
  number, and their sound or picture could be missing for many minutes. Over TCP
  NeuroWatch now uses the number of the first packet that arrives.
- **Windows: right-click menus show over full screen through remote control programs.**
  With the video wall in full screen the menu could open and not be visible to programs
  like RustDesk. Full screen windows are now one pixel taller than the screen, the main
  one and the extra ones.
- **PTZ: a simpler window for saved views.** Each view has its own row: click its name to
  go there, **Update** to save where the camera points now, or **Delete**. One box saves a
  new view. A camera that cannot be moved says why instead of showing buttons that do
  nothing.
- **PTZ: saved views are checked with the camera.** When a camera stores a new view over
  another one, the PTZ window names the one it replaced, in a warning that stays until you
  close it. When it stores a view's name and refuses the position, the window says so;
  before it showed "HTTP 500".
- **PTZ: the desktop shows views saved elsewhere,** for example in a browser, when you
  open **Saved views** or come back to the PTZ window.
- **Docker: NeuroWatch Motion and Detect have their own images.** The Compose file starts
  them beside the recorder; press **Enable** on the Plugins page and approve each once.
- **Docker: smaller images.** The installer package and the install logs are no longer
  kept inside the image.

## 0.3.3 (2027-01-01)

- **Windows: NeuroWatch opens after a new install.** With **Start recording when
  Windows starts** ticked, the folder for its logs and recording index could belong to
  Windows' administrators only, and the app stopped with "Permission denied". An install
  that has this keeps the folder: uninstall NeuroWatch, delete
  `%LOCALAPPDATA%\Neurowatch`, and install this version.
- **Windows: a desktop alert check no longer fails now and then** while the app starts.

## 0.3.2 (2027-01-01)

- **Windows: uninstalling removes everything.** The tray icon and an open NeuroWatch
  window are closed first; before, the icon stayed and kept some program files in place.
  Your settings and recordings are still kept.
- **Windows: recording goes on until you confirm the uninstall.** Answering No no longer
  leaves the cameras unrecorded.

## 0.3.1 (2027-01-01)

- **Two people pressing Talk at the same moment** no longer both reach the camera's
  speaker: the first one talks, and the other is told at once that someone else is
  talking. Letting go while the camera is still connecting now ends the attempt.

## 0.3.0 (2026-12-31)

- **See what takes disk space, and clear the old part of it.** **Settings → Disk Space**
  (and the recorder's settings on the web) lists recordings, events, pictures, plugin
  drawings, exported clips and logs, largest first. Choose an age, from one month to ten
  years, and delete what is older. Recordings, bookmarks that keep their footage and the
  last 24 hours always stay.
- **Windows stay usable with many cameras.** Editing a user's cameras no longer pushes
  **Save** off the screen: the cameras scroll in a list you can search, the chosen ones
  first. Alert rules use the same list, and **Camera security** shows 24 cameras at a time.
- **The controls of the tile you click are under the camera list**: move and zoom,
  saved views, sound and Talk; Play and Stop for a SMARTV. With the panels hidden, and in
  extra windows, they appear over the video while you move the mouse. The PTZ window is
  still there for saving and renaming views.
- **PTZ opens at once.** NeuroWatch asks each camera what it can do shortly after it
  starts, and shows the controls only on cameras that can move.
- **Talk works on more cameras, and you can choose how it sounds.** Some cameras list
  G.711 sound but stay silent with it: NeuroWatch now sends what the camera's own
  microphone uses, when its speaker takes that. Edit a camera → **Talk** lets you play a
  test sound and choose the format yourself, and the connection: together with the video,
  for cameras that take sound only that way, or as some Reolink doorbells need it.
- **The Talk button is hidden on cameras without a speaker**, in the app and on the web.
  NeuroWatch asks each camera once, in the background.
- **Talk no longer fails now and then on some EZVIZ cameras**, and it says you are talking
  only once the camera takes the sound.
- **Live view starts sooner when a camera stays silent.** Some cameras now and then accept
  a connection and send no video. NeuroWatch now asks again after 5 seconds, then 10, instead
  of 20 each time. Recording keeps its longer wait.
- **Sound on the sub stream.** Some cameras announce sound on their sub stream but send
  none. The web's live view now plays the main stream's sound then.
- **A plugin can run only at chosen times.** Motion 0.5.0 and Detect 0.4.0 have **When
  it runs** in each camera's plugin settings: a week you paint, like the recording
  schedule. Outside those times the camera shows "Paused until 22:00".
- **Give a new Hikvision or EZVIZ camera its first password.** Search Network marks a
  camera without one "Not activated"; select it, press **Set First Password…** and choose
  one. For other makes the window shows the steps: the code on the label, the camera's web
  page, or its maker's tool.
- **Detect 0.4.0 follows moving objects by their speed**, so a car seen every few
  seconds by a large model is one object and gets its event. **One sighting is enough
  at** (off by default) accepts a single very sure sighting of a car seen only once.
- **A plugin with a large model says how slow it is**: "1 picture every 4 seconds"
  instead of "0 pictures a second".
- **A warning when a plugin can't keep up**: set the fewest pictures a second a
  camera must be analysed at (Motion and Detect, "Warn below"). Under it the
  Plugins page shows the camera as Slow, with why.
- **A SMARTV you play in its tile goes on while another page is shown**, so its page
  comes back with every camera there. Before, they appeared one by one each time.
- **With a slow plugin, a camera with drawings on shows only the pictures it
  analysed**, on the video wall, in the plugin's settings and on the web: before, live
  video played in between. While the first one is on its way you see a still.
- **Watching on the web needs a paired browser.** Your recorder now starts live view,
  SMARTV, playback, Talk and clip exports only when a browser or phone paired with it
  asks, with a signed request NeuroWatch Cloud can pass on but not make. Your account
  password alone no longer opens a camera. Pair each browser and phone once:
  **Settings → Cloud → Create pairing code**, or `neurowatch cloud pair` on a recorder
  without a screen. The video itself is encrypted on the way but not end to end
  ([docs/encryption.md](docs/encryption.md)).
- **Camera tile pictures and diagnostics on the web are encrypted for your browser.**
  The recorder no longer uploads them: a paired browser asks, and NeuroWatch Cloud
  passes on what it cannot open. The cloud gets a short health summary instead.
- **An owner approves the Cloud Backup key and hosted plugins** in a paired browser.
  The recorder encrypts backups only to that key, and gives a plugin NeuroWatch hosts
  only the cameras you approved. NeuroWatch Cloud alone can change neither.
- **Windows: NeuroWatch tells you when disk defragmentation can disturb recording.**
  While Windows' **Optimize Drives** defragments a recording drive's hard disk,
  Events shows a **Recording problem** that explains why recording can stall and
  how to keep defragmentation off that drive. It ends when defragmentation stops.
  When defragmentation is only scheduled, **System Health** shows a note instead.
  SSDs and network shares are left out.
- **Linux: NeuroWatch tells you when disk maintenance can disturb recording.**
  While a software RAID check or rebuild, a ZFS or btrfs scrub, a defragmenter,
  or a long `fstrim` or `updatedb` run works on a recording drive, Events shows a
  **Recording problem** that says what is running and what to change, and it ends
  when the job stops. A quick trim or index run is not reported. When such a job is
  only scheduled by a systemd timer, **System Health** shows a note instead.
- **Licenses replace the separate Unlimited download.** There is one NeuroWatch
  for everyone: up to 16 cameras free forever, and licenses for 32 to 256 cameras
  (**Settings → License**, [docs/licensing.md](docs/licensing.md)). A recorder that
  already has more cameras keeps every one of them recording; only adding more
  needs a license. A free 30-day trial of a tier is available. After a trial ends,
  every camera keeps recording for 14 more days, with warnings in the app and
  through your alerts; then the cameras you added over your limit stop until you
  add a license. Their settings and recordings are kept, and the recordings stay
  viewable in Playback. Cameras you had before your first trial never stop.
- **A SMARTV can be a tile on the video wall, in any window** (**Show as a
  tile** when adding or editing it). Double-click it to open it large. Drag one to another window, or
  right-click it and choose **Move to**; it takes a free place or swaps with the
  camera there. Moving a page takes its SMARTV along, and the cameras can leave
  the main window to a SMARTV alone. Each window can have one
  open large. It is back in its window after a restart, and closing the window
  returns it to the main window.
- **Play a SMARTV in its tile:** right-click it on the video wall and choose **Play**.
  **Stop** brings the logo back, and until you choose Play it uses no CPU. It pauses
  while its page or window is hidden and still plays after a restart. If somebody
  also watches it over restreaming or on the web, all share one picture.
- **A SMARTV open large moves its cameras smoothly,** and you choose what it shows:
  **Settings → Video Wall → SMARTV opened large**. **Camera tiles** (the default)
  shows each camera in the app, also while the SMARTV plays in its tile. **One
  video** shows the single picture the recorder makes, only while it is open.
- **Edit Camera: the Detection tab is now called Plugins & Events,** with the boxes
  **Plugins** and **Camera's own events**. The fields of the Camera tab line up, and
  the empty gaps between them are gone.
- **Hide the camera names in a SMARTV:** edit it and set **Camera names in the video** to
  **Hide**, in the app or on the web. It applies wherever that video plays, and to
  its camera tiles when it is opened large in the app. Stitched and
  Motion Views have it too.
- **New events are easy to notice.** The **Events** tab shows how many are new in an
  orange badge, until you open it. Events from before the app or the computer restarted
  count too.
- **Events: the Detection tag now says No alert,** because that is what it means: the
  event is recorded and listed, and no alert is sent for it. Choose what sends alerts in
  the plugin's settings for the camera (**Alerts for**).
- **Search recordings for motion shows its picture in colour,** and sharper, so it is
  easier to see where to draw the area. The search is unchanged.
- **Playback lists more cameras:** the start and end times sit beside their labels, and
  the time zone note is no longer cut off in a low window.
- **Light theme:** no more white lines between the tiles of the video wall.
- **Windows show all of their text.** Alert rules, the audit log and the days of
  footage kept (Settings → Recording) no longer cut text off or scroll sideways,
  fields line up in the account, plugin and Fix IP windows, long camera names end in
  "…" with the full name in a tooltip, and the arrows of lists, menus and calendars
  can be seen in the light theme.
- **Search recordings for motion has a clearer window.** The camera and times are in
  one row, the picture is large with the changes found beside it, and progress shows
  only while it works.
- **Fixed: that window and Users & Permissions opened too small on Wayland desktops.**
- **A SMARTV you play keeps its own frame rate.** In a player or on the web it no
  longer slows down when the video wall shows its cameras at a lower rate, as a
  wall of more than 16 tiles does. The same goes for Stitched and Motion Views.
- **SMARTV open large is smooth with more than 16 cameras.** All its cameras now
  use the frame rate for up to 16 tiles, not only the enlarged ones.
- **Fixed: a camera shown in two windows no longer slows down in one of them.** The
  window that asked last used to set the frame rate for both.
- **Fixed: the grid you pick is kept when one tile is open large.** Picking a
  grid now closes the large view first. Before, closing it brought the old grid
  back.
- **Fixed: Open Full-Screen in the camera list, for a camera in an extra window.**
  It opens there, large and full screen. Before, the main window went full screen
  without it.
- **Fixed: double-clicking a large tile only closes it.** Before, the second click
  could open the camera underneath, or the Add Camera window.
- **Fixed: tiles no longer overlap when a large grid is in a small window**, and the
  buttons at the top of a narrow extra window stay readable and clickable.
- **Talk works with more cameras and doorbells.** Speakers that take AAC sound
  can now be talked to from the desktop and the portal. When a camera offers
  several sound formats, the best one is used automatically, and the Talk window
  shows which. A camera whose speaker takes only a format NeuroWatch cannot send
  is refused with a message naming it.
- **Restreaming: watch your cameras in VLC, on a TV or on a dashboard.** ≡ menu →
  **Restreaming** turns on a built-in RTSP server and lists an address to copy
  for every camera (main and sub stream). Camera streams are passed on as they
  are, without re-encoding. A stream NeuroWatch already has open is shared; one
  it does not have open (a sub stream, for instance) is opened while a player
  watches it. A USB camera can be restreamed only while it is being recorded.
  Choose the port, the host name put in the addresses, and an optional user name
  and password. The page shows how many players watch each stream. Off until you
  turn it on; only administrators can change it, and everyone can copy the
  addresses. On Windows, the firewall may ask once to allow NeuroWatch on your
  network when you turn it on.
- **Combined streams: several cameras in one picture, as many as you need.**
  **Add Combined Stream** on the Restreaming page makes one: choose its type
  (**Stitched View**: the cameras in one grid; **Motion View**: only cameras with
  recent motion; **SMARTV**: every camera, zooming in on those with motion or
  object detection, up to four at a time), its cameras, and add it. The name,
  address and login are filled in and can be changed, as can the size, video
  format and frame rate. Up to 32 streams of up to 36 cameras each, every one
  with its own address and, if you like, its own login, which opens only that
  stream. A stream runs only while a player watches it; several watched at once
  use more CPU. Recording and viewing start first: combined streams are loaded
  afterwards, each on its own, and each shows whether it is loading, ready,
  running or has an error.
- **Fixed: "Camera offline" for a camera that was only still connecting** when
  NeuroWatch started. A camera now has a minute to answer after a start before it
  is reported; one that has answered is reported as quickly as before.
- **Fixed: a healthy recorder with very many cameras could restart itself.** The
  check for a recorder that is stuck could mistake its own regular work for being
  stuck. One that really is stuck still restarts after two minutes.
- **Fixed: an event's clip showed the time now** in the picture's corner instead
  of the time it was recorded.
- **Choose the video format of a combined stream**: Automatic, H.264, H.265 or
  VP8. H.264 and H.265 need a hardware encoder; formats this computer cannot
  encode are greyed out. Automatic works as before, and a camera's own address
  still passes on what the camera sends.
- **Combined streams look better and work less.** Motion View without motion and
  cameras without a picture show a quiet NeuroWatch screen, names are drawn
  smoothly, and shrunk pictures no longer have jagged edges. Pictures a view does
  not need are dropped before they are scaled.
- **Restreaming with many cameras.** The page lists 15 cameras' addresses at a
  time, with a search field; with 256 cameras it opened after about nine seconds,
  now in well under one. Combined streams are listed six at a time. Cameras for
  one can be found by name and ticked together, **Ticked Only** lists just those
  chosen, and with more than 36 cameras you start with none ticked. The page says **Not saved yet** until you press Save, and that
  the addresses do not work while restreaming is off.
- **Diagnostics shows restreaming**: who is watching, which streams are passed on
  as the camera sends them, and which are decoded and encoded for a combined stream.
- **Fixed: checking a plugin for an update** could name the previous release for a
  moment ("Update to 0.2.3") when a newer one had just been found.
- **Turn on a Reolink or EZVIZ camera's RTSP from Add Camera.** When **Load
  Streams** finds no RTSP port on a Reolink or EZVIZ camera, one button signs
  in to it on your network and turns on only its local RTSP (and, on Reolink,
  ONVIF), after you confirm. Then the streams load by themselves. Wrong passwords count in the same two-try limit as the stream
  checks, so the camera does not lock you out.
- **See each step while Load Streams checks a camera**: reaching it,
  identifying the maker, ONVIF, the RTSP port and stream addresses. A step
  that fails says what to do next.
- **Brand help in Add Camera.** Pick or detect the camera's maker to see which
  password it uses (for example the EZVIZ verification code, or the Tapo
  Camera Account), how to turn its RTSP on, and whether it might not be
  supported.
- **Audio and PTZ are shown for the main stream** after Load Streams.
- **Fixed: a camera picked in Search Network without ONVIF** now has its
  streams looked for at the usual RTSP addresses. ONVIF is also tried on port
  2020 (TP-Link Tapo), and two more Hikvision and EZVIZ stream addresses are
  tried.
- **Cameras on the wrong subnet are found, and can be moved.** Search Network
  now also finds Hikvision / Annke / EZVIZ, Dahua / Amcrest / Lorex IP / Imou
  and Xiongmai / XMeye / iCSee cameras (and ONVIF cameras that answer) that
  sit on another subnet, such as a factory 192.0.0.64 or a 169.254.x.x
  address. They show a **Wrong subnet** badge with their MAC address. For
  Hikvision- and Xiongmai-family cameras, **Fix IP** gives the camera an
  address on the recorder's network with its admin password, after you
  confirm, then searches again so you can add it. Dahua-family cameras are
  found only. More brands will be added over time.
- **A camera whose IP address changed is found again.** When a camera stops
  answering, NeuroWatch looks for the same camera (its serial number or MAC
  address) at another address on your network and asks you to confirm the move;
  every setting and recording stays with the camera. **Find Camera…** looks at
  once. **Auto-follow IP address changes** in Edit Camera does it without asking
  (off by default). Two cameras that exchanged addresses are reported in Events.
- **Test My System: did every camera record?** ≡ menu → **Test My System…**
  compares each camera's recording schedule with what is on disk, opens its latest
  recording, and looks at the recording drives, alert delivery and the cameras'
  clocks. Settings → Recording Proof can send the result every day through
  your alert channels, in the same words (off by default).
  The answer is in plain words, judged by how much was missed, with a bar of
  recorded and missed times for each camera; exact times are behind **Details**.
- **The recorder's checks in the web portal.** A recorder's Health page shows
  how each camera is doing, picture health and recording gaps to everyone who may see its
  cameras, and to its managers also Test My System, the days of footage kept and,
  on the Events page, why an event alerted or did not. Managers can snooze a
  camera's alerts there. The settings and the camera security check stay in the
  app. Shown only for a browser paired with the recorder.
- **Camera security check.** ≡ menu → **Diagnostics** → **Camera security**
  (administrators only) checks each camera for a default, empty or short saved
  password, video or control without encryption, a certificate that changed, a
  firmware version that changed, and a public internet address, and says what to
  do about each. Passwords are compared with a list on this computer; nothing is
  tried on the cameras. It cannot see port forwarding on your router.
- **Diagnostics in plain words.** The page opens with one sentence on your
  cameras and one on this computer. Each camera says how it is doing (Working
  well, Could be better, Needs a look, Not connected), what is wrong, what that
  means for you and what to do. **Details** on a camera shows its streams and
  measurements, and **Technical Details** at the top the recorder's processor,
  memory, network, decoder and restreaming figures. Cameras that need attention
  come first; with more than 8 there is a search box and filters, and the list
  is shown 24 cameras at a time.
- **Stream health check for each camera.** Diagnostics → **Cameras** judges
  each camera from its keyframe interval, frame rate, bitrate, audio and
  reconnects, and gives advice: a keyframe interval
  that is too long, an unsteady frame rate, bitrate swings, timestamp jumps,
  frequent reconnects, skipped frames, sound that recordings cannot keep, and
  a grid decoding a 4K main stream when a substream is available. It is worked out from the video already arriving: no
  extra decoding and no extra camera connections.
  **Optimization suggestions** are listed apart from the problems and never
  change the verdict: 10–15 fps instead of 25–30 fps on the main stream or
  substream, H.265 instead of H.264 for a large or fast stream (once you have
  checked that your computers and browsers can decode it), a lower bitrate cap
  with VBR for a very large bitrate, and keyframes 1–2 seconds apart instead of
  more often. Each comes with a rough estimate of the storage (or, on a
  substream, bandwidth) it would save, and the extra days of recordings a
  camera with its own size limit would keep. Cameras with privacy masks and USB
  cameras, whose video NeuroWatch encodes itself, are only told about the frame
  rate. **Dismiss** hides a suggestion on that camera, for example one kept at
  30 fps on purpose for license plates; **Restore dismissed** brings them back.
- **Why did (or didn't) this alert?** Select an event on the Events tab and
  click **Why?** to see which rule sent its alert, or what kept it back: a rule
  turned off, another camera, outside its hours, its quiet time, a snooze or
  an ignored spot.
- **Snooze a camera's alerts for an hour** with **Snooze 1h** on an alert in
  the window or on an event. **Unsnooze** ends it, on the event or in Alert
  Notifications → **Snoozed & ignored**. Only motion and detection alerts are
  held back: a camera going offline, being covered or not recording still
  alerts, and so do emails set up in the web portal. Recording and events go on
  as before.
- **"This was nothing."** On an event with a location box, this offers to
  stop alerts for that kind of object in that spot. Nothing is saved until you
  confirm, a spot covers at most 30% of the picture, and something much larger
  than the spot still alerts. Saved spots are listed (and removed) in Alert Notifications →
  **Snoozed & ignored**. Recording and events are not affected.
- **Recording gaps on the playback timeline.** Hatched blocks show where
  nothing was recorded, and hovering one says when, for how long and why:
  camera offline, drive missing, recording failed, stopped unexpectedly (a power
  cut, crash or forced stop), recorder stopped, schedule off, no longer kept, or
  not recorded. A pill under the timeline shows the
  share of each day that was recorded (today counts only its hours so far),
  and each camera's row shows its own. Recordings deleted to make
  room are not counted as missed. If the causes cannot be read
  (for example from an older recorder), the gaps still show as **Not
  recorded** and playback works as before.
- **Evidence packs.** **Evidence Pack…** in the Export Video window, beside an
  event's **Export Clip…** and on bookmarks saves an incident from up to 16
  cameras as one folder or `.zip`: a clip per camera, a contact sheet, a
  summary with each camera's gaps, events and clock offset, and one signed
  manifest for all of it. Choose **Original video** (as recorded, the default) or
  **Play anywhere** (H.264), and whether to burn in the timestamp. It runs in the background with
  progress and **Cancel**. **Verify Export…**, `nw-backend --verify-export` and
  `scripts/verify_export.py` check a pack folder or `.zip`; single exports'
  manifests are unchanged. See [Evidence packs](docs/signed-exports.md#evidence-packs).
- **Camera picture health.** NeuroWatch now and then compares each camera's
  picture with a reference picture, and warns when a camera may be covered,
  blinded, partly blocked, moved, out of focus or stuck in night mode, as a
  Tampering event. Right-click a camera and choose **Picture Health…** to see
  the before and after pictures, check now, or confirm the view. It only uses
  pictures the recorder already has, so it never adds a camera connection.
  Off until you turn it on in Settings → General → **Camera picture checks**. See
  [Camera picture health](docs/picture-health.md).
- **How many days you keep.** Settings → Recording → **Retention** shows the
  oldest footage, about how many days are kept, how much is recorded a day, when
  the drive fills and how many days fit at this rate, for the whole recorder and
  for each camera. Set a target (**Keep at least**, for all cameras or one) to be
  warned when retention falls short, with the measured reasons (more recorded a
  day, a new camera, other files on the drive, kept bookmarks). A shortfall is
  also a "Recording problem" event, at most once a day. Cleanup does not change.
- **Fixed: the app froze for a moment with many cameras** at startup and
  whenever many cameras connected or disconnected together.
- **Opening a window holds up the video wall for less time.** Settings builds
  the page you see and adds the others while the video plays on, Diagnostics
  fills in a few cameras at a time, and saving a camera no longer builds the
  whole camera list again.
- **Fixed: the video wall stopped for a second or more after saving Settings**
  with many cameras. The window is restyled only when the theme changes.
- **Users & permissions, Restreaming and Diagnostics match the rest of the app.**
  Users & permissions has a side menu like Settings, in place of tabs that did
  not fit. Restreaming has cards and visible fields, uses the width of a large
  window, and keeps **Save** in view. Diagnostics follows the light theme, where
  parts of it could not be read.
- **Fixed: the Alert rule window was cut off at the right**, and the status bar
  had a white strip in the light theme.
- **Hide the label on each camera.** Settings → Video Wall → **Show time, codec
  and frame rate on each camera** (on by default) turns off the dark label at
  the bottom of live cameras, in every window. Playback keeps its label.
- **Fixed: the time, codec and frame rate label on the video wall** went back to
  `-- fps` and changed size each time the wall moved to another page.
- **Fixed: "not approved automatically" stayed on the Plugins page** after you
  reviewed and approved the plugin yourself.
- **Fixed: plugin settings flickered** when a section was opened or closed.
- **Fixed: events without a picture.** When several detections started close
  together, only the first two got a saved picture. The others now wait their
  turn, and a picture that fails is tried again.
- **Fixed: saved detection boxes in Playback raised an error** on every
  picture, and other cameras' boxes were not updated.
- **Fixed: the app crashed as it closed** after the Plugins page had shown a
  camera's live picture.
- **Unexpected errors in the app are now written to its log file.**
- **Detection settings are easier to use.** A camera's plugin settings start
  with what to detect and where. Only the kinds in use are listed, each with
  its confidence and an **Alert** switch on one row; search or **Show all** for
  the others. Everything else is in closed sections that say what you changed.
  Needs NeuroWatch Detect and Motion versions with the new layout; older ones
  keep their order.
- **Opening a closed section scrolls it into view**, as does **Fine-tune**.
  Sections look new, say what is inside, and on/off settings are switches.
- **Plugin settings are easier to read.** Inputs are lighter than
  the card they are on, and lists have no box of their own, in place of black
  boxes inside grey ones.
- **Each watched area can have its own confidence**, beside its box sizes and
  the time something must stay, all in view for the chosen area. Needs a new
  NeuroWatch Detect.
- **Use your own detection models, several at once.** **Plugins** → **NeuroWatch
  Detect** → **Models** → **Add Model…** takes an ONNX model (YOLOX, YOLOv5 to
  v12, YOLO26). NeuroWatch Detect checks it and loads it while it runs, and the
  list says whether each model is ready or why it can't be used. Each camera
  chooses its models in its settings. Models are added only on the computer the
  plugin runs on (there also with `nw-detect models add FILE`). Needs a new
  NeuroWatch Detect.
- **Tune Detection… moved** from the Events page to a camera's NeuroWatch
  Detect settings (**Plugins** → the camera → **Settings**), where the limits it
  helps you choose are.
- **Plugins have one name everywhere.** NeuroWatch Detect and Motion were
  listed as "Object detection" and "Motion detection" in some places (their
  new versions fix it; Home Assistant shows the new name too).
- **The scroll wheel no longer changes an area's numbers** the pointer passes
  over.
- **Set up detection from the camera itself.** **Edit Camera** → **Detection**
  lists the camera's plugins with what each is doing and a **Settings…**
  button, and offers connected plugins the camera does not use yet.
- **The clip of a chosen event is no longer tiny.** The Events tab and
  Playback's event list give it about half the window, and it keeps its shape.
- **Windows: a recorder started before sign-in takes only its own cloud key.**
  When you sign in, the window or tray icon hands NeuroWatch Cloud's key to a
  recorder started by **Record from boot**. The recorder now checks that the
  key is its own, against the key's public half that it saves
  (`cloud-node/node.pub`) whenever it opens the key itself, and refuses any
  other key, so it keeps waiting for the right one. A recorder started from
  boot may never open its key itself, for example after an update that
  turned on **Record from boot**. If that file is missing, the window or tray
  icon creates it from the key it unlocks in your session, before handing the
  key over, and never replaces one that is there. See
  [Recording before sign-in on Windows](README.md#recording-before-sign-in-on-windows).
- **What happens together on a camera is one item, with one alert.** Two
  people and a car on the driveway, with the motion around them, show in
  **Events** (desktop and portal) as one item naming them all, with one
  picture; it plays and exports as one clip from its first start to its last
  end. Events that overlap or start within 15 seconds of each other on one
  camera join, for up to 5 minutes. **Each event** at the top of the list shows
  every event on its own, and each event is still stored, kept and filterable
  as before. An alert about a camera's activity still goes out at once; what else
  that camera sees in the next 3 seconds follows as one alert ("Person, Car ·
  Driveway") instead of one each, and a rule does not repeat something it
  already said while the camera's item goes on; something new still alerts.
- **Record to several drives.** **Settings → Recording → More Drives** adds
  drives beside the storage path, and cameras are spread over them so they fill
  evenly instead of one after the other; a bigger drive takes more. If a drive
  goes missing, turns read-only or is full, its cameras record on the others,
  and a missing drive raises a **Recording storage missing** event that names
  it. Also in the web portal's recorder settings and as `neurowatch storage add`
  and `neurowatch storage remove`. With one drive nothing changes.
- **Event pictures can show the object's box, or be cropped to the object.**
  **Settings → Recording → Event pictures** draws the box a plugin such as
  NeuroWatch Detect found on the saved picture, and can crop the picture to
  the object with some space around it, so alerts, Home Assistant and the web
  portal show it too. Both are off by default; privacy masks stay blacked out.
  A plugin that says which picture each score was measured on now gets the
  picture of the event's highest score instead of its first moment (the
  analytics protocol's `event.update` takes the picture's `seq`). Also in the
  web portal's recorder settings.
- **The Plugins page says where a plugin's detection runs and how fast**, for
  example "Detection: CPU · 40 ms/picture", when the plugin reports it. It also
  shows this when the plugin uses NeuroWatch's own decoded pictures.
- **Fixed: NeuroWatch did not open on newer Linux systems in an X11 session.**
  On Ubuntu 24.04 and 26.04, Debian 13, Fedora and Arch with the Mesa graphics
  drivers it stopped at start with "Could not initialize GLX", and in a Wayland
  session its window ran without OpenGL. The packages brought older C++ and X11
  libraries than those drivers need; NeuroWatch now uses the system's. Every
  release is now checked by opening its window on each supported system.
- **Fixed: passwords and tokens written into a camera's address were shown.**
  A value such as `?password=…`, `&token=…` or `&api_key=…` in a stream or
  ONVIF address now reads `REDACTED` in the desktop app, the `neurowatch`
  commands, the web portal and the audit log; other parameters such as
  `channel=1` stay as they are. Leave it as it is when you edit the camera to
  keep the saved value, or type a new one in its place. The saved address,
  and what is recorded and watched, do not change.
- **Fixed: the tray icon did not start with the window** on Linux systems without
  their own copies of some libraries NeuroWatch brings.
- **Fixed: ≡ → Getting Started did nothing in fullscreen.** It now opens the
  checklist there too.
- **Fixed: the audit log said "Signed in" for a two-step sign-in before its
  code was given.** A two-step sign-in is now recorded once, when its code is
  checked, for local, directory and single sign-on users alike; a wrong or late
  code is recorded as a failed sign-in of that user, and a sign-in left without
  its code leaves no entry.
- **Fixed: checking that a recording folder can be written could overwrite a
  file.** To check a folder, NeuroWatch wrote and deleted a test file with a
  fixed name, so a file already there with that name was emptied and deleted,
  and a link with that name was followed to the file it points to. The test
  file now always gets a new random name, nothing already in the folder is
  opened or deleted, and only NeuroWatch's own test file is removed.
- **Fixed: looking for USB cameras could leave stuck work behind** when a
  camera driver did not answer: each new look, for example each time the
  camera dialog opened, left one more behind, and stopping NeuroWatch waited
  for them. Now only one look runs at a time, the next one starts once it
  ends, and stopping NeuroWatch no longer waits for it.
- Packages for Chocolatey, the Snap Store, Flathub and the TrueNAS apps catalog
  are ready in `packaging/`. They are not in those stores yet.
- **Single sign-on with SAML 2.0.** People can sign in to the desktop app in
  their web browser with their organization's SAML 2.0 identity provider,
  such as Microsoft Entra ID, Okta, Keycloak, AD FS or Shibboleth: **Sign in
  with** the IdP on the sign-in card opens its page, and the card goes on by
  itself when they are done (or **Cancel** stops it). Their groups (a
  configurable attribute, for example Entra ID's groups claim) decide their
  role and cameras, the highest role winning; users in no mapped group are
  refused. Set it up on the new **SAML 2.0** page of **≡ → Users &
  Permissions…**: import the IdP's metadata from its address or paste it,
  copy this recorder's entity ID, ACS address or SP metadata for the IdP, and
  use **Test Settings** to check the certificates and the metadata. It is off
  by default. NeuroWatch sends an `AuthnRequest` and receives the answer on a
  `127.0.0.1` address (with an optional fixed port); every response's XML
  signature is checked against the configured IdP certificates only (RSA or
  ECDSA with SHA-256 or stronger; SHA-1 is refused), as are its issuer,
  audience, recipient, request ID and times, with document types and
  signature wrapping refused and each assertion accepted once. When the
  assertion shows the IdP's own MFA, NeuroWatch's two-step code is not asked
  (unless you choose otherwise). Sessions end at the IdP's session end or
  after a longest session you set. Local accounts keep working beside it, and
  at least one local admin is required. Sign-ins, settings changes (with what
  changed) and ended sessions are in the audit log. See
  [Single sign-on (SAML 2.0)](docs/saml-sign-in.md).
- **Single sign-on with OpenID Connect.** People can sign in to the desktop
  app in their web browser with their organization's identity provider, such
  as Microsoft Entra ID, Okta, Keycloak or Google: **Sign in with** the
  provider on the sign-in card opens the provider's page, and the card goes
  on by itself when they are done (or **Cancel** stops it). Their groups (a
  configurable claim, from the ID token or UserInfo) decide their role and
  cameras, the highest role winning; users in no mapped group are refused.
  Set it up on the new **Single sign-on (OIDC)** page of **≡ → Users &
  Permissions…**, with **Test Connection** to read the provider's settings and
  keys. It is off by default. The sign-in uses the authorization code flow
  with PKCE and a `127.0.0.1` redirect; every ID token's signature, issuer,
  audience, nonce and times are checked; the provider is reached over HTTPS
  only, with an optional CA certificate or certificate fingerprint; a client
  secret is stored encrypted and never shown again; and tokens are kept in
  memory only. When the provider shows its own MFA, NeuroWatch's two-step
  code is not asked (unless you choose otherwise). Signed-in users are checked
  with the provider again every 15 minutes: revoked or no longer mapped users
  are signed out, and role changes apply to open sessions. Local accounts keep
  working beside it, and at least one local admin is required. Sign-ins,
  settings changes and ended sessions are in the audit log. See
  [Single sign-on](docs/oidc-sign-in.md).
- **Sign in with LDAP or Active Directory.** People can sign in to the
  desktop app with their organization's directory account; their directory
  groups decide their role (viewer, operator or admin) and cameras, the
  highest role winning. Nobody needs an account on the recorder first. Set it
  up on the new **Directory (LDAP / Active Directory)** page of **≡ → Users &
  Permissions…**, with **Test Connection** to check the settings and see the
  role a user would get. It is off by default, and with it off nothing about
  sign-in changes. Local accounts keep working beside it (**Use a local
  account** on the sign-in card), and at least one local admin is required so
  you can always sign in when the directory cannot be reached. The connection
  is encrypted (LDAPS or StartTLS, with an optional CA certificate or
  certificate fingerprint) unless plain LDAP is explicitly allowed, and the
  service account's password is stored encrypted and never shown again.
  Directory users can use NeuroWatch's two-step sign-in, unless you choose to
  trust the directory's own MFA. Signed-in directory users are checked again
  every 15 minutes (configurable): turned-off, deleted or no longer mapped
  users are signed out, role changes apply to open sessions, and if the
  directory stays unreachable their sessions end after three missed checks.
  Directory sign-ins, settings changes and ended sessions are in the audit
  log. See [Directory sign-in](docs/directory-sign-in.md).
- **Floor plans: zoom, camera size and direction.** Zoom in on a plan with the
  mouse wheel, a pinch or its buttons, and drag it to move around. **Place
  cameras** has a **Camera size** for each plan, kept with the plan, so a large
  site and a small room both look right in every app. A camera's direction now
  shows as two lines around what it looks at: click the camera and drag its
  round handle to turn it to any angle. See [Floor plans](docs/floor-plans.md).
- **AI assistant on this computer.** `neurowatch mcp` is a local assistant
  server for AI apps (MCP clients) on the recorder's computer, speaking MCP
  over standard input and output, with tools for cameras, camera search,
  events, pictures and alert rules. It is off by default: a local
  administrator turns it on with `neurowatch mcp enable` or in **Settings →
  Cloud → AI assistant on this computer**, choosing whether it may only view
  or also manage cameras and alert rules, and whether it may see pictures.
  That approves a limited assistant device on the recorder, which checks
  every request against its policy; nothing goes through NeuroWatch Cloud.
  Changes that need a one-time confirmation from a trusted browser or phone
  (removing a camera, making a camera record or keep less, or removing,
  turning off or narrowing an alert rule) are refused there and done in the
  desktop app instead. `neurowatch mcp status`, `policy` and `disable` show,
  change and turn it off. It needs a recorder linked to NeuroWatch Cloud, as
  approved devices belong to the link.
- **Limited AI assistants.** An AI assistant (an MCP client) can be approved
  on the recorder's device list as its own device, with a policy saying
  which requests it may make (cameras, camera search, events, pictures,
  alert rules), whether it may see pictures and which cameras. Approvals
  last at most 30 days; a browser or phone of the user who approved it can
  renew it while their role is at least the assistant's, for at most 180
  days in all. The recorder checks every request against the policy,
  answers with only the fields an assistant may see (no stream addresses,
  logins, IP or MAC addresses, file paths or alert channel settings), limits
  how often it asks, and needs a one-time confirmation from a trusted
  browser or phone before an assistant removes a camera, makes a camera
  record less at any time of the week (switched off, events instead of
  continuous, a shorter schedule) or keep less (less padding around events,
  footage without events kept for a shorter time), or removes, turns off or
  narrows an alert rule in any way (fewer kinds, plugins, cameras, hours or
  channels, or a longer quiet time). Every request is in the audit
  log as **AI assistant (label) via NeuroWatch Cloud**, or **on this
  computer** for an assistant server using the protected local connection
  (`mcp.call`). Local administrators can add one and change its policy with
  `cloud.devices.add_assistant` and `cloud.devices.set_policy`;
  **Settings → Cloud** lists assistants with what they may ask for.
- Diagnostics sent to the portal now say which operating system the
  recorder runs on.
- Security: saved camera passwords are no longer sent back to the desktop app
  or to other local tools, including for administrators. Camera lists and the
  answers to adding or editing a camera say only whether a password is saved,
  and stream addresses come without any username or password in them, as on
  the web portal. **Edit Camera** keeps the saved password unless you type a
  new one, and clears it when you clear the username. **Test Connection** and
  **Load Streams** still work without typing it again, at the camera's saved
  address only: for another address, type the password again. An edit that
  moves a camera to another address asks for the password again too, so a
  saved password is never sent to a different device. Older cameras whose
  login is part of their stream address keep it when the address is edited
  on the same device.
- **Fixed: editing a camera from a local tool that left out its password
  removed it.** A saved password is now kept unless the edit sets a new one
  or clears the username.
- **Cloud Backup footage is encrypted on the recorder.** The recorder now
  writes each backed-up minute as an MP4 file (video, and sound when the plan
  includes it) and encrypts it as it is written, before it leaves, to the
  camera's public backup key that NeuroWatch Cloud puts in the backup ticket.
  The backup server stores only encrypted footage, and footage waiting while
  the backup server can't be reached is kept encrypted too. Nothing is ever
  sent unencrypted instead: a camera without a valid backup key is not backed
  up and says **No valid Cloud Backup key for this camera: set it up in the
  portal** (a Cloud Backup failed event follows if it lasts), and a backup
  server that does not take encrypted footage gets nothing (**The backup
  server needs an update.**). When a camera's key changes, the next file
  starts at the next keyframe under the new key, and the camera's backup
  status shows the old and new key fingerprints. The plan's frame rate is now
  checked on the recorder, before encrypting. Footage an earlier version kept
  unencrypted while the backup server was out of reach is deleted when the
  recorder starts, not sent, and reported as missing. Needs an up-to-date
  backup server. This is not end-to-end encryption: the recorder uses the key
  the cloud gives it. See
  [Encryption](docs/encryption.md#neurowatch-cloud).
- **The web portal's settings, camera management, event and plugin requests
  now work only from browsers and phones the recorder approved.** Each of
  these requests must now be signed by an approved browser or phone and
  encrypted for the recorder; the recorder refuses anything else, and takes
  who asks and their role (owner, admin or viewer) from its own list, never
  from NeuroWatch Cloud. Live viewing, playback, Talk, clip exports,
  diagnostics and thumbnails are not covered by this approval yet. A
  local administrator approves a browser with a one-time pairing code made at
  the recorder (valid for 10 minutes). In the desktop app, **Settings →
  Cloud** now shows the recorder's fingerprint and, while linked, an
  **Approved browsers and phones** section: choose the role (owner, admin or
  viewer; owner until there is one, then viewer) and browser or phone, press
  **Create pairing code**, and scan the QR code or enter the 16-character code
  shown with it, checking that the portal shows the same fingerprint. The
  section lists every approved device with its label, kind, role, user and
  whether it is active or expired, and can change a device's role, remove it,
  or reset the whole list (each asks first). If the list was rolled back or
  is damaged, a banner says that portal requests are paused until the list is
  reset, with a **Reset device list** button. On the command line,
  `neurowatch cloud status` adds the fingerprint and the approved devices,
  `neurowatch cloud pair [--role owner|admin|viewer] [--kind browser|phone]`
  prints a pairing code with its QR code in the terminal (`--cancel` ends it),
  `neurowatch cloud devices` lists the devices (`--reset --yes` resets the
  list), and `neurowatch cloud revoke DEVICE_ID` and `neurowatch cloud
  set-role DEVICE_ID ROLE` remove a device or change its role. Both use the
  local connection's `cloud.devices.*` methods (`pair_code`, `pair_cancel`,
  `list`, `revoke`, `set_role` and `reset`); `pair_code` now also returns the
  QR code as text for a terminal (`qr_terminal`).
  **After updating, the web portal cannot change settings, manage cameras or
  read events and plugins on this recorder until a browser is paired at the
  recorder once.** `cloud.status` now includes the recorder's `fingerprint`
  and a summary of its approved `devices`. The list is kept in the recorder
  database and checked against `devices.anchor` in the cloud link folder: if
  the database goes back (for example, an older copy is restored), these
  portal requests stop until the list is reset, and every browser is paired
  again. A reset also replaces the recorder's sealing key, so nothing sent
  before it can be used after it. Approvals, their expiry and the times the
  list records follow the recorder computer's own clock. Unlinking removes the
  list. Every change to it is in the audit log. See
  [Encryption in NeuroWatch](docs/encryption.md#neurowatch-cloud).
- **Device changes made in the portal while the recorder was offline now
  reach it.** The recorder fetches the approvals, removals and role changes
  NeuroWatch Cloud kept for it when it connects, when the portal says one is
  waiting, and about once a minute, checks each exactly as an online change
  (signed by an approved device, within what its role allows, or by the
  recovery key; the cloud's own changes may only remove a browser or phone
  or lower a role), and tells the portal which it accepted or refused.
  Signed changes are applied first, then the cloud's own, which wait while
  more signed changes may follow, so a removal by the cloud never comes
  before an older signed change. Each fetch and each answer carries the
  signed statement of the list (before and after the changes), so the
  portal notices a recorder whose disk was put back to an earlier copy and
  can send its removals again. Changes made for an earlier list, for
  example before a reset, are refused. Nothing is fetched while the list is
  rolled back or damaged. Each fetched change is in the audit log, marked
  `"queued"`.
- **New: Load Streams finds a camera's streams when ONVIF is off.** On the
  **Camera** tab, **Automatic** (formerly **Automatic (ONVIF)**) still asks the
  camera over ONVIF first; when ONVIF is off or does not answer, NeuroWatch
  now checks which ports answer RTSP and looks for the usual stream addresses
  of common camera makers (Hikvision, Dahua, Axis, Reolink, Uniview, TP-Link
  and others), then fills the main and grid stream lists with each stream's
  size and codec and shows the address chosen. It says what it is doing and can
  be stopped. So the camera does not lock the account, it sends the password
  at most twice in total, over ONVIF and RTSP together, until the camera
  accepts it, says where it was refused, and does not send the same password
  to that camera again for 10 minutes. Nothing is added until you press
  **Add Camera**. See
  [ONVIF support](docs/onvif.md#when-onvif-is-off-rtsp-stream-addresses).
- **New: saved wall layouts.** Save the whole wall under a name: the main wall
  (its grid, cameras, tile sizes, page and auto-scroll) and every extra window
  (its grid, cameras, page and place on screen). Switch back from the new
  **Layouts** menu in the toolbar (also in the strip of **Hide panels**) or with
  `Ctrl+1` … `Ctrl+9`, which do nothing while you type in a text field.
  Cameras that move keep their last picture while their video catches up, and
  nothing extra is decoded. Cameras added since a layout was saved take free
  places; removed ones are left out. Layouts are kept in `wall-layouts.json` next to
  `config.json`. With local accounts, operators and admins manage layouts.
- **New: bring alarms forward.** Optional, off until you turn it on in the
  **Layouts** menu. When an alarm input, intrusion, tampering or line crossing
  starts on a camera (choose the kinds, motion and plugin events included), that
  camera is shown alone in the window that shows it, and the window goes back
  about 30 seconds after the event ends. Any click or key in that window keeps
  what it shows. It never switches tabs, enters full screen or brings a window
  forward.
- **Set up motion and object detection with one click.** The **Plugins** page
  now shows NeuroWatch Motion and NeuroWatch Detect to administrators. **Install
  and Enable** downloads the plugin's latest release from GitHub, checks it
  against the checksums its release workflow signed, installs it for your
  account, starts it and adds it. A copy already installed gets **Enable**,
  which starts it if needed and adds it. NeuroWatch approves a plugin
  automatically only when every check passes: the plugin answers at its usual
  address on this computer, is run by your account from the Linux package's copy
  or the copy NeuroWatch installed (unchanged since), is at least the first
  version with signed releases, and asks for nothing more than it needs.
  Otherwise it is added and waits for you to approve it, with the reason. On
  Windows, a copy you installed with the plugin's own installer, or one whose
  program changed since NeuroWatch installed it, always waits for your
  approval when enabled. Its folder belongs to your account, so its location
  alone cannot confirm that the program is the official one. **Check for
  Update**, **Update** and **Uninstall…** are on the card for a copy NeuroWatch
  installed (on Windows, while its program still matches the one NeuroWatch
  installed). On Linux, **Reinstall** appears if its program changed since.
  Once you have plugins, the two show as a compact row at the top of the list.
  NeuroWatch goes online for this only when you click. Linux needs a systemd
  user session. Installing a plugin yourself and adding it with **Add Plugin…**
  works as before.
- **Unraid template.** `packaging/unraid/neurowatch.xml` runs the headless
  recorder on Unraid as `nobody:users`, with no Linux capabilities, host
  networking and two folders (settings and recordings); its WebUI link opens
  NeuroWatch Cloud. `packaging/unraid/README.md` explains how to add the
  template, link the recorder to NeuroWatch Cloud from the Unraid terminal and
  decode on an Intel or AMD graphics card.
- **Docker: the time zone follows `TZ`.** The container images now carry the
  time zone data, so `-e TZ=Asia/Tokyo` (or the time zone Unraid passes) sets
  the recorder's time zone: recording schedules, the dates of the recording
  folders, the names and time stamps of exported videos, the times in alert
  messages and the times its commands print. Before, the containers always ran
  on UTC. Without `TZ` they still do. A container that already passed `TZ`
  (as Unraid does) names new recording folders by the local date and runs its
  recording schedules on local time from this update on; recordings made so
  far stay where they are.
- **Choose the recorder's time zone in NeuroWatch.** The recorder can now
  have its own time zone, different from the computer's or the container's
  `TZ`: **Settings → General → Time zone** in the desktop app,
  `neurowatch timezone set Asia/Tokyo` on the command line (in Docker,
  `docker exec … neurowatch-docker timezone set Asia/Tokyo`), or the
  recorder's **Settings** in NeuroWatch Cloud (owners and admins).
  `neurowatch timezone` shows the time zone in use and
  `neurowatch timezone set system` (or **System default**) goes back to the
  computer's time zone or `TZ`, which stays the default. Only time zone names
  such as `Asia/Tokyo` are taken; UTC offsets such as `+09:00`, POSIX `TZ`
  rules and unknown names are refused and change nothing. The change applies
  at once, without a restart, to the dates of the recording folders,
  recording schedules, alert rule hours and alert messages, the archive's
  hours, exported clips' names and watermarks, and the times the desktop app
  and the commands show. Changing it near midnight moves new recordings to
  the day folder of the new zone's date; recordings already written keep
  their folders. A linked recorder now reports the time zone it uses (the
  setting, else `TZ` when it is a time zone name, as in Docker, else the
  computer's time zone) to NeuroWatch Cloud, so the times in email alerts and
  the day of the daily email allowance follow it, unless the recorder has its
  own **Time zone for email alerts** in the portal. The portal keeps showing
  times in your browser's time zone and names the recorder's. Changes are in
  the audit log.
- **The headless `cloud link` command** now says where to get an enrollment
  code in NeuroWatch Cloud's words: the **Recorders** page.
- **Fixed: a Windows update could stop recording and not start it again.** With
  **Record from boot** on, the installer could take a recorder that had already
  stopped for one still running, give up after 35 seconds and leave the cameras
  unrecorded. It now sees that the recorder has stopped. An update that is
  cancelled or fails also starts recording again.
- **Measure what your recordings take.** A new script,
  `scripts/measure_bitrate.py`, reports each camera's recorded bit rate, its
  95th percentile, the storage a day of continuous recording takes and what
  each calendar day actually took. Given the recorder's index, it also reports
  the share of recorded time with motion and the storage a day of motion-only
  recording would take. It needs Python 3 and `ffprobe` (FFmpeg) and only reads:
  it never changes recordings or the index. See
  [Sizing a recorder](docs/sizing.md#measure-your-own-recordings).
- **Watch a USB camera live in the web portal.** A USB camera that is being
  recorded can now be watched in the browser, like any other camera: NeuroWatch
  sends the H.264 video it already makes for the recording. A USB camera that is
  not recorded is still shown live only in the desktop app.
- **Windows: new installations record from boot.** The installer now ticks
  **Start recording when Windows starts** on a new installation, so cameras
  record after a restart even when nobody signs in. Windows asks for an
  administrator's permission; if it is refused, NeuroWatch starts at sign-in as
  before. Updates and silent installs change nothing. **Settings → Startup →
  Record from boot** turns it on or off.
- **Fixed: Events, bookmarks and the Playback timeline could fail or take seconds
  on a recorder with many recordings.** NeuroWatch kept its list of recordings
  locked while it read the recording folders, so on a busy hard disk the Events
  page often said it timed out. It now reads the files first and no longer opens
  finished recordings again, and cleanup looks recordings up much faster. Tested
  with the recordings of 256 cameras on a 10 TB drive (two million files).
  Which recordings are kept or deleted does not change.
- **Large recorders (up to 256 cameras) that run all year:**
  - **Live pictures use only the memory they need.** Every camera on screen
    reserved 200 MB on Windows, so a 16 GB computer ran out at about 55 cameras.
    On Linux, a full shared memory (`/dev/shm`) could stop the recorder; now only
    the pictures that no longer fit are left out.
  - **The safety restart for runaway threads fits the number of cameras.** Above
    about 130 cameras on screen a healthy recorder could restart every hour.
  - **Windows: more than about 250 cameras can record at the same time.** Windows
    allowed a program 512 open files; it is now 8,192.
  - **Empty day folders are removed** from the recording locations, and event
    pictures are sorted into a folder for each day.
  - **Event pictures take at most 10 GB.** Past that the oldest pictures are
    deleted; the events stay in the list, and pictures of kept bookmarks stay.
  - **One alert when many cameras fail together.** A failed switch sent an alert
    for every camera, and those past 20 a minute were skipped. These problems now
    wait until no further camera has failed for 30 seconds (at most 90) and arrive
    as one alert that names the cameras. Webhooks get the list in `cameras`.
  - **The service log reaches much further back.** Two lines for every message
    with NeuroWatch Cloud filled most of it; they are now only in the extended
    debug log.
- **Fixed (Windows): the video wall and playback stayed empty with "Record from
  boot" on.** Windows refused the app access to the pictures of a recorder that
  started before sign-in. The recorder now gives its own Windows account, and
  no other, access to them.
- **Fixed (Windows): the Cloud tab works on a recorder that started before
  sign-in and was never linked.** It stayed unavailable until the recorder was
  restarted; now it is ready moments after you sign in.
- **Windows: NeuroWatch Cloud before sign-in.** With **Record from boot** on,
  cameras record after a restart, but the recorder stayed offline in the portal
  until someone signed in, because Windows keeps the cloud key locked until
  then. **Settings → Startup → Also connect to NeuroWatch Cloud before sign-in**
  (Windows only, off by default) locks the key to the computer instead of to
  your sign-in, so the recorder comes online by itself. An administrator of that
  computer, or someone who steals its unencrypted disk, could then copy the key:
  leave it off on a shared computer.
- **Fixed (Windows): after a restart with "Record from boot" on, signing in
  restarted the recorder again and again for about a minute,** with short gaps
  in the recordings. The tray icon took the running recorder for one that had
  lost its supervisor. It now recognises it, and restarts a recorder for that
  reason only once until it has seen it running properly again.
- **Fixed: a recording drive that was slow for a moment stopped recording until
  a restart.** When a recording drive took longer than 3 seconds to answer
  NeuroWatch's regular check (a very busy disk, or a network share that hung),
  it was reported as **not responding** and stayed so after it had recovered:
  its cameras did not record again until the recorder was restarted. With a
  failover folder, recording stayed there. Now the drive is checked again once
  it answers, and recording there resumes by itself.
- Security: the recorder no longer includes an older `rustls-webpki` (0.102.8),
  which came with its MQTT library; only the newer version remains. NeuroWatch
  did not check certificates with it: TLS connections, MQTT included, already
  used the newer version.
- Security: updates `serde_json`, which reads NeuroWatch's settings and
  messages, to 1.0.157.
- **Failover recording folder.** Recording can continue when the recording
  drive fails. **Settings → Recording → Failover Folder** (or
  `neurowatch storage failover PATH` on a headless recorder) names a second
  folder, ideally on another drive. While the recording folder's drive is
  missing, can't be written or is full, cameras record to the failover folder,
  and a **Recording storage missing** event says that recording continues
  there. Once the recording folder has worked again for two minutes, recording
  goes back to it. Recordings made in the failover folder stay there, and
  Playback, Export and cleanup include them. Off unless you set a folder.
- Docs: a new page, [ONVIF in NeuroWatch](docs/onvif.md), lists every ONVIF
  operation NeuroWatch uses and what for, and starts a tested camera list (empty
  for now); a new **Camera report** issue form collects test results for it.
- Docs: a new page, [Encryption in NeuroWatch](docs/encryption.md), says which
  connections are encrypted (cameras, the desktop app, NeuroWatch Cloud, Cloud
  Backup, MQTT, alerts and plugins), what NeuroWatch Cloud can read, what
  NeuroWatch stores on your computer and how each file is protected, and how
  to protect recordings with disk encryption (BitLocker, LUKS or encrypted
  network storage), as NeuroWatch does not encrypt them itself.
- **MQTT: trust a broker's own certificate.** **Settings → Home Assistant**
  can now trust a broker that has its own certificate authority or a
  self-signed certificate, such as a typical Home Assistant Mosquitto broker:
  with **Encrypted connection (TLS)** ticked, choose the broker's **CA
  certificate** (a PEM file), or enter its **Certificate fingerprint**
  (SHA-256). **Test Connection** shows the fingerprint of a certificate that is
  not trusted yet and offers to trust it, without sending your user name or
  password first. Before, only certificates from public certificate authorities
  were accepted. Settings saved before keep working unchanged. The settings now also
  warn when a user name or password is sent without TLS, and suggest TLS when
  the port is 8883. As with a new broker address, the saved password must be
  typed again when TLS is turned off or the CA certificate or fingerprint is
  set, changed or cleared; other edits keep it.
- **Local connection token on every request (Windows).** The desktop app, the
  tray and the `neurowatch` commands talk to the recorder over a local
  connection. On Windows that connection now requires this user's local
  connection token for every request: a request without it is refused before
  any of the recorder's methods runs, so its cameras and settings are served
  only to apps running as your Windows account. NeuroWatch's own apps
  already send it, so nothing changes for them. Scripts of your own that talk
  to `127.0.0.1:7676` must send the
  token from `%LOCALAPPDATA%\neurowatch\ipc-token-127.0.0.1-7676` as `"auth"`
  with each request; it changes each time the recorder starts, and the file
  is readable only by your Windows account (on Linux `0600`). The same rule
  applies to a TCP endpoint set with `NW_IPC_ENDPOINT` on Linux; the default
  Linux socket, which admits only your own user, is unchanged.
- **Windows: record from boot, before anyone signs in.** After a restart,
  Windows recorded nothing until someone signed in, because NeuroWatch started
  with the user's sign-in. **Settings → Startup → Record from boot** (or the
  installer's new **Start recording when Windows starts** option) now registers
  a Task Scheduler task that starts the recorder when Windows starts, as your
  account and without storing your password. The window and tray icon connect
  to that recorder when you sign in instead of starting another one. Turning it
  on or off asks for an administrator's permission; it is off unless you turn
  it on, and uninstalling removes it. Started this way the recorder can reach
  only this computer's own drives.
- **Windows: turn Record from boot off before going back to an older
  version.** Before you install a NeuroWatch version older than this one, turn
  **Record from boot** off (**Settings → Startup**): older versions do not know
  its startup task and cannot remove it, not even when uninstalling. If you
  refuse the administrator prompt while uninstalling, the uninstall stops
  and says what to do: accept the prompt, or turn Record from boot off first.
- **Getting started checklist.** A new setup shows a small checklist in the
  corner of the live wall: add a camera, record video, and a recording drive
  with at least 10 GB free, then optionally link NeuroWatch Cloud and add a
  plugin. Each step is ticked only once it is really done (recording counts
  only while video is being written to disk) and has a button that opens the
  place to do it. It closes by itself once the required steps are done, or
  with its ✕, and **≡ → Getting Started** shows it again. Only administrators
  see it; a recorder that already has cameras does not show it by itself.
- **USB cameras are recorded.** A USB camera sends uncompressed pictures (or
  MJPEG), so it was shown live but never recorded. When its recording is on,
  NeuroWatch now compresses its pictures once, as H.264, with the computer's
  hardware encoder (VA-API, NVENC, Quick Sync, Media Foundation or V4L2), and
  records that; while it is recorded, the live view shows the same video. A
  USB camera that is not recorded is shown live exactly as before. A software
  H.264 encoder such as x264 is never used, but on some Windows PCs the Media
  Foundation encoder may run on the CPU. On a computer without a hardware
  encoder that works, the camera is shown live as before and its recording
  says why it fails.
- **Floor plans.** A new **Floor plans** tab shows pictures of your site with
  your cameras placed on them. An administrator adds a plan (a PNG or JPEG
  image of up to 5 MB) with **Add plan…**, then uses **Place cameras** to
  place each camera with a click, drag it to move it and right-click it to set
  the direction it faces. Click a camera on a plan to watch it live, on its
  own. Each camera's symbol shows whether it is online, connecting or offline,
  whether it records, the way it faces, and a ring while something is going
  on; a line under the plan explains the colours and counts the cameras in
  each state. Plans are stored by the recorder, so every desktop
  app connected to it shows them; viewers and operators see them without
  changing them, and users limited to some cameras see only those. See
  [Floor plans](docs/floor-plans.md).
- **Choose a USB camera from a list.** In **Add Camera → Stream URLs**, the
  **USB camera…** button beside **Main URL** lists the USB cameras plugged into
  this computer; choosing one fills in its address. A camera already added shows
  as "(already added)" and cannot be chosen twice. As before, a USB camera takes
  no username or password. The web portal cannot list or add them.
- **Windows: USB cameras.** A USB camera on Windows is read
  through Media Foundation, with an address of the form
  `mfvideo:<device path>`, which the list above fills in. It is shown live
  and recorded like a USB camera on Linux. On other
  systems such an address is refused with a clear message instead of being
  tried as a network stream.
- **Two-step sign-in.** A user of a recorder with local accounts can ask for
  a code from an authenticator app after their password: **≡ → Two-Step
  Sign-In…**, scan the QR code (or type the key), enter the code it shows.
  It is on only after that code is right. Signing in then asks for the
  password, then a 6-digit code in the same window. It is off for every user
  until they turn it on; nothing changes for anyone else.
- **Recovery codes.** Turning it on shows 10 single-use recovery codes once,
  with **Copy All**. Each works in place of a code. A new set (which needs a
  current code) replaces the old one.
- **Admin reset.** **Users & Permissions** shows who has two-step sign-in on,
  and **Reset Two-Step…** turns it off for a user who lost their phone. The
  README says how to get back in as the last admin.
- Wrong codes count toward the same lockout as wrong passwords, and each
  code is accepted once. The secret is stored encrypted in the
  configuration under a separate key file (`accounts/two-step.key`), which
  **Export Config…** does not include.
- **Going back to an earlier version turns two-step sign-in off for every
  user**: earlier versions ignore it and remove it from the configuration
  when they save, so those users then sign in with their password alone.
  Desktop apps older than this version cannot sign in to an account that
  has it on; they show a message asking to update.
- **Audit log of who did what.** Admins open **≡ → Audit Log…** to see
  sign-ins (and failed ones), sign-outs, password changes, users added, changed
  or removed, turning required sign-in on or off, settings changes with the old
  and new value, cameras added, changed or removed, clips exported and events
  deleted, each with the time, the user, the address of the computer it came
  from (for connections from another computer) and whether it succeeded.
  Passwords, logins, tokens and other secrets appear as `[redacted]`. Filter by
  time, user, action and text, and export the entries as CSV. Entries cannot be
  changed or deleted through NeuroWatch; they are kept 90 days (set it in
  **Settings → Recording → Audit log**) and at most 100,000 entries, the oldest
  going first.
- **Exported clips are signed.** Next to each clip saved with **Export Video**
  (or **Export Clip…** on an event) the recorder writes a manifest listing the
  SHA-256 checksum of every exported file, the camera, the recorded time range,
  the export time and the NeuroWatch version, signed with the recorder's own
  Ed25519 key (made on the first export, kept beside the settings file). The
  window shows the key's fingerprint, or why the clip was saved unsigned.
  **Verify Export…** checks a clip: valid, modified (and which file), unsigned,
  bad signature, or signed by a different recorder. The same check runs
  without the app (`nw-backend --verify-export`, `scripts/verify_export.py`,
  or `openssl` and `sha256sum`). Web portal exports are not signed yet. See
  [Signed exports](docs/signed-exports.md) for what a signature does and does
  not prove.
- **Export watermark (off by default).** An administrator can burn a visible
  watermark into exported clips (desktop and web portal, clips and timelapses)
  and snapshots: the camera name and the recorded time of each picture, the
  site name, and when and by whom it was exported. Turn it on in **Settings →
  Recording → Export watermark** (corner and opacity), or per camera in its
  **Recording** tab (always or never). Recordings and live view are not
  changed. A watermarked export is decoded and encoded again as H.264, which
  needs a hardware H.264 encoder; without one the export is refused rather
  than written without the watermark. On Windows, when no hardware encoder
  works, it also tries Windows' other Media Foundation H.264 encoders, the
  last of which is the one included in Windows and runs on the CPU (slower;
  not yet tested on Windows). A signed export's manifest covers the
  watermarked file and names the watermark. From the web portal, only an
  owner or admin of the recorder in NeuroWatch Cloud can change a camera's
  watermark choice: the recorder refuses anyone else, and any request that
  does not say who sent it, and editing a camera's other settings there keeps
  its choice. The audit log names that portal user as who made the change.
  See [Export watermark](docs/watermark.md).
- **Privacy masks.** An administrator can black out parts of a camera's
  picture (**Edit Camera → Privacy**: rectangles and polygons). Live view,
  recordings made after the mask was saved, exports, snapshots, the web portal
  and analytics plugins all get the masked picture. If your camera has privacy
  masking of its own, use that first: NeuroWatch masks decode, mask and
  re-encode the video, which uses extra CPU or GPU. See
  [Privacy masks](docs/privacy-masks.md).
- **Fixed: a masked camera showed a green picture with hardware decoding.**
  The masks are now applied to a copy of each decoded picture, so the camera
  keeps its colours in live view, snapshots and recordings.
- **Fixed: the playback timeline showed thin gaps in continuous recordings.**
  For a camera whose video carries no frame timing, each recording file's end
  was stored one picture short of where the next file starts (40 ms at 25 fps),
  so **Playback** drew a small gap at every segment boundary. No video was
  missing: the files follow each other without a break. Each file now ends
  where the next file of the same recording starts when the hole is about
  one frame (up to 1.5 times the spacing of the file's last pictures).
  Recordings made before this fix lose the gaps as the recorder rescans its
  recording folders. Pictures lost at a boundary, even two at 25 fps, still
  show as a gap.
- **Thumbnail snapshots follow the camera's password setting.** For a web
  portal thumbnail, NeuroWatch can ask the camera for its own JPEG snapshot.
  It now signs in to it the way it signs in to the camera's ONVIF service:
  with a password digest whenever the camera offers one, and with the
  password unencrypted over plain HTTP only when **Edit Camera → Allow sending
  the password unencrypted** is on (HTTPS snapshots are not affected). For a
  camera that asks for more than its setting allows, the thumbnail is taken
  from its video stream instead, and the log says why once. The snapshot
  request also ignores proxy settings now and goes straight to the camera.
- **Windows: NeuroWatch's programs say what they are.** `nw-backend.exe` and
  `neurowatch-ui.exe` now carry Windows version information: product name,
  version, description and copyright. You can see it in the file's
  **Properties → Details**, and Task Manager lists the recorder as
  **NeuroWatch background service**.
- **Fixed: watching a very recent recording on the web.** A clip less than about a minute
  old was sometimes refused and played a few seconds later. The newest recording now stays
  listed while it is being written.
- **Fixed: jumping to the same moment again on the web.** Clicking the second you had
  already jumped to did nothing; it now goes back there.

## 0.2.4 (2026-12-05)

Square grids up to 8×8, and cameras that move between windows one at a time.

- **Grids are square: 1×1, 2×2, 3×3 … up to 8×8** (64 cameras a page), in the
  toolbar, an extra window's grid menu, New Window and **Settings → Video Wall →
  Default Grid**. The 3×2, 4×3, 5×4 and 8×4 grids and **Custom…** are gone. A
  wall or window saved with another shape opens at the smallest square that
  holds as many cameras (8×4 becomes 6×6, 3×2 becomes 3×3). A single tile can
  still be stretched to any size by its corner.
- **Full screen takes the extra windows along.** Putting the main window in full
  screen (the full-screen button or F11) puts every extra window in full screen
  on its own screen; leaving it returns them to how they were. A window already
  in full screen by itself stays so. Showing one camera alone (double-click)
  fills only the main window's screen.
- **Drag a tile to another window.** With extra windows open, drop a tile on a
  tile in another window (or the main window) to swap the two cameras, or on an
  empty slot to move it there. While it hovers, the wall shows what will happen.
  Dragging a camera from the sidebar onto a window that does not show it moves
  it there too.
- **Right-click a tile → Move to** lists the other open windows; the camera goes
  to the first free cell there (a new page if the window is full). Pictures keep
  playing as the camera moves. A window whose last camera leaves closes, and the
  main window always keeps at least one camera.
- **Live video shows at once for a camera whose plugin is not connected**
  (stopped, or failing to connect), instead of waiting for analysis. Tiles still
  wait briefly for a plugin that is connected and starting, so drawings appear
  with the first picture.

## 0.2.3 (2026-12-04)

NeuroWatch now checks that video is really being saved, and watches itself.

- **"Recording" now means video is reaching a file.** A camera that sends
  video nothing can be made of (no complete picture for 60 seconds) is
  reconnected and shown as not recording. A recording that takes video in
  and saves nothing fails with the reason, and the video it held is kept.
- **A watchdog checks every camera that should be recording** every 30
  seconds, by what was actually saved. If nothing is saved, it restarts that
  camera's recording, then reconnects the camera, and after nine minutes
  **Recording failed** appears in Events with the reason. It keeps trying.
- **Recording failed says why**, and is raised while the camera itself is
  fine. A drive that is full, read-only or not writable is reported as that,
  not as the camera being offline.
- **Three new entries in Events**, which alert rules can use:
  **Recording problem** (a camera keeps only footage with events and nothing
  reported an event for 24 hours, or its video's timestamps don't advance,
  or its video format keeps changing), **Archive failing** and **Recording
  index not written**.
- **NeuroWatch restarts itself as a last resort**: when its memory passes a
  limit, when it stops responding for two minutes, or when most cameras stay
  unrecorded. At most once an hour, never during an export, and the next
  **NeuroWatch started** entry says why. The tray says when NeuroWatch keeps
  restarting, and puts the recorder back under its supervisor if that
  stopped.
- **If NeuroWatch can't start, it says why** in the tray,
  `neurowatch service status` and the headless status line.
- **The service log no longer grows without limit** on Windows (and on Linux
  without systemd): five files of 10 MB at most. An old, oversized log is
  emptied on the first start. Extended debug logging no longer floods the
  log when a camera makes GStreamer warn for every picture.
- **A camera you started recording by hand keeps recording** after
  NeuroWatch restarts.
- **Sound no longer stops the picture being recorded.** If a camera's sound
  stops, recording carries on without it and picks it up when it returns.
- **A camera whose video timestamps don't advance** is recorded by the time
  its video arrives, so it gets a file every minute instead of one for hours.
- **Recordings made while the computer's clock was wrong** (a Raspberry Pi
  starting before it learns the time) start new files when the clock is
  corrected.
- **Old event footage no longer crowds out everything else.** Cleanup still
  deletes footage without events first, but only while the event itself is
  kept (30 days unless you changed it).
- **Settings → Recording → Exported clips**: delete exported clips after a
  number of days. The default is **Never**, and only clips in NeuroWatch's
  own exports folder are touched. The recording index is compacted at start
  once a quarter of it is unused.

## 0.2.2 (2026-12-03)

- **New cameras record by default.** A camera added by hand started with
  **Record** unticked, so you only found out when there was no footage. The
  box now starts ticked for a new camera, and a camera added through the
  recorder's API records unless the request says not to. Cameras you already
  have keep their own setting.
- **Fixed: a camera that came back after "Camera unreachable" could wait up to
  36 s before recording again** when no live view was open. It is now checked
  every 2 s and recorded again within seconds.
- **Test Connection says what went wrong at once**: a refused password or an
  address nothing answers on, in plain words, instead of "Timed out waiting for
  video" after 8 s.
- **The link to NeuroWatch Cloud is harder to break.** A request the cloud turns
  down fails on its own instead of dropping the link, and a Raspberry Pi that
  starts without a network clock links again once its time is corrected.
- **Plugins on a slow or busy computer keep running.** A plugin that fell
  behind the first pictures for a moment was disconnected and restarted over
  and over; it now gets up to 5 s to catch up.
- **Lower memory use on Linux.** The recorder's memory grew for hours after it
  started (on a Raspberry Pi 3 with five cameras, about 25 MB an hour, into
  swap) although it was using only about 13 MB itself: the system's memory
  manager kept video memory the recorder had already freed. The recorder now
  has it returned. Windows was not affected.
- **Fewer ways to crash:** about 360 places that could stop the recorder on an
  unexpected value now handle it, and every push is tested against mock cameras
  for recording, camera dropouts, a full drive, midnight, clock changes and a
  misbehaving cloud.
- Security updates: `ed25519-dalek` 3.0, `curve25519-dalek` 5.1 and `url` 2.5.9
  (RUSTSEC-2026-0620, RUSTSEC-2026-0592); the build step that unpacks the WebRTC
  library uses `zip` 9.7 instead of 0.6.6 (six advisories, build machines only:
  no `zip` code is in NeuroWatch itself).
- Docs: Cloud Backup is marked as coming soon, and says how its footage is
  encrypted and where that stops short of end-to-end encryption;
  the Linux requirements name Fedora 43+ and the minimum glibc; the Home
  Assistant setup includes the **Send events to an MQTT broker** switch and
  the picture and problem topics; the comparison page is checked again.

## 0.2.1 (2026-11-30)

- **Fixed: on Windows, 0.1.12 could crash every minute or so** ("access
  violation"), restarting by itself each time. Recording carried on between
  restarts, but the link to NeuroWatch Cloud kept dropping, so the portal often
  said the recorder's events were unavailable. It came from how the recorder read
  the computer's time zone; it now reads it a way that cannot crash. Linux and
  Raspberry Pi were not affected.
- **Fixed: NeuroWatch Cloud could stop showing a recorder's camera status**
  ("unknown") after one of its cameras kept dropping in and out: the recorder
  sent a frame rate of 0, and the cloud turned down its whole camera list each
  time. It now leaves out a rate it hasn't really measured (the cloud accepts
  it too, so older recorders recover as well).
- The menu entry is now **≡ → About NeuroWatch** (it read "About Neurowatch").
- New `SECURITY.md`: report security problems privately (Security → Report a
  vulnerability), not in a public issue.
- Simpler bug report and feature request forms; the bug report says where the
  log file is on Windows, Linux and Docker.
- The camera search's hint now names the real options ("On the Camera tab, choose
  Automatic (ONVIF) … or Stream URLs …").
- Docs: USB cameras are Linux only (V4L2), not supported on Windows; the
  Raspberry Pi 3 B+ result is stated the same way everywhere; email alerts are
  sent by NeuroWatch Cloud (the recorder itself sends no email); the README's
  troubleshooting names **Test Connection**; and local recording is free and
  Apache-licensed, and it will stay that way.
- Release notes now come from this changelog and link to the downloads page for
  current prices.

## 0.1.12 (2026-11-29)

**Breaking change: Home Assistant.** The Person, Vehicle, Animal and Object
sensors are removed. Each camera now has one sensor per plugin that raises
events. Update automations that used the old sensors; the plugin sensor's
`label` attribute says what was found. The Motion sensor is unchanged.

- **Choose events by where they come from**, the same way in alert rules, the
  Events filters and NeuroWatch Cloud: **On the camera** (only what that camera
  says it can send), **From plugins** (any plugin that raises events, or one by
  name), **Recorder problems** and **NeuroWatch Cloud**. Saved rules are moved
  once: a rule for person, vehicle, animal or object now fires for any plugin; a
  rule for motion fires for the camera's motion and the Motion plugin.
- **Email alerts from NeuroWatch Cloud.** The recorder sends no email itself.
  For a linked recorder with email rules in the portal, it sends the cloud each
  matching event's kind, camera, start time and number (nothing else), and its
  time zone, and NeuroWatch Cloud sends the email.
- **Fixed: a recorder left running for days could fill its disk and stop
  recording.** Each recording file now goes into the folder of the day it is
  recorded, cleanup checks it knows the newest recordings before deleting, and a
  full disk no longer makes cameras retry every second.
- On Linux the service log is kept again in
  `~/.local/state/neurowatch/logs/service.log`.
- Hosted plugins (NeuroWatch Cloud) report their health and recover from
  outages by themselves.
