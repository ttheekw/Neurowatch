# ONVIF in NeuroWatch

NeuroWatch uses ONVIF to find cameras, ask them for their stream addresses,
receive their own events (motion, tampering, line crossing and more), move PTZ
cameras and talk through their speakers. This page lists exactly which ONVIF
operations NeuroWatch calls, how they relate to the ONVIF profiles, and which
cameras have been tested with it.

**NeuroWatch is not an ONVIF conformant product** and does not claim
conformance to any ONVIF profile. What this page gives instead is the list of
operations below, each taken from the source code, so you can compare it with
what your camera offers.

The video itself does not travel over ONVIF. NeuroWatch records and shows the
camera's RTSP stream; ONVIF is how it learns that stream's address. A camera
without ONVIF can still be added by its stream address (**Edit Camera →
Camera → Stream URLs**).

## Contents

- [What NeuroWatch uses ONVIF for](#what-neurowatch-uses-onvif-for)
- [ONVIF operations NeuroWatch calls](#onvif-operations-neurowatch-calls)
- [ONVIF profiles](#onvif-profiles)
- [Tested cameras](#tested-cameras)
- [Tested against sample replies and simulated cameras](#tested-against-sample-replies-and-simulated-cameras)
- [Getting a camera listed](#getting-a-camera-listed)

## What NeuroWatch uses ONVIF for

### Finding cameras (Search Network)

**Add Camera → Search Network** looks for cameras in these ways:

- **ONVIF WS-Discovery:** a `Probe` for ONVIF video devices (and one for any
  ONVIF device), sent to the multicast group 239.255.255.250 port 3702 and,
  for the searched network, to each address in turn. A camera that answers is
  then asked who it is (`GetDeviceInformation`) without a password, and, if it
  allows that, for its streams.
- **Hikvision SADP** (not ONVIF): the inquiry Hikvision's own tools use, which
  also finds Hikvision cameras with ONVIF turned off or not yet activated
  (UDP 37020, group 239.255.255.250).
- **Dahua DHDiscover** (not ONVIF): the search Dahua-family devices answer
  (UDP 37810, group 239.255.255.251).
- **Xiongmai discovery** (not ONVIF): the search Xiongmai-family devices answer
  (UDP 34569, broadcast).
- **An RTSP port check** (not ONVIF): a connection to port 554 and one RTSP
  `OPTIONS` request, for devices that answer neither of the above.

Each result shows whether the camera is ready, needs a password, could not be
reached, or is (or may be) a camera already added. A device that answers more
than one of these searches is one result, matched by its address or its MAC
address.

### Cameras on the wrong subnet

A new or reset camera often sits on its factory address (such as 192.0.0.64,
192.168.1.64 or 192.168.1.108) or on a link-local 169.254.x.x address, which is
not on the recorder's network. The makers' discovery searches and ONVIF
discovery are multicast or broadcast on the local network, so such a camera
still answers them. NeuroWatch lists it with a **Wrong subnet** badge, its MAC
address, where it is and where the recorder is. It cannot be added there, and
nothing else is sent to it.

| Camera family | Found on another subnet | Fix IP |
|---|---|---|
| Hikvision / Annke / EZVIZ | Yes (SADP) | Fixed address or DHCP |
| Xiongmai / XMeye / iCSee | Yes (Xiongmai discovery) | Fixed address |
| Dahua / Amcrest / Lorex IP / Imou | Yes (DHDiscover) | No: found only |
| Other ONVIF cameras | When they answer WS-Discovery | No |

More brands will be added over time.

**Fix IP** (on the Search tab) moves a supported camera onto the recorder's
network:

- It shows the camera, its MAC address, its address now and the address it
  will get (a free one on the recorder's network, which you can change) or
  DHCP, and sends nothing until you click **Change Address**.
- The change is addressed to the camera's MAC address and carries its admin
  password. Hikvision cameras get it over SADP in plain text, as the maker's
  own tool sends it; Xiongmai-family cameras get the maker's password hash.
  Other devices on the same network could see the message.
- A camera that was never activated (Hikvision) or initialised (Dahua) is not
  changed: activate it first with its maker's tool or web page.
- A password the camera refuses counts against the same limit as camera
  checks (two refused passwords per address in ten minutes), and a camera is
  sent at most three refused changes in ten minutes whatever the password,
  so it does not lock its account.
- Only an admin, on the recorder's own desktop, can change an address. The
  web portal, assistants and other computers are refused, and they never see
  wrong-subnet results.
- The change runs in the background and can be stopped. When it is done the
  search runs again, and the camera, found by its MAC address at its new
  address, is selected and ticked, ready to add.

### Loading a camera's streams (Automatic)

When you give a camera's address, username and password (**Edit Camera →
Camera → Automatic → Load Streams**, or a camera chosen in the search),
NeuroWatch:

1. Finds the camera's ONVIF device service: the service address the camera
   advertised in the search, or the paths `/onvif/device_service` and
   `/onvif/device` on the port you typed, then on ports 80, 8080, 8899, 8000,
   5000 and 2020 (TP-Link Tapo cameras answer ONVIF on 2020).
2. Reads the camera's clock (`GetSystemDateAndTime`), so its sign-in carries a
   time the camera accepts even if the camera's clock is wrong.
3. Asks for the camera's maker, model and firmware (`GetDeviceInformation`)
   and for its media service address (`GetCapabilities`).
4. Lists the camera's media profiles (`GetProfiles`: name, resolution and
   codec of each, its audio codec and sample rate, and whether it has a PTZ
   configuration) and asks for each profile's stream address (`GetStreamUri`,
   unicast RTP over RTSP).

You then pick the main stream (recorded) and the grid stream (shown in
multi-camera views); the address of each stream chosen is shown under its
list, and under both the main stream's audio (for example `AAC, 16 kHz` or
`G.711 u-law, 8 kHz`, or `No audio`) and whether the camera supports PTZ.
Both come from replies NeuroWatch already reads (the `GetProfiles` reply, or
for streams found over RTSP the `DESCRIBE` reply's audio section): no extra
request is sent for them. PTZ shows as unknown when the camera did not answer
ONVIF.

For a camera chosen in the search, if a Hikvision or Dahua camera's ONVIF
service does not answer, NeuroWatch offers that maker's usual stream
addresses instead and says so; for other cameras it goes on to the usual RTSP
stream addresses, as for a typed address (below). It does not when the camera
refused the password over ONVIF, which would only spend more of the camera's
sign-in tries.

While NeuroWatch checks a camera, the dialog lists each step as it happens:
reaching the camera, identifying its maker, asking over ONVIF, looking for
the RTSP port and trying stream addresses, then the audio and PTZ found. Each
step shows what it found, or what went wrong and what to do next.

Editing a camera that has a saved password, leave **Password** empty to keep
it: **Load Streams** and **Test Connection** then use the saved password, but
only at the camera's saved address. The password is never shown or sent back
to the app. To use another address, type the password again.

A password, token or key written into a stream or ONVIF address as a
parameter (`?password=…`, `&pwd=…`, `&token=…`, `&api_key=…`, in the query or
after `#`, separated by `&` or `;`) is shown as `REDACTED` in the app, the
`neurowatch` commands and the web portal. Parameter names may use any case,
`-` or `_`, or percent escapes. The rest of the address stays as entered,
including other parameters such as `channel=1`. Leave `REDACTED` as it is to
keep the saved value for the same camera address, even when you change the
path or other parameters.
Type a value in its place to change it, or remove the parameter. An address
of another host with `REDACTED` in it is refused, as is a new camera with a
hidden value copied into its address. The saved address, and what is recorded
and watched, keep the real value.

#### When ONVIF is off (RTSP stream addresses)

For an address you typed, if the camera's ONVIF service does not answer or
does not give its streams, NeuroWatch looks for the streams at the usual RTSP
stream addresses of common camera makers. While it checks, the dialog says
what it is doing, and **Load Streams** becomes **Stop**.

1. **Which ports answer RTSP.** The port you typed (unless it is the web
   port 80 or 443, which is used for ONVIF only), then 554, 8554, 5544,
   10554 and 5554: a connection and one RTSP `OPTIONS` request each. A port
   that does not answer RTSP is not tried further. When none answers, the
   dialog says so.
2. **Which stream addresses exist.** At each port that answered, an RTSP
   `DESCRIBE` request for the usual main and grid stream addresses of
   Hikvision, Dahua, Axis, Reolink, Uniview, TP-Link, Hanwha, Foscam, Vivotek,
   Ubiquiti and Bosch cameras, then a few generic ones. A maker named by the
   camera (in its ONVIF reply or its RTSP `Server` header) is tried first.
   `DESCRIBE` only asks the camera to describe a stream: no video is played.
3. **Main and grid stream.** A maker's main and grid pair found together are
   used as such; otherwise the largest stream found is the main stream and the
   smallest the grid stream. Each stream is listed with its size and codec when
   the camera's reply gives them (the `DESCRIBE` reply, including the H.264
   sequence header).

Nothing is added until you press **Add Camera**. The streams found are saved
as their addresses on the camera's own IP address and port, without the
username or password (those are kept in their own fields, as for any camera).

Safety:

- **No account lockout.** Many cameras lock an account after several wrong
  passwords, and some count them per address across ONVIF and RTSP. So one
  budget covers the whole check: until the camera has accepted the password,
  NeuroWatch sends it **at most twice in total**, counting every request that
  carries it (each ONVIF request, and each RTSP `DESCRIBE` answer, including
  one sent again because the camera closed the connection or said its
  challenge went stale). ONVIF may use one of the two, leaving RTSP the other
  (some cameras keep separate ONVIF users). After that nothing more carries
  the password, and the dialog says where the camera refused it (over ONVIF,
  over RTSP, or both) and how often it was sent; a camera that stops
  answering or answers with an error after the password counts the same.
  The password counts as accepted only when the camera gives a stream
  description (or says, after sign-in, that an address does not exist);
  after that, addresses that do not exist do not count. Until then, stream
  addresses are asked one at a time, the grid and extra streams too.
- **Pressing Load Streams again does not start over.** What a check sent
  without being accepted is remembered for that camera address for 10
  minutes: loading the streams again with the same username and password
  carries on from that count, and once it has reached two, sends nothing and
  says so. Another password starts afresh. One address is checked by one
  check at a time (also just after **Stop**, until the stopped check ends).
- **A refused ONVIF service is not saved.** When ONVIF refused the password
  and the streams were found over RTSP, the camera is not set up to use ONVIF
  (snapshots, events, PTZ) with that password, which would send it again and
  again.
- **Sign-in:** RTSP Digest (MD5), so the password itself is never sent. A
  camera that offers only Basic sign-in (the password sent unencrypted) gets
  the password only when you tick **Allow sending the password unencrypted
  (for older cameras on plain HTTP)**; otherwise the dialog asks you to.
- **Limits.** At most 4 requests at a time, 60 stream addresses, short
  timeouts for each request, and 40 seconds for the whole check; it stops at
  once when you press **Stop** or close the dialog, and by itself 15 seconds
  after the dialog stops asking about it. Requests go only to the address you
  typed. Replies are size-limited, and stream addresses carry no credentials.
  Two checks (of two cameras) may run at once.
- **Desktop only.** The NeuroWatch Cloud portal cannot start this check.

Only `rtsp://` addresses are looked for: a camera that streams only over
RTSPS, RTMP or HTTP needs its stream address under **Stream URLs**. A device
the search found by its RTSP port alone needs its stream address under
**Stream URLs**.

#### Turning a Reolink or EZVIZ camera's RTSP on

Many Reolink and EZVIZ cameras leave their local RTSP (and Reolink's ONVIF)
turned off. When a check finds no RTSP port and the camera is a Reolink or
EZVIZ camera (identified from its web API, its open ports or its name, or
picked under **Brand**), the dialog offers **Enable RTSP/ONVIF on this
Reolink camera** (or **Enable RTSP on this EZVIZ camera**). Nothing changes on
the camera until you confirm, in a message that names the camera's address
and says that its other settings will not be changed. Then, in the
background, with each step shown:

- **Reolink:** NeuroWatch signs in to the camera's own web API (`Login`),
  reads its port settings (`GetNetPort`), writes them back with only RTSP and
  ONVIF turned on (`SetNetPort`: every other setting is sent back as the
  camera gave it) and signs out (`Logout`). It uses HTTPS first, accepting
  the camera's own self-signed certificate for this one sign-in only; plain
  HTTP only when you ticked **Allow sending the password unencrypted**. It
  first checks, without the password, that the address answers like a
  Reolink camera.
- **EZVIZ:** NeuroWatch signs in on the camera's port 8000 with the user name
  `admin` and the 6-letter verification code on the camera's label, reads
  its service switches and writes them back with only RTSP turned on (UPnP
  and every other switch stay as they were). The sign-in is answered with
  hashes: the code itself is not sent.

Then NeuroWatch waits a few seconds for the RTSP port (554) to open and loads
the streams again by itself. The password counts in the same two-try budget
as the stream checks (above), per camera address, so a wrong password is sent
at most twice in total across ONVIF, RTSP and this sign-in. One camera is set
up at a time, with short timeouts and a 45-second limit; **Stop** or closing
the dialog ends it. The password, code and session token are never logged or
shown. Desktop only: the NeuroWatch Cloud portal cannot start it.

Reolink battery cameras (Argus, Altas), E1 models and 4G LTE cameras, and
EZVIZ doorbells and door viewers, have no local RTSP or ONVIF to turn on.

#### Brand help

Under **Address**, **Brand** says which password a maker's cameras use and how
to turn their RTSP or ONVIF on; it fills in by itself when NeuroWatch
identifies the maker. For example: EZVIZ uses the verification code on the
label (not the EZVIZ account password), TP-Link Tapo uses the Camera Account
set in the Tapo app (not the TP-Link ID), Imou uses the safety code on the QR
label, and UniFi Protect cameras are added with the RTSPS link copied from
Protect (`rtsps://<console>:7441/<token>`) under **Stream URLs**. Makers
whose cameras are cloud-only (TP-Link Kasa, Wyze, most Xiaomi, cloud-only Tuya
cameras) are said so up front. When a check fails, the dialog lists that
maker's next steps.

NeuroWatch uses the older ONVIF Media service for this. It does not call the
newer Media2 service.

### Camera events

With **Edit Camera → Plugins & Events → Use the camera's events** ticked,
NeuroWatch subscribes to the camera's events:

- It asks which events the camera can send (`GetEventProperties`).
- **Push first:** it subscribes (`Subscribe`) with an address on this computer
  (port 7681 by default, a random path for each subscription, accepted only
  from that camera). If nothing arrives within 8 seconds, it cancels that
  subscription (`Unsubscribe`) and pulls instead. With the event port turned
  off, it only pulls.
- **Pull:** it creates a pull point (`CreatePullPointSubscription`) and asks
  for events (`PullMessages`, held open by the camera for up to 10 seconds, at
  most 64 messages each time).
- Either way it renews the subscription every 60 seconds (`Renew`) and cancels
  it when it stops (`Unsubscribe`).

Topics are turned into event kinds by name: motion (for example
`RuleEngine/CellMotionDetector/Motion`, `VideoSource/MotionAlarm`), intrusion
(`FieldDetector`), line crossing (`LineDetector`), tampering (`Tamper`,
`VideoSource/GlobalSceneChange`) and digital (alarm) inputs
(`Device/Trigger/DigitalInput`). Other analytics, video, audio and input topics become
general camera events. More in
[Events and integrations](technical/events.md#onvif).

Event pictures do not come from the camera over ONVIF: NeuroWatch decodes one
keyframe of the camera's video stream.

### PTZ

**PTZ Controls…** (right-click a live camera) finds the camera's PTZ service
through `GetCapabilities`, the PTZ profile through `GetProfiles`, the axes and
speeds the camera supports through `GetConfigurationOptions`, and whether it
has a home position and presets through `GetNode`. Then:

- Holding a direction or zoom button sends `ContinuousMove` with a short
  timeout; releasing it sends `Stop`. If the client that is moving the camera
  goes away, NeuroWatch stops the camera when its short lease runs out.
- **Home** sends `GotoHomePosition`; presets use `GetPresets`, `GotoPreset`,
  `SetPreset` and `RemovePreset`.
- `RelativeMove` (a single step) is available through the recorder's control
  interface; the desktop PTZ window does not use it.
- After a step, a preset or Home, `GetStatus` tells NeuroWatch when the camera
  has stopped. Motion, intrusion and line-crossing events while the camera
  moves, and for a moment after, are held back, because the camera's own
  movement would set them off; tampering and alarm inputs are not held back.

NeuroWatch repeats a move or preset change only when the camera clearly
refused it (a sign-in or SOAP version refusal), never after a failure that
leaves it unclear whether the camera acted.

### Two-way audio (Talk)

**Talk…** uses the ONVIF audio backchannel: an RTSP session to the camera's
stream address with `Require: www.onvif.org/ver20/backchannel`, set up for the
camera's send-only audio stream only. NeuroWatch sends G.711 (µ-law or A-law)
or AAC, whichever the camera asks for, preferring G.711 when it offers both.
Every sound format on every send-only audio stream the camera describes is
considered, so a camera that lists AAC first and G.711 after it still gets
G.711, and only the chosen stream is set up. AAC is sent as MPEG4-GENERIC
(AAC-hbr) at the sampling rate and channel count the camera asks for. A camera
that asks only for another format (Opus, for example) is refused with a message
naming it. No SOAP call is made for Talk.

### Camera snapshots (NeuroWatch Cloud thumbnails)

The camera's own JPEG snapshot (`GetSnapshotUri`, for its smallest profile) is
used only for NeuroWatch Cloud thumbnails, and only when no connection
NeuroWatch already has open to the camera can give a picture. The JPEG is
fetched with the camera's password (HTTP Basic or Digest) and passed on
unchanged. A camera with
[privacy masks](privacy-masks.md) never uses it, because the camera's own
picture is not masked.

### Knowing which camera is which

To notice when a different camera is put at the same address, NeuroWatch asks
each camera whose ONVIF service address it has stored for its serial number,
maker and model (`GetDeviceInformation`) and its network hardware (MAC)
address (`GetNetworkInterfaces`): every 10 minutes, and at once when the
camera's address or MAC changes.

The same `GetDeviceInformation` reply names the camera's firmware version.
The **Camera security** check in **≡ → Diagnostics** keeps the last version
seen for each camera and shows when it changed, with the version before.
Nothing extra is sent for it: the only additional request is when you press
**Check Again** for a camera whose version is not known yet, and then at most one
`GetDeviceInformation`, at most every 10 minutes per camera, with at most one
request carrying the password and no retry, so it cannot lock the camera's
account. The check never tries passwords on a camera: a default or weak
password is found by comparing the saved one with a list on this computer.

### Signing in and safety

- **SOAP 1.2 first, then SOAP 1.1.** The version and sign-in method a camera
  accepted are tried first on its next requests. When **Load Streams** checks
  a typed address, the password is sent only in a SOAP version the camera
  understood without it, and the first refusal ends the ONVIF stage (see
  [When ONVIF is off](#when-onvif-is-off-rtsp-stream-addresses)).
- **Sign-in:** WS-Security UsernameToken. NeuroWatch tries no sign-in first,
  then a password digest (the password itself is never sent). A plain-text
  password is sent only over HTTPS, or over plain HTTP when you tick **Allow
  sending the password unencrypted (for older cameras on plain HTTP)** for
  that camera. NeuroWatch does not answer HTTP Digest or Basic challenges on
  ONVIF requests (only on the snapshot JPEG above). RTSP requests that look
  for a camera's streams when ONVIF is off answer RTSP Digest, and Basic only
  with that box ticked (see
  [When ONVIF is off](#when-onvif-is-off-rtsp-stream-addresses)).
- **Replies are not trusted as destinations.** Every follow-up request and
  every stream address goes to the camera's own IP address (the one that
  answered, or the one you entered), whatever address the camera advertised;
  redirects are never followed;
  credentials a camera puts in a stream address are dropped; replies are
  limited to 256 KiB and requests time out after 5 seconds (longer for a pull
  or the list of event kinds).
- **IPv4 only.** Cameras are reached by IPv4 address.
- **Camera settings are left alone.** Apart from moving a PTZ camera, the only
  ONVIF operations that change anything kept in the camera are `SetPreset` and
  `RemovePreset`, when you save or delete a PTZ preset. NeuroWatch never
  changes the camera's video, network, user or other settings over ONVIF.
- If a camera says ONVIF is turned off ("ONVIF integrate function is
  disabled"), NeuroWatch tells you to turn on ONVIF (on Hikvision cameras,
  "Integration Protocol") in the camera's web settings.

## ONVIF operations NeuroWatch calls

The complete list, from the source code. A camera does not need all of them:
each feature uses only its own.

| Service | Operation | Used for | Code |
|---|---|---|---|
| WS-Discovery | `Probe` | Search Network | [discovery/onvif.rs](../crates/nw-backend/src/discovery/onvif.rs) |
| Device | `GetSystemDateAndTime` | Finding the service; the camera's clock for sign-in | [discovery/onvif.rs](../crates/nw-backend/src/discovery/onvif.rs), [onvif_events/mod.rs](../crates/nw-backend/src/onvif_events/mod.rs) |
| Device | `GetDeviceInformation` | Maker, model, firmware, serial number; firmware changes for the security check | [discovery/mod.rs](../crates/nw-backend/src/discovery/mod.rs), [camera_identity.rs](../crates/nw-backend/src/camera_identity.rs), [camera_security](../crates/nw-backend/src/camera_security/mod.rs) |
| Device | `GetCapabilities` | Addresses of the media, event and PTZ services | [discovery/mod.rs](../crates/nw-backend/src/discovery/mod.rs), [onvif_events/mod.rs](../crates/nw-backend/src/onvif_events/mod.rs), [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs), [cloud/snapshots.rs](../crates/nw-backend/src/cloud/snapshots.rs) |
| Device | `GetNetworkInterfaces` | The camera's MAC address | [camera_identity.rs](../crates/nw-backend/src/camera_identity.rs) |
| Media | `GetProfiles` | Streams to choose from; the PTZ profile; the snapshot profile | [discovery/mod.rs](../crates/nw-backend/src/discovery/mod.rs), [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs), [cloud/snapshots.rs](../crates/nw-backend/src/cloud/snapshots.rs) |
| Media | `GetStreamUri` | Stream addresses (unicast RTP over RTSP) | [discovery/onvif.rs](../crates/nw-backend/src/discovery/onvif.rs) |
| Media | `GetSnapshotUri` | NeuroWatch Cloud thumbnails | [cloud/snapshots.rs](../crates/nw-backend/src/cloud/snapshots.rs) |
| Events | `GetEventProperties` | Which event kinds the camera offers | [onvif_events/subscriber.rs](../crates/nw-backend/src/onvif_events/subscriber.rs) |
| Events | `CreatePullPointSubscription` | Pulling events | [onvif_events/subscriber.rs](../crates/nw-backend/src/onvif_events/subscriber.rs) |
| Events | `PullMessages` | Pulling events | [onvif_events/subscriber.rs](../crates/nw-backend/src/onvif_events/subscriber.rs) |
| Events (WS-BaseNotification) | `Subscribe` | Pushed events | [onvif_events/subscriber.rs](../crates/nw-backend/src/onvif_events/subscriber.rs) |
| Events (WS-BaseNotification) | `Renew` | Keeping a subscription | [onvif_events/subscriber.rs](../crates/nw-backend/src/onvif_events/subscriber.rs) |
| Events (WS-BaseNotification) | `Unsubscribe` | Ending a subscription | [onvif_events/subscriber.rs](../crates/nw-backend/src/onvif_events/subscriber.rs) |
| PTZ | `GetConfigurationOptions` | Supported axes and speeds | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `GetNode` | Home position and preset support | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `ContinuousMove` | Hold-to-move | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `RelativeMove` | Single step (control interface only) | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `Stop` | Release, or a lapsed lease | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `GetStatus` | Whether the camera has stopped moving | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `GetPresets` | Listing presets | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `GotoPreset` | Going to a preset | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `SetPreset` | Saving a preset | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `RemovePreset` | Deleting a preset | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| PTZ | `GotoHomePosition` | Home | [ptz/mod.rs](../crates/nw-backend/src/ptz/mod.rs) |
| Streaming (RTSP) | Audio backchannel | Talk | [talk.rs](../crates/nw-backend/src/talk.rs) |

Every other ONVIF service and operation is unused, including Media2,
`GetServices`, imaging, analytics configuration, recording search and replay,
relay outputs and user management.

## ONVIF profiles

ONVIF groups features into profiles. NeuroWatch claims no profile; this table
only says which of each profile's feature areas NeuroWatch's code uses. Your
camera's profile tells you which of these it is likely to offer; whether a
particular camera works is what the [tested cameras](#tested-cameras) list is
for.

| Profile | What it covers | In NeuroWatch |
|---|---|---|
| **S** (video streaming) | Video streaming from a device to a client: discovery, device information and capabilities, user handling, media profiles, video encoder settings and stream addresses (MJPEG, MPEG-4 or H.264), and events; where a product has them, PTZ, audio from the camera, multicast streaming and relay outputs | **Used:** WS-Discovery; device information and capabilities; `GetProfiles` and `GetStreamUri` on the Media service; PTZ (moves, presets, home); events (pull point and push). Sound carried in the camera's RTSP stream is recorded and can be listened to; NeuroWatch does not set up the camera's audio over ONVIF. **Not used:** multicast streaming, relay outputs, changing video encoder or other camera settings, user management. |
| **T** (advanced video streaming) | Streaming H.264 or H.265 through the newer Media2 service; imaging settings; motion alarm and tampering events; on-screen display and metadata streaming (required of devices); PTZ moves (required of clients); where a product has them, two-way audio (audio output, also called the audio backchannel), digital inputs, relay outputs and HTTPS streaming | **Used:** the motion alarm, tampering and digital input event topics (`VideoSource/MotionAlarm`, `VideoSource/GlobalSceneChange/…`, `Device/Trigger/DigitalInput`) are recognised; PTZ as under Profile S; the audio backchannel for Talk (G.711 or AAC). H.265 streams are recorded and shown when the camera's stream address carries them. **Not used:** the Media2 service (stream addresses come from the older Media service, so a stream a camera offers only through Media2 is not found by **Load Streams**; add its stream address under **Stream URLs**), imaging settings, on-screen display, metadata streaming, relay outputs and any setting changes. |
| **G** (recording and storage) | A device that records video (on the device itself or over the network), and clients that configure and control that recording, search it and replay it | **Not used.** NeuroWatch is the recorder: it records the camera's stream to its own drives. It does not search or play back recordings stored on a camera's memory card or on another recorder. |
| **M** (metadata and analytics) | Analytics configuration; metadata configuration and streaming; object classification and metadata for vehicles, licence plates, faces, bodies and geolocation; events for object counting, face and licence plate recognition, also over MQTT; rule configuration | **Not used:** NeuroWatch opens no metadata stream and configures no analytics on the camera. Analytics rule events the camera already sends (line crossing, intrusion) arrive through the event service listed under Profile S. |
| **A, C, D** (access control) | Electronic access control: access rules, credentials and schedules (A); site information, doors, and event and alarm management (C); peripherals such as card readers and locks (D) | **Not applicable.** |

"Where a product has them" marks features the specifications make
conditional: a product must support them only if it offers that feature.
ONVIF is deprecating Profile S; its page gives March 31, 2027 as the last
date for product conformance submissions.

Source: the ONVIF profile pages
([S](https://www.onvif.org/profiles/profile-s/),
[T](https://www.onvif.org/profiles/profile-t/),
[G](https://www.onvif.org/profiles/profile-g/),
[M](https://www.onvif.org/profiles/profile-m/),
[A](https://www.onvif.org/profiles/profile-a/),
[C](https://www.onvif.org/profiles/profile-c/),
[D](https://www.onvif.org/profiles/profile-d/)), the Profile S v1.3, T v1.0,
G v1.1 and M v1.1 specifications linked from them, and the
[ONVIF Profile Feature Overview v2.6](https://www.onvif.org/wp-content/uploads/2022/04/onvif-profile-feature-overview.pdf),
read on 2026-12-11.

## Tested cameras

A camera is listed here only after someone has tested it with a published
NeuroWatch release, item by item, using the [checklist](#the-checklist) below,
and the report is public.

A row names its tester and links to the report only if the reporter ticked
**Show my GitHub name next to this camera in the list** in the report form.
Otherwise **Tested by** says **Anonymous** and **Report** says **Not linked**,
because the report page shows who wrote it.

**No cameras have been listed yet.** No test of a particular camera model has
been published in this form so far. Tested one?
[Send a camera report](#getting-a-camera-listed).

Results: **Works**, **Does not work**, **Not tried**.

| Camera (make and model) | Firmware | NeuroWatch | OS | Search Network | Load Streams | Live main stream | Live grid stream | Recording | H.265 | PTZ moves | PTZ presets and Home | Camera motion events | Other camera events | Event pictures | Talk | Tested on | Tested by | Report |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|

A row says what worked for one camera, firmware and NeuroWatch version on the
date shown. Another firmware or NeuroWatch version may behave differently.

## Tested against sample replies and simulated cameras

These are the repository's automated tests. They run on every pull request,
against sample ONVIF replies written into the tests and small simulated
cameras started on the test machine (loopback addresses only). They show that
NeuroWatch builds its requests and reads replies as intended; they do not show
that any real camera works. Some sample replies use a real camera's model name
as example text: that is not a test of that camera.

| What is tested | How | Tests |
|---|---|---|
| Search Network from the first probe to an added camera: WS-Discovery over UDP, SOAP over HTTP with a WS-Security password digest, the camera's own password, cameras already added, cloned camera identities, typed address ranges | Simulated ONVIF devices, Hikvision SADP responders and RTSP servers | `discovery/tests.rs`: `a_search_finds_the_camera_then_its_streams_with_its_own_password`, `an_open_camera_is_ready_and_recognised_from_its_streams`, `a_typed_address_is_looked_up_and_a_shared_address_is_only_a_possible_match`, `a_refusal_with_the_right_password_is_not_reported_as_a_wrong_password`, `sadp_finds_hikvision_cameras_with_onvif_off_and_flags_unactivated_ones`, `a_camera_found_by_onvif_and_sadp_is_one_result_with_both_details`, `the_rtsp_port_check_finds_devices_that_answer_nothing_else`, `cameras_sharing_a_cloned_identity_are_listed_once_per_address` |
| Cameras on another subnet: factory (192.0.0.64) and link-local (169.254.x.x) addresses, Dahua DHDiscover, Xiongmai discovery, ONVIF replies from another subnet, one result per MAC address, searches sent to each maker's group and the broadcast address | Simulated SADP, Dahua, Xiongmai and ONVIF responders on loopback | `discovery/tests.rs`: `sadp_lists_factory_and_link_local_devices_as_on_the_wrong_subnet`, `dahua_dhdiscover_finds_devices_on_and_off_the_network`, `an_uninitialised_dahua_device_on_the_network_cannot_be_added_yet`, `the_xiongmai_discovery_finds_devices_on_and_off_the_network`, `one_device_answering_several_makers_protocols_is_one_result_by_mac`, `claims_merge_a_device_by_address_or_mac_and_stay_bounded`, `an_onvif_reply_from_another_subnet_is_kept_but_never_contacted`, `a_typed_range_ignores_devices_on_this_computers_other_networks`, `each_makers_search_goes_to_its_group_and_the_broadcast_address`, `merging_by_mac_keeps_the_reachable_address_and_never_contacts_the_other`; `discovery/dahua.rs`, `discovery/xiongmai.rs`, `discovery/sadp.rs`, `discovery/link.rs` |
| Fix IP: Hikvision fixed address and DHCP, Xiongmai fixed address, the proposed address and its checks, unactivated cameras, Dahua found only, the shared sign-in limit and the per-camera cap, no answer, stopping, one change at a time, no change during a search, desktop only | Simulated SADP and Xiongmai responders on loopback | `discovery/ip_fix/tests.rs`: `a_hikvision_camera_on_the_factory_address_gets_the_proposed_address`, `a_hikvision_camera_can_be_switched_to_dhcp`, `wrong_passwords_spend_the_cameras_shared_sign_in_budget`, `refused_changes_are_capped_per_camera_whatever_the_password`, `an_unactivated_camera_must_be_activated_first`, `a_dahua_camera_is_found_off_the_network_but_never_changed`, `a_xiongmai_camera_gets_a_fixed_address_by_its_mac`, `a_camera_that_never_answers_is_asked_twice_at_most_then_reported`, `a_change_can_be_cancelled_and_only_one_runs_at_a_time` and others in that file; `discovery/detect/budget.rs`: `an_address_change_spends_the_same_budget_as_a_camera_check`; `ipc/handler.rs`: `camera_address_changes_are_for_this_recorders_desktop_only` |
| Reading probe matches, device information, capabilities, media profiles (H.264 and H.265), the camera clock and stream addresses; the password digest; address pinning; when a plain-text password may be sent | Sample replies | `discovery/onvif.rs`: `a_probe_match_gives_identity_scopes_and_pinned_device_urls`, `replies_to_other_probes_and_junk_are_ignored`, `device_media_and_profile_replies_parse`, `stream_urls_are_pinned_and_lose_device_supplied_credentials`, `the_digest_matches_the_ws_security_example`, `an_address_alone_tries_the_usual_device_service_locations`, `a_clear_text_password_goes_only_over_https_or_when_opted_in`, `a_camera_that_allows_it_gets_the_clear_text_password_over_plain_http` |
| Camera events: push with fallback to pull, pull points, renewing, unsubscribing, cameras without an event service, refusals and unreachable cameras | A simulated camera | `onvif_events/subscriber/tests.rs`: `pushed_events_open_hub_events_and_stopping_unsubscribes`, `push_that_the_camera_refuses_falls_back_to_pulling_with_a_note`, `pulled_events_open_hub_events_and_the_found_endpoint_is_reported`, `a_camera_without_an_event_service_is_unsupported`, `pull_point_creation_failures_map_to_states`, `the_camera_is_asked_which_events_it_sends_once_and_its_answer_is_kept` and others in that file |
| Reading notifications and event properties; turning topics into event kinds | Sample replies | `onvif_events/parse.rs`: `notifications_carry_topic_operation_and_items`, `event_properties_list_the_marked_topics_without_prefixes`, `capabilities_give_pinned_event_and_ptz_urls`; `onvif_events/tracker.rs`: `topics_are_classified`, `a_digital_input_is_its_own_event_per_input` |
| The event port: only the subscribed camera, only its path, size limits | Local connections | `onvif_events/push.rs`: `deliveries_reach_only_their_route_from_their_camera`, `oversized_and_malformed_requests_are_refused`, `unexpected_peers_and_extra_connections_are_closed` |
| PTZ: supported axes, moves and stop, leases, presets, Home, no repeat of an unclear failure | A simulated PTZ camera | `ptz/tests.rs`: `ptz_parsing_advertises_only_safe_supported_axes_and_escapes_camera_values`, `ptz_lease_renewal_lost_client_and_foreign_stop_are_bounded`, `ptz_presets_save_update_goto_delete_and_home_use_the_camera`, `ptz_does_not_replay_ambiguous_preset_failures` and others in that file |
| Talk: G.711 µ-law, A-law and AAC backchannels found and used; G.711 preferred when a camera lists several formats on one stream or several streams; AAC packets carry the camera's payload type; pushed portal sound reaches an AAC speaker; Opus-only and video-only cameras refused with the reason; a failed Talk session leaves the next one working; reading a hostile session description never panics | Simulated RTSP cameras, one of which completes `SETUP` and `PLAY` and records the sound it receives | `talk.rs`: `a_probe_reports_the_speakers_codec_or_why_there_is_none`, `a_line_listing_aac_first_uses_g711_and_aac_alone_uses_aac`, `separate_send_only_lines_use_g711_in_either_order`, `an_aac_session_sends_the_cameras_payload_type`, `g711_from_a_mixed_line_is_sent_with_its_own_payload_type`, `portal_samples_reach_an_aac_speaker`, `a_talk_failure_ends_only_that_session`, `a_talk_session_starts_renews_and_stops_on_the_clients_say_so`, `only_a_send_only_audio_stream_is_a_backchannel_and_g711_is_encoded`; `talk/offer.rs`: `g711_is_preferred_over_aac_in_any_order`, `aac_uses_the_advertised_rate_and_channels`, `unsupported_formats_are_named`, `hostile_sdp_never_panics` and others in that file |
| Serial number, model and MAC address from a camera | A simulated camera | `camera_identity.rs`: `asking_a_device_gives_its_identity_and_survives_a_missing_interface_list`, `onvif_replies_give_the_serial_model_and_mac` |
| Finding a typed-in camera's streams: ONVIF first, else RTSP ports and the usual stream addresses; maker order and main/grid pairing; sizes and codecs from `DESCRIBE` replies; Digest and opted-in Basic sign-in; at most two password-bearing requests the camera does not accept, across ONVIF and RTSP, re-sent ones included, remembered per address for 10 minutes; one check per address; stopping, deadlines and request limits; no password in logs or replies | Simulated ONVIF devices and RTSP servers on loopback, and sample replies | `discovery/detect/tests.rs`: `a_camera_that_answers_onvif_gets_its_onvif_streams_and_no_rtsp_probe`, `only_ports_that_answer_rtsp_get_stream_addresses_tried`, `each_brand_is_found_by_its_own_paths`, `hikvision_paths_give_main_and_grid_with_codec_and_size`, `rejected_credentials_stop_after_two_tries`, `a_wrong_password_costs_two_sign_ins_across_onvif_and_rtsp`, `re_sent_describes_count_in_the_whole_check`, `a_refused_password_is_remembered_for_the_address_until_it_changes`, `one_address_is_checked_once_at_a_time_even_after_stop`, `onvif_never_sends_the_password_in_a_soap_version_the_camera_did_not_understand`, `a_basic_only_camera_gets_no_password_without_the_opt_in`, `cancelling_stops_the_probe_promptly`, `describes_never_exceed_the_concurrency_limit`, `no_password_reaches_logs_statuses_or_errors` and others in that file; `discovery/detect/budget.rs`; `discovery/detect/sdp.rs`; `camera_auth.rs` |
| The steps a check reports; audio codec and sample rate from `DESCRIBE` and `GetProfiles` replies; PTZ from the same `GetProfiles` reply | Sample replies | `discovery/progress.rs`; `discovery/detect/sdp.rs`: `the_first_audio_section_gives_its_codec_and_rate`; `discovery/onvif.rs`: `profiles_give_their_audio_and_whether_the_camera_has_ptz` |
| Turning a Reolink or EZVIZ camera's RTSP on: only the RTSP and ONVIF switches change, HTTPS first and plain HTTP only when allowed, a web page that is not a camera gets no password, the shared two-try budget, stopping, one camera at a time, no password in replies; the EZVIZ sign-in frames, hashes and key exchange | A simulated Reolink web API and EZVIZ port 8000 on loopback, and FIPS-197 vectors | `discovery/setup/tests.rs`: `reolink_rtsp_and_onvif_are_turned_on_and_nothing_else_changes`, `ezviz_rtsp_is_turned_on_and_every_other_switch_is_kept`, `wrong_passwords_share_the_two_try_budget_with_stream_checks`, `a_web_page_is_not_a_reolink_camera_and_gets_no_password`, `plain_http_needs_the_operators_permission`, `stopping_ends_a_setup_promptly_and_one_camera_is_set_up_at_a_time`, `statuses_and_debug_output_never_carry_the_password` and others in that file; `discovery/setup/reolink.rs`; `discovery/setup/ezviz.rs`; `discovery/setup/crypto.rs` |
| Snapshot address pinning; fetching the JPEG with Basic or Digest sign-in | A sample reply and a local web server | `cloud/snapshots.rs`: `snapshot_urls_are_pinned_to_the_camera`, `a_basic_challenge_is_answered_with_basic_credentials`, `a_digest_challenge_is_answered_for_the_same_path_and_query` |

Test files are under [crates/nw-backend/src](../crates/nw-backend/src). The
sequence of SOAP calls that finds a camera's snapshot address
(`GetCapabilities`, `GetProfiles`, `GetSnapshotUri`) is not covered by a test
against a simulated camera; only reading its reply is.

## Getting a camera listed

### The checklist

Test with a published NeuroWatch release, and give a result for each item:
**Works**, **Does not work** or **Not tried**. "Not tried" is a fine answer: a
camera without PTZ or a speaker leaves those items not tried.

About the test:

- **Camera:** make and model, as printed on the camera or its box.
- **Firmware:** the camera's firmware version, from its web page.
- **NeuroWatch version:** **≡ → About NeuroWatch**.
- **Computer:** operating system and version (for example Windows 11, Ubuntu
  24.04, Raspberry Pi OS 64-bit, Docker).
- **Date tested.**

The items:

1. **Search Network:** the camera appears in **Add Camera → Search Network**.
2. **Load Streams:** **Automatic → Load Streams** lists the camera's
   streams with the camera's username and password (say whether it found
   them over ONVIF or RTSP: the dialog says which).
3. **Live main stream:** the camera shown alone (double-click its tile) plays
   its main stream.
4. **Live grid stream:** the camera's tile in a multi-camera view plays its
   grid (sub) stream.
5. **Recording:** with recording on, **Playback** plays what was recorded.
6. **H.265:** with the main or grid stream set to H.265 in the camera, the
   stream records and shows live (say which stream).
7. **PTZ moves:** **PTZ Controls…** pans, tilts or zooms while a button is
   held, and stops on release.
8. **PTZ presets and Home:** saving, going to and deleting a preset, and
   **Home**.
9. **Camera motion events:** with **Edit Camera → Plugins & Events → Use the
   camera's events** ticked, motion in front of the camera makes a motion
   event.
10. **Other camera events:** tampering, line crossing, intrusion or an alarm
    input set up in the camera make events (say which).
11. **Event pictures:** a camera event shows a picture.
12. **Talk:** **Talk…** plays your voice or the test tone through the camera's
    speaker (say which sound format the Talk window showed, for example
    "G.711 µ-law" or "AAC").

Add anything else worth knowing in the notes: the stream codecs and sizes,
settings you had to change in the camera (for example turning on ONVIF or
creating an ONVIF user), and any error message, word for word.

### How to send a report

Open a [camera report](https://github.com/ttheekw/Neurowatch/issues/new?template=camera-report.yml)
on GitHub. The form asks for the items above. Do not include passwords, and
remove any address or camera name you would rather not share.

A camera report is a public GitHub issue, so it shows your GitHub name to
anyone who opens it. The last box in the form, **Show my GitHub name next to
this camera in the list**, starts unticked and only decides what the tested
camera list shows: your name and a link to your report, or **Anonymous** and
no link.

### How a report becomes a row

A maintainer checks that the report names the camera, firmware, NeuroWatch
version and computer, and gives a result for each item, then adds one row to
the [tested cameras](#tested-cameras) table. If the reporter ticked **Show my
GitHub name next to this camera in the list**, the row gives their GitHub name
under **Tested by** and a link to the report under **Report**; if not, it says
**Anonymous** and **Not linked**. Results are copied as reported; **Does not
work** is listed too. A later report for the same camera with another firmware or
NeuroWatch version gets its own row.

---

ONVIF is a trademark of ONVIF Inc. Camera makers' names and model names belong
to their owners; a camera in the list means only that it was tested as its
report says.
