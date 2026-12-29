# Encryption in NeuroWatch

This page lists which of NeuroWatch's connections are encrypted, what it keeps
on your computer, and how each of those files is protected. In short:

- **Connections to NeuroWatch Cloud are encrypted** (TLS). Camera addresses and
  passwords you enter in the web portal are also encrypted from your browser to
  your recorder, so the cloud passes them on but cannot read them.
- **Connections to cameras are encrypted only when the camera offers it**:
  `rtsps://` streams and HTTPS. Plain `rtsp://` and `http://` cameras send video
  and sign-in details unencrypted over your network.
- **Cloud Backup footage is encrypted on the recorder** before it is sent (or
  kept waiting for the backup server), only to a backup key an owner approved
  in a paired browser; the backup server stores only encrypted footage.
  See [NeuroWatch Cloud](#neurowatch-cloud).
- **NeuroWatch does not encrypt recordings, exports, event pictures or its
  settings file on disk.** To protect footage on a stolen or discarded drive,
  use disk encryption: BitLocker on Windows, LUKS on Linux, or encrypted
  network storage. See [Encrypting recordings](#encrypting-recordings).

## Contents

- [Connections (in transit)](#connections-in-transit)
  - [Cameras](#cameras)
  - [The desktop app and the recorder](#the-desktop-app-and-the-recorder)
  - [NeuroWatch Cloud](#neurowatch-cloud)
  - [MQTT and Home Assistant](#mqtt-and-home-assistant)
  - [Alert channels and email](#alert-channels-and-email)
  - [Analytics plugins](#analytics-plugins)
  - [Updates and downloads](#updates-and-downloads)
- [Stored on your computer (at rest)](#stored-on-your-computer-at-rest)
  - [Every location counts](#every-location-counts)
- [Encrypting recordings](#encrypting-recordings)
- [Limits of what NeuroWatch protects](#limits-of-what-neurowatch-protects)

## Connections (in transit)

| Connection | Encrypted | Details |
|---|---|---|
| Camera video, `rtsp://` | No | Video, sound and sign-in travel unencrypted on your network. |
| Camera video, `rtsps://` | Yes (TLS) | A self-signed camera certificate is trusted on first use and pinned. With the camera's transport on TCP (the default), the video travels inside the TLS connection. See [Cameras](#cameras). |
| Camera video over `http://` or `https://` (MJPEG) | Only with `https://` | |
| ONVIF (finding cameras, loading streams, events, PTZ) | Only when the camera offers HTTPS | The password is sent as a digest. The password itself is sent only over HTTPS, or when you allow it for that camera. |
| Camera's own snapshot for the portal's camera tiles | Only over HTTPS | Digest sign-in. The password itself is sent only over HTTPS or when you allow it; otherwise the thumbnail comes from the video stream. |
| Events a camera pushes to the recorder | No (HTTP, port 7681) | Carries event details, no password. Accepted only from that camera. |
| Two-way audio (Talk) | Only with `rtsps://` | Uses the camera's RTSP connection. |
| Desktop app and tray to the recorder, Linux | No (stays on this computer) | A socket only your user can open. |
| Desktop app and tray to the recorder, Windows | No (stays on this computer) | `127.0.0.1`; every request needs your local connection token. |
| Live pictures for the video wall | Not a network connection | Shared memory on the same computer. |
| Recorder to NeuroWatch Cloud | Yes (TLS) | Outgoing only; release builds connect only to `neurowatch.app`. NeuroWatch Cloud can read what the recorder reports. |
| Requests from the web portal (settings, cameras with their addresses and passwords, events, plugins) | Yes, browser to recorder | Signed by an approved browser or phone and encrypted for the recorder inside the TLS connection; the cloud passes them on. See the limit under [NeuroWatch Cloud](#neurowatch-cloud). |
| Live video, playback and Talk in the web portal | Yes (WebRTC) | Starts only when an approved browser or phone asks the recorder. The video is not end to end encrypted: it passes through NeuroWatch Cloud's media server, which can read it. |
| Clips exported from the web portal | Yes (HTTPS) | Uploaded to cloud storage for download. |
| Cloud Backup | Yes (TLS 1.3) | Footage is encrypted on the recorder before it is sent, to the public key NeuroWatch Cloud gives the recorder; the backup server stores only encrypted footage. Not end to end: see [NeuroWatch Cloud](#neurowatch-cloud). |
| Email alerts | Not sent by the recorder | NeuroWatch Cloud sends them; the recorder sends it each event's basics over the cloud link. |
| MQTT broker | Only with **Encrypted connection (TLS)** | Off unless you tick it. |
| ntfy and webhook alerts | Only with an `https://` address | |
| Telegram alerts | Yes (HTTPS) | |
| Analytics plugin on the same computer | No (stays on this computer) | |
| Analytics plugin on another computer (`tls:` or `quic:`) | Yes (TLS 1.3) | |
| Desktop update check | Yes (HTTPS) | |
| Downloads | Yes (HTTPS) | Each release's `SHA256SUMS` file is signed with Sigstore. |
| Archive or recording folder on a NAS | Depends on the share | NeuroWatch writes the files; the operating system's connection to the share carries them. |

### Cameras

**RTSP and RTSPS.** A camera added with an `rtsp://` address sends its video and
sound unencrypted, and NeuroWatch signs in to it over the same unencrypted
connection, in whichever way the camera asks: Basic sign-in sends the password
itself, Digest sign-in sends a hash of it. Anyone who can see that network
traffic can watch the video. Use `rtsps://` (RTSP over TLS) where the camera
offers it, and keep cameras on a network that only they and the recorder use.

For `rtsps://` cameras, NeuroWatch accepts a certificate from an authority the
computer trusts. Any other certificate (most cameras have a self-signed one) is
trusted the first time, and its SHA-256 fingerprint is saved with the camera.
After that, NeuroWatch connects only while the camera presents that same
certificate (or one from an authority the computer trusts), and refuses any
other certificate before it sends the user name and password. The first
connection has nothing to compare with, so add RTSPS cameras over a network you
trust. **Skip certificate check** turns this off for a camera: the connection
is still encrypted, but the camera at the other end is not verified. Details:
[RTSPS cameras and their certificates](../README.md#rtsps-cameras-and-their-certificates).

The video is inside the TLS connection when the camera's transport is **TCP**
(the default). NeuroWatch does not ask cameras for encrypted RTP (SRTP), so
with **UDP** the video packets travel outside the TLS connection: keep RTSPS
cameras on TCP.

**ONVIF.** NeuroWatch talks ONVIF to a camera over HTTP, or over HTTPS when the
camera advertises an HTTPS address. It signs in with a WS-Security password
digest (a hash of the password and a one-time value), not the password itself.
It sends the password itself only over HTTPS, or over plain HTTP for a camera
where you tick **Allow sending the password unencrypted (for older cameras on
plain HTTP)**. That setting is off unless you turn it on. Over plain HTTP the
rest of the ONVIF exchange (stream addresses, events, PTZ commands) is
unencrypted. See [Signing in and safety](onvif.md#signing-in-and-safety).

**The camera's own snapshot (portal thumbnails).** For a linked recorder, a
thumbnail can come from the camera's own JPEG snapshot. NeuroWatch signs in
the same way as its ONVIF client: it answers the camera's HTTP Digest challenge
whenever the camera offers one, and sends the password with HTTP Basic (which
reveals it) only over HTTPS or when **Allow sending the password
unencrypted** is on for that camera. Otherwise it does not send the password:
it skips the snapshot, notes this once in the log, and takes the thumbnail from
the camera's video stream instead.

**Camera events.** Cameras that push their events send them to the recorder
over plain HTTP, to port 7681 (`events.push_port` in `config.json`; 0 turns
push off). These requests carry event details such as motion starting, not
passwords or video. The recorder accepts a delivery only from that camera's
address and only on the address it set up for that camera's subscription. When
a camera cannot push, the recorder asks it for events over its ONVIF
connection, which is encrypted only over HTTPS.

**Two-way audio** uses the camera's RTSP connection, so it is encrypted only for
`rtsps://` cameras.

**Finding cameras** (Search Network) sends no password until you enter one for a
camera you chose.

### The desktop app and the recorder

The desktop app, the tray icon and the `neurowatch` commands talk to the
recorder over a local connection. It is not encrypted, and with the default
settings it never leaves the computer. Only your own user can use it:

- **Linux:** a Unix socket in a folder only your user can open
  (`$XDG_RUNTIME_DIR/neurowatch/control.sock`, the socket `0600` in a `0700`
  folder), and the recorder checks that each connecting program runs as the same
  user.
- **Windows:** TCP on `127.0.0.1:7676`, which only programs on this computer can
  reach. Every request must carry your local connection token, or the recorder
  refuses it without running any of its methods. The token is random, is
  replaced each time the recorder starts, and is kept in
  `%LOCALAPPDATA%\neurowatch\ipc-token-127.0.0.1-7676`, a file whose access list
  names only your Windows account. If Windows does not let NeuroWatch set that
  access list, the file keeps the access of its folder in your profile, and the
  recorder's log says so.
- **`NW_IPC_ENDPOINT`** can move the connection to another address. A TCP
  address there follows the Windows rule (a token on every request), and the
  connection is still unencrypted, so keep it on `127.0.0.1`.

Live pictures for the video wall reach the desktop app through shared memory on
the same computer, not over a network: on Linux, files under `/dev/shm` that
only your user can read (`0600`); on Windows, a shared-memory section in your
session.

**The cloud key with Record from boot (Windows).** On Windows, the recorder's
NeuroWatch Cloud key is encrypted for your Windows account (DPAPI). A recorder
started at boot by **Record from boot** runs as your account but without your
sign-in, so it cannot decrypt the key, and the cloud link waits. When you sign
in, the tray or the window hands the key to the recorder over the local
connection. First the recorder proves it can read your local data folder: the
app writes a one-time random value there, and the recorder answers with a keyed
hash of it. The app then sends the key, with a keyed hash over the request. The
key stays on `127.0.0.1`, protected by the token described above, and the
recorder keeps it in memory only. The keyed hashes show only that the app runs
as your account, as any program of yours does, so the recorder also checks
that the key is its own: its public half must be the one in
`cloud-node/node.pub` (it is not secret). It refuses any other key and goes
on waiting for its own. The recorder saves `node.pub` each time it opens the
key file itself, never from a key it was handed. With **Record from boot**
every start of the recorder runs the startup task, so a key file from an
older version may never be opened by the recorder itself. When `node.pub` is
missing, the app therefore creates it during the handover: after the recorder
has proved itself, from the key the app has just decrypted from the key file
in your session, before it sends that key. The app only creates the file; it
never replaces or follows an existing one. The recorder then checks the key
against the file as always, and takes no key while the file is missing or
cannot be read. Older apps do not create it; the recorder refuses them
before they decrypt anything. See
[Record from boot on Windows](../README.md#recording-before-sign-in-on-windows).

### NeuroWatch Cloud

Linking to NeuroWatch Cloud is optional; a recorder that is not linked sends it
nothing.

- **The link** is one outgoing WebSocket over TLS (`wss://`). Release builds
  connect only to `https://neurowatch.app`, check its certificate against the
  public certificate authorities, and refuse unencrypted addresses. The recorder
  proves who it is by signing each connection and each request with its own
  Ed25519 key; the private key stays on the recorder.
- **What NeuroWatch Cloud can read.** Everything below is encrypted on the way
  and readable by NeuroWatch Cloud once it arrives:
  - for each camera: its name and status, whether it records, its streams'
    codecs, picture size, frame rate and bitrate, and the camera's maker,
    model, serial number and network hardware (MAC) address;
  - which times have recordings, and the recorder's time zone;
  - a short summary of the recorder's health, sent once after it connects and
    while an AI assistant's health check asks: the app version, whether anything
    is under pressure, the video decoder's name, each camera's state, and each
    drive's size and free space (no names, folders or programs);
  - event notices for email alerts (see
    [Alert channels and email](#alert-channels-and-email));
  - the recorder's current public encryption key, and a statement of its
    approved device list signed by the recorder (a counter and a hash: no
    device, user or role);
  - the removals and role changes NeuroWatch Cloud itself sends, and the
    recorder's answer to each device change the cloud kept for it (accepted,
    unchanged, or the reason it was refused) (below).

  Camera addresses, user names and passwords are not part of any of these.
  What linking sends is also listed under
  [Privacy and responsible use](../README.md#privacy-and-responsible-use).
- **The web portal's settings, camera management, event and plugin requests
  are encrypted end to end, and served only for approved browsers and
  phones.** These requests (settings and alert channels, cameras and PTZ,
  events, plugins, camera tile pictures, live diagnostics, and the approved
  devices themselves) are signed with your
  browser's own device key (Ed25519) and encrypted by your browser for your
  recorder (ephemeral X25519, HKDF-SHA256, AES-256-GCM); the recorder encrypts
  its answer for that browser only. NeuroWatch Cloud passes them on but cannot
  read them. The small pictures on a recorder's page and its diagnostics are
  answers to such requests; the recorder never uploads them by itself. Your
  browser keeps the last picture of each camera until you sign out, unless your
  organization turns that off.
  The recorder refuses a
  request that arrives unencrypted, that is not signed by a browser or phone on
  its own list of approved devices, that the device's role does not allow,
  that is not fresh, or that it has already received. For freshness the
  recorder checks that a request's `exp` is at most 300 seconds after its
  `iat` and that it carries a current freshness value (the value changes every
  2 minutes, and a value stays acceptable for a short while after it is
  replaced); it does not compare `exp` with a clock. Who asks, and with which
  role, comes from the recorder's list, never from NeuroWatch Cloud or the
  request. The recorder never sends a stored camera password back to the
  portal.

  **Approving a browser or phone.** A local administrator makes a pairing code
  at the recorder: in the desktop app under **Settings → Cloud → Approved
  browsers and phones** (choose the role and whether it is a browser or a
  phone, then **Create pairing code**), or with `neurowatch cloud pair
  [--role owner|admin|viewer] [--kind browser|phone]` on the recorder's
  command line, which prints the QR code in the terminal (both use the
  `cloud.devices.pair_code` method of the local connection). Each shows the
  code (16 characters), its QR code and pairing link, the role and device it
  approves, and the recorder's fingerprint; **Cancel code** or `neurowatch
  cloud pair --cancel` ends it early. A code is valid for 10 minutes and for
  one device, and five wrong tries end it. The browser proves it knows the code; the recorder adds
  the browser's key to its list with the code's role (owner, admin or viewer;
  without a choice, the first device is an owner and later ones viewers) and
  answers with proof that it knows the same code (a keyed hash under the code,
  HMAC-SHA256), together with its encryption key and the statement of its
  list, both signed with its identity key. So the browser learns the
  recorder's keys from the recorder rather than from NeuroWatch Cloud. Every
  pairing the recorder refuses before the code matches gets the same answer,
  whatever the reason, so a browser without the code cannot tell whether one
  is active; the reason is only in the recorder's own log, which never shows
  the code. The recorder's fingerprint
  (`XXXXX-XXXXX-XXXXX-XXXXX`) is shown with the code, in its link status, in
  **Settings → Cloud** and by `neurowatch cloud status`; check that the
  portal shows the same one when you pair.
  Owners can then add, remove and change devices from the portal, each change
  signed by their own device; a local administrator can do the same at the
  recorder: **Settings → Cloud** lists every approved device with its role,
  user and whether it is active or expired, and can change its role or
  remove it, and so can `neurowatch cloud devices`, `neurowatch cloud
  set-role DEVICE_ID ROLE` and `neurowatch cloud revoke DEVICE_ID`
  (`cloud.devices.list`, `set_role`, `revoke`). NeuroWatch Cloud
  itself can remove a browser or phone or lower its role (for example when its
  user leaves the organisation), but cannot add one or raise a role.

  **Changes made while the recorder is offline.** NeuroWatch Cloud keeps
  device changes made while the recorder cannot be reached, and the recorder
  fetches them when it connects, when the cloud tells it something is
  waiting, and about once a minute while linked (a signed request over HTTPS
  that names its current list). Each kept change is either exactly as an
  approved device or the recovery key signed it, which the cloud cannot make
  or alter, or one of the cloud's own removals and lower roles above. A
  device may sign only the changes its role allows online (an owner any, an
  admin adding viewers, anyone adding their own devices up to their own
  role). The recorder checks each one as it checks a change sent while it is
  online: signature, that it is for this recorder, its key, organisation and
  current list, that it was not used before, who may make it, removed keys,
  and approval time limits. Within each fetch the signed changes come
  first, then the cloud's; when a fetch brings the most signed changes it
  takes at once (16), more may be waiting, so the cloud's changes are left
  for a later fetch and the recorder fetches again straight away. So a
  removal by the cloud never comes before an older signed change. It sends
  back only an accepted, unchanged or refused answer for each, never the
  list. A change for an earlier list (for example, one made before a reset)
  is refused. While the list is rolled back or damaged, the recorder fetches
  and answers nothing. In the audit log, a fetched change is marked
  `"queued"` and shows the device that signed it, or NeuroWatch Cloud for
  its own.

  Each fetch also carries the signed statement of the list as it is before
  the fetched changes, and each set of answers the statement right after
  them (the same counter and hash the configuration pull carries). If a
  recorder's whole disk is put back to an earlier copy, its database and
  `devices.anchor` go back together and the recorder cannot tell; the
  portal sees the lower counter and can send again the removals and lowered
  roles the recorder had already accepted. These apply again like new ones:
  only approvals have time limits, so an old removal is never refused for
  its age.

  **Limited AI assistants.** An AI assistant (an MCP client) can be
  approved on the list as its own device (`kind: "mcp"`) with its own
  Ed25519 key, a role and a policy: which requests it may make (from a fixed
  list: list cameras, rename them and change their recording settings,
  remove a camera, search for cameras and add one, read events and their
  pictures, take a snapshot, read and change alert rules), whether it may
  see pictures, and which cameras (every camera, or some). It is added from
  the portal by an owner, or by a browser or phone for its own user at the
  same role or lower, or at the recorder (`cloud.devices.add_assistant`),
  and its approval lasts at most 30 days. Only a browser or phone of the
  user who approved it, with a role at least the assistant's, can renew it
  (a user whose role was lowered below the assistant's cannot keep it
  going), up to 7 days after it expired, at most
  30 days ahead each time and never past 180 days after it was first
  approved; after that it is approved again as a new device. Its user's
  devices may narrow its policy; a wider one needs an owner device or a
  local administrator (`cloud.devices.set_policy`). NeuroWatch Cloud can
  remove it but never add one, widen a policy or extend an approval, and an
  assistant can never change the list itself.

  An assistant's requests are encrypted and signed like a browser's, and
  the recorder checks each one against the list and the policy, field by
  field, before it runs: an expired assistant gets `device_expired`, and a
  request or field outside its policy is refused with a stable code.
  Answers carry only named fields, never stream addresses, camera logins,
  IP or MAC addresses, file paths, alert channel settings or privacy mask
  details; free text is cleaned of anything that looks like an address. An
  assistant changes alert rules only, never channels. A one-time
  confirmation signed by a trusted browser or phone whose role allows the
  request is needed to remove a camera; for any change of a camera's
  recording settings that records less at any minute of the week
  (continuous before events before off, judged over the whole weekly
  schedule), switches its recording off, or shortens the padding around
  events or how long footage without events is kept; and for any change of
  alert rules that removes or turns off an enabled rule or changes it in
  any way but a strictly wider one (more kinds, plugins, cameras, channels
  or hours, a shorter quiet time). Renaming a camera, recording or keeping
  more, adding rules and turning a rule on need none. The confirmation
  (`approve`) is bound to this recorder, its
  list, the assistant and the exact request, valid at most 10 minutes, used
  once). Each assistant may make 60 requests a minute, and the login of a
  camera found by a search can be tried 5 times in 15 minutes. Every
  request, allowed or refused, is in the audit log as **AI assistant
  (label) via NeuroWatch Cloud**. An assistant server on the recorder's
  computer can call `mcp.call` on the protected local connection with the
  assistant's device id instead; the same checks apply and the audit log
  says **on this computer**.

  **The AI assistant on this computer.** `neurowatch mcp` is such a
  server: an AI app on the recorder's computer (an MCP client) starts it
  and talks to it over standard input and output, and nothing it asks or
  receives passes through NeuroWatch Cloud. It is off until a local
  administrator turns it on, with `neurowatch mcp enable` or in
  **Settings → Cloud → AI assistant on this computer**. That adds an
  assistant device to the list (`cloud.devices.add_assistant`, for at most
  30 days) with the policy chosen there: view (cameras, events and alert
  rules) or manage (also renaming cameras and changing their recording,
  searching for and adding cameras and changing alert rules), pictures only
  when allowed, and every camera or some. Its key is made on that computer
  and its private half is thrown away at once, so the device can be used
  only through the protected local connection, never through the cloud.
  The computer keeps only whether the server is on and the device's id,
  name, policy and expiry, in `local-assistant.json` in the user's
  NeuroWatch state folder, readable by its owner only. Turning it off
  (`neurowatch mcp disable`) removes the device; renewing it replaces the
  device with a new one. No browser or phone takes part, so the server
  never sends a confirmation: removing a camera, making a camera record or
  keep less, and removing, turning off or narrowing an alert rule are
  refused (`confirmation_required`) and are done in the desktop app
  instead. The list exists only while the recorder is
  linked, so the AI assistant on this computer needs a linked recorder; on
  an unlinked one it says so and does nothing. The protected local
  connection is open to every program of the same user on that computer:
  the policy limits what an AI app asks through this server, not what that
  user's other programs can do.

  **The list belongs to the recorder.** It is kept in `neurowatch.db` as a
  hash chain of its changes, its latest position is also written to
  `cloud-node/devices.anchor`, and every answer carries a statement of it
  signed by the recorder, so a browser notices a list that went back. If the
  database holds less than the anchor (for example, after restoring an older
  copy), the recorder serves none of these portal requests until a local
  administrator resets the list: **Settings → Cloud** then says so and offers
  **Reset device list**, and `neurowatch cloud status` and `neurowatch cloud
  devices` warn and name `neurowatch cloud devices --reset --yes`
  (`cloud.devices.reset`). Every browser and phone is then paired again. A reset also replaces the recorder's encryption
  key at once and starts a new freshness value, so a request sent before the
  reset cannot be used after it, even by a browser paired again. From the
  moment the reset empties the stored list, the old list is no longer served;
  if the reset cannot finish, portal requests stay refused until it is made
  again. Unlinking removes the list, and a new link starts an empty one. The
  recorder's encryption key (`cloud-node/sealing.key`) is separate from its
  identity key, which vouches for it; it is replaced every 30 days, on every
  new link and at every reset. Approvals and their expiry, and the times the
  list records, follow the recorder computer's own clock, not the time
  NeuroWatch Cloud reports. Every change to the list is written to the audit
  log.

  This protects your recorder from a cloud that passes messages on, even one
  that tampers with them: it cannot read the requests, add a device or make a
  request a device did not sign. It has a limit: the encryption runs in the
  portal page your browser loads from NeuroWatch Cloud. A compromised portal
  could serve a page that reads what you type, or that uses your approved
  browser's key while the page is open. It would still not receive the camera
  passwords stored on the recorder: answers never include them, and pointing a
  camera at a different address from the portal needs its user name and
  password entered again.
- **Live view, combined streams, playback, Talk and clip exports start only when
  an approved browser or phone asks.** NeuroWatch Cloud arranges the connection,
  but the recorder starts nothing on its word alone. It needs a request signed
  by a device on its own list and encrypted for it, that names exactly what to
  start: a view of one camera, live or recorded (`media.watch`, any role); the
  one viewer who may talk through a camera (`media.talk`, owner or admin); or
  one clip with its camera and exact times (`media.export`, owner or admin). The
  request to watch travels inside the message that starts the view. The recorder
  accepts it once, within a few minutes of its making, for one viewing session,
  which NeuroWatch Cloud names. Permissions are kept in memory only, for at most
  65 minutes. What this does not cover: once an approved browser has asked to
  watch, and until that permission ends (also after the browser has stopped),
  whoever controls NeuroWatch Cloud could watch that same camera live, or, for a
  playback, its recordings at any time; and during a Talk they could replace the
  sound.
- **Which key backups are encrypted to, and which hosted plugins get your
  cameras, are approved by an owner** in a browser or phone paired as owner. The
  recorder takes neither on NeuroWatch Cloud's word. For a plugin NeuroWatch
  hosts, the approval names the plugin's server key, what it may do and each
  camera; another key, more rights or another camera waits for a new approval. It
  is per recorder, is kept until an owner withdraws it (also when the device that
  gave it is removed), and ends when the recorder is unlinked or its device list
  is reset. Two limits: the plugin itself sees the video you approved it for, and
  your browser learns the plugin server's key from NeuroWatch Cloud, so it shows
  you which key you approve but cannot prove whose it is.
- **Live video, playback and Talk** in the web portal use WebRTC through
  NeuroWatch Cloud's media server. Each leg (recorder to media server, media
  server to browser) is encrypted, as WebRTC always is, but the video is not
  encrypted end to end: the media server that forwards it can read it.
- **Clip exports** from the web portal are uploaded over HTTPS straight to cloud
  storage, then deleted from the recorder. An exported clip is not encrypted end
  to end; the portal says so where you export and share.
- **Cloud Backup** (optional, per camera) connects over QUIC or TLS over TCP,
  both TLS 1.3. The recorder writes each minute of a camera's video (and its
  sound, if the plan includes it) as an MP4 file and encrypts it as it is
  written, before anything leaves the recorder (AES-256-GCM with a new key for
  every file, that key encrypted to the camera's backup key with X25519). The
  backup key is one your browser makes; NeuroWatch Cloud keeps only its public
  half and names it in the ticket the recorder gets for the backup. The recorder
  uses it only once an owner has approved that key in a paired browser, which
  needs the key itself. The backup
  server stores only encrypted footage, and without the secret half the
  footage cannot be opened or recovered.
  - **Nothing is sent unencrypted.** A camera whose ticket has no valid backup
    key is not backed up, and its status says **No valid Cloud Backup key for
    this camera: set it up in the portal** (after a while this raises a Cloud
    Backup failed event). One whose key no owner has approved on this recorder
    is not backed up either, and says so. A backup server that does not take encrypted footage
    gets nothing, and the status says **The backup server needs an update.**
  - **A new key** in a later ticket is used, once an owner has approved it,
    from the next keyframe: the file
    being written ends under the old key, the next one starts under the new
    key, and the camera's backup status shows the change with both keys'
    fingerprints.
  - **What the backup server sees:** each file's name (camera, date and
    time), when it starts and ends, how many pictures it holds, its size, the
    codec and picture size, the frame rate the recorder measured and whether
    it holds sound. It cannot see the pictures or hear the sound. For a
    camera backed up as [event clips](cloud-backup.md), it also sees when
    each clip starts and ends, and so when the camera saw motion or a
    detection, and the times between clips, which the recorder reports as
    time with no footage.
  - **On the recorder**, the newest few seconds of a backed-up camera's video
    are held unencrypted in memory while they are encrypted, never on disk.
    A camera backed up as event clips also holds its pre-roll (5 seconds by
    default, at most 60 and 32 MB) unencrypted in memory between clips.
  - **While the backup server cannot be reached**, the recorder keeps the
    footage waiting to be sent on its own disk, already encrypted. Footage an
    earlier version kept there unencrypted is deleted when the recorder starts,
    not sent, and reported to the backup server as missing.
  - **What this does not cover:** the page where you make and approve the key is
    served by NeuroWatch Cloud (see the limit above), and what the backup server
    sees is listed above.

  See [Privacy and responsible use](../README.md#privacy-and-responsible-use).

### MQTT and Home Assistant

MQTT (**Settings → Home Assistant**) sends events, camera states and each
camera's latest event picture to your broker. It is encrypted only when
**Encrypted connection (TLS)** is ticked, which is off unless you tick it (the
usual TLS port is 8883). With TLS on, the broker's certificate is checked in
one of three ways:

- **Nothing more set:** against the public certificate authorities, with the
  usual checks that the certificate names the broker's address and is in date.
- **CA certificate** (a PEM file): only certificates signed by that authority,
  with the same name and date checks. The file is read each time the
  connection is set up.
- **Certificate fingerprint** (SHA-256): only that exact certificate, for a
  self-signed broker certificate. Its name and dates are not checked; the TLS
  handshake still proves the broker holds that certificate's private key.
  **Test Connection** shows the fingerprint of a certificate it does not trust
  and offers to enter it for you. It sends no user name or password to that
  broker first. Compare the fingerprint with the broker's own: on a network
  someone else controls, the certificate shown could be theirs.

Use a CA certificate or a fingerprint, not both. If a user name or password is
set and TLS is off, **Settings → Home Assistant** warns that they are sent
without encryption, and the recorder notes it once in its log (without the user
name or password) when it connects. Setup:
[Home Assistant and MQTT](../README.md#home-assistant-and-mqtt).

### Alert channels and email

ntfy, Telegram and webhook alerts are sent by the recorder over HTTP or HTTPS
and may include the event's picture. Telegram is always reached over HTTPS. ntfy
(`https://ntfy.sh` unless you enter another server) and webhooks use the address
you enter: an `http://` address sends the alert, its picture and its token
unencrypted. The recorder does not follow redirects, so alert data goes only to
the address you entered. Desktop notifications stay on the computer.

The recorder sends no email. For a linked recorder, NeuroWatch Cloud sends
email alerts. For the events an email rule asks for, the recorder sends
NeuroWatch Cloud only each event's number, kind, source, camera and start time
(and, for a plugin's event, the plugin's id and its label), over the encrypted
cloud link: no picture or detail text. With no email rules it sends none.

### Analytics plugins

A plugin on the same computer connects through a local socket (or `127.0.0.1`)
without encryption, as the data does not leave the computer. A plugin on
another computer connects with `quic:` or `tls:`, both TLS 1.3. An
administrator must approve its key and permissions before it receives any
video. Plain TCP is accepted only on `127.0.0.1` or `::1`. See
[Identity and approval](technical/plugins.md#identity-and-approval). A plugin
that NeuroWatch hosts gets a camera's video only after an owner approved it from
a paired browser: see [NeuroWatch Cloud](#neurowatch-cloud).

### Updates and downloads

The desktop app checks `https://neurowatch.app` over HTTPS for a newer version.
It downloads and installs nothing itself: the update button opens the downloads
page in your browser. See [Desktop update notices](desktop-updates.md).

Downloads are served over HTTPS. Each release includes a `SHA256SUMS` file
signed with Sigstore, which you can use to check a download; see
[Checking a download](../README.md#checking-a-download).

## Stored on your computer (at rest)

NeuroWatch keeps its files in a few folders. On Linux, `~/.config/neurowatch`
(settings) and `~/.local/share/neurowatch` (local data); on Windows,
`%APPDATA%\neurowatch` and `%LOCALAPPDATA%\neurowatch`. In Docker, the `/data` and
`/recordings` volumes. "Owner-only" below means file mode `0600` (folders
`0700`) on Linux, set by NeuroWatch.

| What | Where | Encrypted by NeuroWatch | Protection |
|---|---|---|---|
| Recordings | The recording folder (by default `~/Videos/neurowatch`), each other recording drive (**Settings → Recording → More Drives**), and each camera's own folder if set | No | The operating system's file permissions for the folder. |
| Recordings in the failover folder | **Settings → Recording → Failover Folder** (`recording.failover_path`) | No | As above. |
| Archived recordings | **Settings → Archive** folder, for example on a NAS | No | As above, and the share's own settings. |
| Exported clips (MP4, manifest, signature, drawings file) | Where you save them; portal exports in the local data folder's `exports` until uploaded | No | As above. Signed exports show whether the files changed; they do not hide the video. See [Signed exports](signed-exports.md). |
| Event pictures (JPEG) | Local data folder, `events` | No | Inside the local data folder, which is owner-only on Linux. |
| Cloud Backup footage waiting to be sent | Local data folder, `backup-outage` | Yes: encrypted to the camera's backup key before it is kept (file names, times and sizes are not) | Inside the local data folder, which is owner-only on Linux. Footage an earlier version kept there unencrypted is deleted when the recorder starts. |
| Recording index, events, audit log and the browsers and phones approved for the web portal | Local data folder, `neurowatch.db` | No | Owner-only on Linux. |
| Plugin drawings history | Local data folder, `overlays.db` | No | Owner-only on Linux. |
| Settings (`config.json`) with camera addresses, user names and passwords, the MQTT password, alert tokens and webhook addresses, plugin settings | Settings folder | No (camera passwords are base64-encoded, which anyone can decode) | Owner-only on Linux; on Windows, the access of your profile folder. |
| Local account passwords | In `config.json` | Stored only as salted PBKDF2-HMAC-SHA256 hashes | As `config.json`. |
| Two-step sign-in secrets | In `config.json` | Yes: AES-256-GCM, key in `accounts/two-step.key` | See the key files below. |
| Directory sign-in service account password (LDAP / Active Directory) | In `config.json` | Yes: AES-256-GCM, key in `accounts/directory.key` | See the key files below, and [Directory sign-in](directory-sign-in.md). |
| Single sign-on client secret (OpenID Connect) | In `config.json` | Yes: AES-256-GCM, key in `accounts/oidc.key` | See the key files below, and [Single sign-on](oidc-sign-in.md). The tokens a sign-in gets are kept in the recorder's memory only. |
| SAML single sign-on settings (SAML 2.0) | In `config.json` | No: they hold no secret. SAML sign-in stores only the IdP's public signing certificates, and this recorder signs nothing | As `config.json`. See [Single sign-on (SAML 2.0)](saml-sign-in.md). Assertions are checked and never stored. |
| Key files: `accounts/two-step.key`, `accounts/directory.key`, `accounts/oidc.key`, `export-signing.key`, `cloud-node/node.key`, `cloud-node/sealing.key`, plugin credentials in `plugins/` | Settings folder | Windows: yes, with DPAPI for your Windows account. Linux: no | Owner-only on Linux, where the recorder refuses a key file that others can read. |
| Cloud link state (`cloud-node/cloud-state.json`), the approved device list's anchor (`cloud-node/devices.anchor`) and the cloud key's public half (`cloud-node/node.pub`) | Settings folder | No (holds no key) | Owner-only on Linux. |
| Local connection token (Windows, or a TCP `NW_IPC_ENDPOINT`) | Local data folder, `ipc-token-…` | No | Owner-only on Linux; on Windows, an access list naming only your account. |
| Floor plans (your site pictures, not camera pictures) | Settings folder, `floor-plans` | No | Owner-only on Linux. See [Where plans are kept](floor-plans.md#where-plans-are-kept). |
| Logs | Linux `~/.local/state/neurowatch/logs`, Windows `%LOCALAPPDATA%\Neurowatch\logs`, and the desktop app's log in the local data folder | No | Owner-only on Linux. Logs can contain camera addresses, so check a log before you share it. |
| Pictures for the web portal's camera tiles | Memory only | | Not written to disk. |

DPAPI ties a key file to your Windows account: copied to another computer or
account, it cannot be opened. It does not keep the key from programs running
as you. On Linux the key files are protected only by their permissions, so
anyone who can read your files (or root) can read them.

### Every location counts

Footage and pictures end up in more than one place. If you protect recordings,
protect all of these:

- the recording folder, and each camera's own folder if you set one;
- the **failover folder**, which holds every recording made while the recording
  folder could not be used (these recordings stay there);
- the **archive** folder;
- the folders you save **exported clips** in, and NeuroWatch's own `exports`
  folder;
- the **local data folder**: event pictures, the database (events and audit
  log) and Cloud Backup footage waiting to be sent;
- the **settings folder**: `config.json` with camera passwords, the key files
  and floor plans;
- copies: backups of these folders, and files saved with **Export Config…**
  (a copy of `config.json`, camera passwords included);
- on Docker, the host folders behind `/data` and `/recordings`.

## Encrypting recordings

NeuroWatch writes recordings as ordinary files and does not encrypt them. Use
encryption below NeuroWatch for every location above:

- **Windows:** turn on BitLocker (or Device Encryption) for the system drive and
  every drive NeuroWatch records, fails over or archives to.
- **Linux:** use LUKS full-disk encryption (usually chosen when installing the
  system), or a LUKS-encrypted data drive for recordings.
- **NAS:** use encrypted volumes on the NAS, and an encrypted connection to the
  share where the NAS supports one.
- **Docker:** encrypt the host drives behind the `/data` and `/recordings`
  volumes.

What disk encryption covers:

- It protects a drive that is switched off, removed or thrown away.
- While the computer runs and the drive is unlocked, the recorder and anyone who
  can use your account (or an administrator or root) can read the files as
  usual, so keep the computer account secure too.
- A recorder that must start recording on its own, for example after a power
  cut, cannot wait for someone to type a disk password, so its disk is usually
  unlocked automatically (BitLocker with the computer's TPM only, or a LUKS key
  stored on the computer). A stolen computer set up that way still starts and
  unlocks its disk, and the footage is then protected only by the computer's
  sign-in. Choose between unattended recording and a start-up password
  knowingly.

If a recording drive must be unlocked by hand when the computer starts,
NeuroWatch does not record to it until it is unlocked: until then it treats the
recording folder as missing (and records to the failover folder, if that is on
a drive that is already unlocked). With **Record from boot** on Windows, keep
recordings on a local drive that BitLocker unlocks automatically; a recorder
started that way can reach only this computer's own drives.

The effect of disk encryption on NeuroWatch's recording has not been measured.
After turning it on, check that recording keeps up in **≡ → Diagnostics**.

## Limits of what NeuroWatch protects

- **Recordings, exports, event pictures, databases and settings are not
  encrypted by NeuroWatch.** Anyone who can read the files can read their
  contents.
- **Camera passwords are stored readable in `config.json`** (base64 is not
  encryption). On Linux the file is owner-only; on Windows it has the access of
  your profile folder. Protect the computer account, and do not share the file
  or an **Export Config…** copy.
- **Plain `rtsp://` and `http://` cameras** send video and sign-in details
  unencrypted. NeuroWatch cannot add encryption the camera does not offer.
- **NeuroWatch Cloud can read what the recorder reports to it** (camera names,
  status and hardware, a short health summary and event notices). See
  [NeuroWatch Cloud](#neurowatch-cloud).
- **Video in the web portal is not encrypted end to end:** NeuroWatch Cloud's
  media server can read live video.
- **Cloud Backup hides the footage, not its outline.** The backup server sees
  when each backed-up minute starts and ends, its size, and its codec and picture
  size. If you lose the backup key, nobody can open the footage.
- **End-to-end encryption of portal requests relies on the portal page that
  NeuroWatch Cloud gives your browser.** See the limit under
  [NeuroWatch Cloud](#neurowatch-cloud).
- **Camera events are encrypted only over a camera's HTTPS ONVIF connection.**
  Events a camera pushes to port 7681 are always plain HTTP; events the
  recorder asks for travel over the camera's ONVIF connection.
- **The local connection is not encrypted.** It stays on the computer unless
  `NW_IPC_ENDPOINT` points it elsewhere.
- **MQTT, ntfy and webhooks** are encrypted only when you set them up with TLS
  or an `https://` address.
