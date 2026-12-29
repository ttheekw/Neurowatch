# Analytics plugins

Analytics execute in separate daemons. The recorder connects, sends the camera's compressed
H.264/H.265 access units, and accepts bounded events, status and drawings. It never starts a
decoder, scaler or colour converter for analytics. Motion detection is the NeuroWatch Motion
plugin (`nw-motion`), a separate install like any other plugin; camera-side ONVIF events remain
independent.

## Install and approve

NeuroWatch does not ship or start `nw-motion` (since 0.1.8; until then its packages bundled a copy
the recorder ran as a child). Install it with one click on the Plugins page
([below](#one-click-setup-of-neurowatch-motion-and-neurowatch-detect)), or from its own release
and add it on the Plugins page: on the same computer it listens on its default address (`unix:$XDG_RUNTIME_DIR/neurowatch/plugins/nw-motion.sock`,
Windows `pipe:\\.\pipe\neurowatch-motion`), which **Add Plugin…** → **Local** finds. Configurations from
the bundled era keep their Motion server (`nw-motion-bundled`) and bindings, pointed at that
default address without the old automatic approval (`plugin_host/legacy_motion.rs`), so an
installed Motion connects and is approved once. Older built-in detector settings
(builtin/both/legacy-enabled) still become bindings to it before config deserialization; ONVIF,
event recording, sensitivity, timing, zones and low-CPU settings survive.

`nw-motion` is developed in its own repository, [Neurowatch-Motion](https://github.com/ttheekw/Neurowatch-Motion), whose release workflow
publishes its builds, on the same computer as NeuroWatch or on another machine:
a Windows x86_64 installer (`nw-motion-windows-x86_64-setup.exe`) and portable zip, and Linux
x86_64/arm64 `.deb`, `.rpm`, `.tar.gz` (plus Arch on x86_64),
each installed and checked in clean containers before publishing. They carry NeuroWatch's own
GStreamer build (`scripts/build_release_gstreamer.sh`, pinned by that repository's
`neurowatch.ref`), only the plugins the analysis uses, found through the binary's DT_RPATH and
its own registry. `nw-motion --check` lists any GStreamer element its pipelines need that is
missing (`appsrc`, `appsink`, `h264parse`, `h265parse`, `decodebin`, `videorate`, `videoscale`,
`videoconvert`, `avdec_h264`, `avdec_h265`); its release checks run it on each package.

### One-click setup of NeuroWatch Motion and NeuroWatch Detect

The desktop Plugins page (administrators only) shows NeuroWatch Motion (`nw.motion`, from
[Neurowatch-Motion](https://github.com/ttheekw/Neurowatch-Motion)) and NeuroWatch Detect
(`nw.detect`, from [Neurowatch-Detector](https://github.com/ttheekw/Neurowatch-Detector)): as full
cards above **Add Plugin…** while the recorder has no plugins, else as a compact row, one line per
plugin, at the top of the list. The buttons are **Install and Enable** (nothing installed),
**Enable** (a copy installed but not added or not approved), and for a copy NeuroWatch installed
**Check for Update** / **Update to X** and **Uninstall…** (on Windows, while its program matches
NeuroWatch's receipt). On Linux, **Reinstall** appears if its program no longer matches what
NeuroWatch installed. Admin RPC: `plugins.official.list`, `plugins.official.run {plugin,
action: enable|install|update|uninstall}` → `{job}`, `plugins.official.job`, `plugins.official.cancel`
and `plugins.official.check_update`. The recorder runs one such job at a time; each install, update
and uninstall is written to the audit log as the user who started it. Through NeuroWatch Cloud the
recorder accepts these five methods only end-to-end encrypted and only from a browser or phone that
its own list approves as an owner or admin (never as the cloud or the browser claims); each passes on
only its own fields, and the audit log names that portal user and device.
Published for Windows x86_64 and Linux x86_64/arm64; other systems show why not.

**Enable** starts an installed copy that is not running (Linux: the package's systemd user unit,
`systemctl --user start nw-motion.service` / `nw-detect.service`; Windows: the plugin's launcher in
its install folder), adds it at its default address (or reuses the server already there, whatever its
id, keeping its bindings) and approves its key **only when every check passes**, on one connection:

1. the server's address is the plugin's default local address (`unix:` socket under
   `$XDG_RUNTIME_DIR/neurowatch/plugins/`, Windows `pipe:\\.\pipe\neurowatch-motion` /
   `neurowatch-detect`), never `tcp:`, `tls:` or `quic:`;
2. its signed hello verifies and names that plugin at version 0.2.3 (Motion) / 0.1.1 (Detect) or
   later, the first releases whose checksums are signed;
3. the program behind that connection is an installed copy of that plugin run by the recorder's own
   user: the Linux package's `/opt/nw-motion|nw-detect/bin/…` (root-owned, not writable by others),
   or NeuroWatch's own copy while its program still matches the SHA-256 NeuroWatch recorded when it
   installed it (Linux under `~/.local/share/neurowatch/plugins`, Windows under
   `%LOCALAPPDATA%\Programs\NeuroWatch Motion|NeuroWatch Detect`). A copy you installed separately
   with the plugin's own Windows installer, or one changed since NeuroWatch installed it, is not
   approved automatically: the folder is writable by the user, so its place says nothing about the
   program in it. It is added and waits for an administrator, with the reason (NeuroWatch has no
   record of installing it, or the program is not the copy NeuroWatch installed);
4. it asks for no permission beyond the ones that plugin needs (`video`, `events`, `overlays`,
   `decoded_frames`, and for Motion `web_ui`).

The approval is the same one an administrator gives with **Approve Key and Permissions**, written
only after the recorder's own connection shows the key that was checked. When a check fails the
plugin stays added and waits for an administrator, with the reason; nothing is approved. Nothing is
approved without an administrator's click: Enable, or Install and Update, which end with Enable. A
plugin already added at another address, or from another computer, is left alone.

**Install and Update** download from GitHub only, and only when an administrator clicks:

- The latest release: `HEAD https://github.com/<repository>/releases/latest`, whose redirect must
  name a `vX.Y.Z` release tag of that repository (pre-releases are never used). Its `SHA256SUMS` and
  `SHA256SUMS.sigstore.json` (at most 64 KiB each) are checked offline against a Sigstore trust root
  built into NeuroWatch, for the identity of that repository's
  `.github/workflows/release.yml` at that tag; then the release file for this computer
  (`nw-<plugin>-linux-x86_64.tar.gz`, `nw-<plugin>-linux-arm64.tar.gz` or
  `nw-<plugin>-windows-x86_64-setup.exe`, at most 128 MiB) is downloaded and its SHA-256 compared
  with the signed one before anything is installed.
- Hosts: `https` to `github.com`, and through at most five redirects to `objects.githubusercontent.com`
  or `release-assets.githubusercontent.com`; nothing else. User agent `NeuroWatch-PluginInstall`, with no
  version and nothing about the computer, the user or the cameras. Connecting may take 15 s; a
  download that receives nothing for 60 s, or takes over 10 minutes, fails. `HTTPS_PROXY`,
  `ALL_PROXY` and `NO_PROXY` (and on Windows the system proxy) are used. Certificates: the built-in
  web roots plus the computer's own, so an inspecting proxy whose certificate is installed works; the
  signed checksums still decide what is installed.
- The download goes into a private folder for the job (`$XDG_CACHE_HOME/neurowatch/plugin-downloads`,
  Windows `%LOCALAPPDATA%\NeuroWatch\plugin-downloads`), removed when the job ends. **Cancel**
  works until installing begins.
- **Check for Update** sends the one `HEAD` request above. Listing the plugins never goes online.

Where NeuroWatch installs them:

- **Linux:** per user, without administrator rights, from the portable archive: into
  `~/.local/share/neurowatch/plugins/<program>/<version>/` (`$XDG_DATA_HOME`), with a receipt
  (`install.json`) and a `current` link to the version in use. The archive is unpacked with strict
  limits (no absolute paths, `..`, device files or links leaving it) and the program's `--check` must
  pass before it is switched in. NeuroWatch writes a systemd user unit,
  `~/.config/systemd/user/<program>.service` (`$XDG_CONFIG_HOME`), marked as NeuroWatch's on its first
  line, enables it (`WantedBy=default.target`, so it starts with the user's session) and restarts it.
  A unit file without that mark is never written over or removed. A systemd user session is required.
  On Update, the old version comes back if the new one does not answer, and older version folders
  are removed once it does. Install is refused while the plugin's Linux package is installed (use
  Enable; the package manager updates it).
- **Windows:** the plugin's own per-user installer, run silently (`/VERYSILENT /SUPPRESSMSGBOXES
  /NORESTART /SP- /CLOSEAPPLICATIONS`): it installs into `%LOCALAPPDATA%\Programs\NeuroWatch Motion`
  (or `NeuroWatch Detect`), adds its own sign-in start-up and its own entry in Windows' installed
  apps. The file is hashed again through a handle that stops it being changed until it runs; Windows
  refusing to run it (antivirus, Smart App Control, policy) is reported as such. NeuroWatch keeps a
  receipt with the installed program's SHA-256 in `%LOCALAPPDATA%\NeuroWatch\plugins\<program>\`; a
  copy NeuroWatch cannot confirm as the one it installed (no matching receipt) is updated and
  removed with the plugin's own installer, and an administrator approves it on its page.

**Uninstall** removes only NeuroWatch's own copy (Linux: stops and disables its unit, removes the
unit and the plugin's folder; Windows: runs the installer's own uninstaller silently), then removes
the recorder's server at the plugin's default address with its approval and camera bindings; events
already recorded stay. While the Linux package's copy is still installed, the settings stay, since
that copy listens at the same address.

**Uninstalling NeuroWatch** leaves its plugins as they are: they keep running and starting at
sign-in. Uninstall them on the Plugins page first. Otherwise, on Windows remove them from Windows'
installed apps; on Linux run `systemctl --user disable --now nw-motion.service`, delete
`~/.config/systemd/user/nw-motion.service` and `~/.local/share/neurowatch/plugins/nw-motion`, then
`systemctl --user daemon-reload` (likewise `nw-detect`). A plugin installed by its Linux package is
removed with the package manager.

Add another server through Plugins, inspect its identity fingerprint and requested permissions,
and approve that key. The recorder sends no media, bindings or licence credential before this.
Key changes require fresh approval. Permissions are `video`, `events`, `overlays`, `decoded_frames`, `web_ui`.
Vendor credentials are write-only, private/DPAPI-protected, scoped to the server and approved
key, omitted from config/status, and removed when the server or approved identity is replaced.
A plugin's licence failure is an ordinary refusal with optional retry time and HTTPS help URL.

Addresses:

- `unix:/absolute/private/plugin.sock` on Unix.
- `pipe:\\.\pipe\plugin-name` on Windows (local clients only).
- `tcp:127.0.0.1:7690` for loopback development.
- `tls:analytics.example:7690` for TLS 1.3 over TCP when UDP is blocked.
- `quic:analytics.example:7690` or `quic:[::1]:7690` for encrypted remote delivery.

Both encrypted transports use TLS 1.3 and ALPN `nw-analytics/1`, a reliable bidirectional control stream and independent
unidirectional GOP streams on QUIC; TLS/TCP uses the same reliable framed byte stream as local sessions. Its certificate uses the same Ed25519 key as the plugin identity.
The manifest signature binds both challenges and the TLS exporter. Node authorization binds
both identities, both challenges, exporter and credential digest. Pins apply to persistent keys,
not short-lived certificates. Unknown keys can be inspected without sending private data.

## Adding a plugin

The Add Plugin dialog has **Local** and **URL** choices on desktop and in the portal. Local
asks the recorder for running plugin sockets in its plugin directories (Windows: local plugin
pipes). Refresh rescans; plugins already configured are marked **Already added**. URL accepts
`quic://host:port` or `tls://host:port`, with the canonical colon-only forms also accepted.
The vendor credential prompt uses the application's frameless dialog chrome and masked input.

Through NeuroWatch Cloud, the plugin settings (`plugins.get`, `plugins.set`, `plugins.status`,
`plugins.cameras`, `plugins.discover`, `plugins.inspect`, `plugins.add`, `plugins.approve` and
`plugins.credentials`) are open only to a browser or phone that the recorder's own list approves
as an owner or admin. The recorder checks the role when it opens the request and again before
it runs the method. Each method passes on only its own fields, and the audit log names that
portal user and device. Plugin pages and drawing history are open to viewers too. A request
never chooses who asks: the recorder drops every parameter whose name starts with `_` (the
names it uses for its own context) from every portal request.

Admin RPC `plugins.discover` returns local candidates, their verified manifest and `added_as`;
`plugins.inspect {address}` reads one signed greeting. Probing never supplies a locality
capability, node authorization, vendor credential or camera. Work is bounded to four concurrent
probes, 32 candidates, a short read deadline and an eight-second local scan budget.
`plugins.add {id?,address}` reinspects, checks the current config under its write lock and saves
one server atomically. It rejects an existing address, manifest id or approved identity, including
a plugin running at another address. Newly added servers persist the verified `plugin_id` and
still require explicit key/permission approval. `plugins.set` validates duplicate normalized
addresses, known manifest ids and approved keys and preserves learned identity metadata.
Existing manually configured entries are not silently removed or merged.

## Protocol and SDKs

`crates/nw-analytics-protocol` contains the types and framing. Each frame starts with a little-endian
u32 length, then kind 1 (JSON-RPC, ≤1 MiB) or kind 2 (40-byte media header plus ≤16 MiB Annex-B
payload). Identity is full-width `seq` and UTC capture `time_us`, allocated before hub fan-out.
`hello`, authorization and approval precede `attach`; `stream_format` precedes media. Configuration,
validation, detach, camera-moving hints and liveness travel on control. Plugins return events,
status and normalized drawings. Refused attachments retry after their delay or 30 seconds.

Rust authors use `nw-analytics-sdk`; the reference implementation is
[Neurowatch-Motion](https://github.com/ttheekw/Neurowatch-Motion). Python
authors use [the Python SDK](../sdk/python/README.md) and its `nw-analytics-bridge` transport helper.
The helper owns sockets, TLS and signing; Python owns decoding and application logic. SDKs do not
require recorder internals. Keep the persistent identity file across restarts.

`latest` abandons obsolete queued GOPs and resumes at a keyframe with a gap/discontinuity.
`reliable` preserves order within its bounded delay/byte budget; it also reports loss when the
budget is exceeded. Per-session media outboxes are bounded at 256 frames / 32 MiB. QUIC uses
32 MiB budgets and cancellable old GOP streams. Pending UI queries are capped at 64 and expire;
page forwarding has an eight-request channel. Hostile input cannot block recorder fan-out.

Events must use declared known kinds. `event.start` and `event.update` may carry an optional
`alert` boolean: `false` on a start makes the event a detection (recorded and listed, never fires
alert rules); `true` or absent is an alert, as before. `alert: true` on an update upgrades a
detection to an alert, which then fires the alert rules once; an alert never goes back to a
detection. Plugins that never send it keep every event an alert, and older recorders ignore it.
`event.update` may also carry `seq`, the frame its `score` and `bbox` were measured on (a frame
the recorder sent). The recorder then keeps the event's picture near its best-scored frame: when a
later frame scores at least 0.05 more while the event goes on, the picture is taken again from the
nearest keyframe, with the plugin's drawing of that picture as its box. Without `seq` the event
keeps the picture of its start; older recorders ignore it. The host validates finite coordinates, confidence, rate,
open-event count and frame references. Drawings are limited to 256 items, 64 points, eight text
lines and 64 characters per line, with a 25/s per-binding/layer limit and 0.1–10 second TTL.
Plugins choose style tokens, never arbitrary host colours: `accent`, `success`, `warning`, `danger`,
`muted`, and `series1`–`series8` to tell categories apart. Losing a session ends its open events
and clears its drawings; reconnect uses 2/5/10/30 second backoff.

## Existing desktop pictures

Only verified local Unix/pipe peers can receive raw offers. A fresh secret in a read-only capability
proves locality. The host copies existing system-memory RGB24/NV12 planes, or an existing Y plane,
into a private bounded latest-picture ring at the rate the plugin asks for (`max_fps`, at most 30 fps). It never decodes, rescales or converts. GPU
pool buffers are never retained externally. Raw rings are bounded at 32 MiB / 4096 pixels per axis.

A plugin declares accepted formats, rate and optional minimum dimensions. Nonzero dimensions
permit an already-visible larger stream from the same camera and credentials, so the plugin then
analyses whichever stream a desktop shows (a camera shown on its own: its main stream); leave them
at zero when results must not depend on that (NeuroWatch Motion does). Stable publication
warms for one second and source changes withdraw/reoffer the capability. The SDK caches compressed
units by reference (16 MiB / 1024 units), switching back to a keyframe after one stale second.
Low-CPU motion keeps compressed keyframes only. Python currently consumes compressed units; native
Rust SDK clients can use raw offers.

## Plugin pages

Declare `web_ui {entry,title}` and request `web_ui` permission. Handle authenticated `web.request`
and `web.read` through the SDK web service. Responses are ≤4 MiB, read in 48 KiB chunks, and cached
for at most five minutes within an 8 MiB / 16-response budget. Viewer requests are GET/HEAD only.
The signed user context contains user, role, allowed bound cameras, plugin key, expiry and nonce;
services must verify it against the session's authenticated node identity.

Plugin pages are shown in the NeuroWatch Cloud portal only; the desktop app has no browser link
and runs no local web server (its Plugins tab has built-in Settings, Live and Output views for
every plugin). The portal shows a page in an opaque-origin iframe sandbox with the SDK. Page
requests are sealed end to end through the existing control plane and fetched from the plugin by
the recorder; who asks is the approved browser or phone that signed the request, as the
recorder's own device list records it (its user and role), never a field of the request. No cookies, recorder tokens or vendor credentials reach a plugin
frame. Video uses the ordinary LiveKit panel beside the page, so dashboard traffic never tunnels
video through the page RPC. Permissions are rechecked on every request.

The [JavaScript SDK](../sdk/web/README.md) exposes only user/theme, bound cameras, scoped snapshots,
normal host live view, own-plugin events/playback and admin-only own-binding configuration. It
includes camera, live, zone, line and event components. Frames use `sandbox="allow-scripts"`
without same-origin rights, block network/form/frame navigation with CSP, and communicate through
source/origin/nonce-checked postMessage. Use SDK `fetch`/`asset` for additional resources; arbitrary
external resource loading is unavailable. Keep HTML self-contained when possible.

## History and export

Latest drawings use `plugins.overlays`; recording-time drawings live in a separately bounded
`overlays.db` with camera-filtered cursor paging through `plugins.history`. Desktop and browser
playback align with recorded capture times. Browser live frames carry an `nw.frames.v1` mapping
from the final RTP timestamp to stream/capture identity; no private trailer modifies camera video.
Schema drawing widgets: `nw:zones`, `nw:lanes` (with `x-nw-lines`), `nw:lines` and `nw:areas` are drawn together on the camera's picture in the settings form, on the desktop and in the portal. An array whose `items` have an `enum` is a checkbox group. A settings field with an `enum` may add `x-nw-labels` (`{value: label}`), the names forms show instead of the values. A plugin that sends no events should not ask for the `events` permission: desktop and portal then leave out its Output views. A binding's `figures` in `status` (`[{label, value, icon?, style?}]`; `icon` is one NeuroWatch has,
`car`, `bus`, `lorry`, `motorbike`, `person`, `van`, `three_wheeler`, `bicycle` or `total`, and `style`
the colour of what it counts in the plugin's drawings; at most 16, each at most 40 characters, most
important first) are a few numbers about the camera, such as today's counts: viewers show them
in their own panel (under the picture; on the desktop's video wall, a click-through panel over
that camera's tile on a half-transparent background), so report numbers this way rather than as drawn text. The portal
uses the mapping to show the very picture each live result describes. Results travel only
through the node, which checks each viewer's camera scope; plugins never talk to browsers directly.
Local desktop SHM appends an identity trailer while retaining compatibility with older readers.

Exports optionally stream a `.analytics.jsonl` sidecar independently of camera video. The sidecar
contains capture-time drawings, is capped at 64 MiB, and includes a footer that reports truncation.
The portal offers its separate download. Overlay retention follows its own bounded history policy;
older footage can remain after analytics history expires.


## Resolution-independent drawings

Plugin boxes and points are normalized to the complete processing picture (0–1), not pixel
coordinates. Convert processing pixels with x/width and y/height before sending them. The host
maps those values into the actual displayed video rectangle, including letterboxing, zoom and
pan where supported. Changing between camera resolutions does not require rescaling the event
or drawing data. Streams with a genuinely different crop/field of view need their own mapping.

All viewers paint vectors at display resolution. Desktop uses Qt's device-pixel-aware painter;
portal live/playback and the local dashboard share `sdk/web/annotation-renderer.js`. Local
browser video and drawings use separate canvases so a low-resolution video frame never becomes
the text's raster backing store. Fonts, strokes, padding and margins follow displayed picture
size (18 px type at 720p, minimum 12 px for small tiles). A polygon's `label` is not painted: viewers list it, with its colour, in the key shown with the figures, together with figures that carry a `style` (a figure and a marking with the same label are one entry). A box's `label` belongs to its object and stays on it. Long labels are elided, never squeezed; text is painted after every geometry layer so debug
fills cannot wash out glyphs. Corner panels stack without overlap and use a dark contrast background. Renderer-only sizing
leaves camera units, recording and exported annotation geometry unchanged.


Live Main/Sub alignment uses two node-owned clocks. `time_us` remains the stream's
presentation/recording timeline. Each hub also records `observed_us`, the UTC node
receipt time of that compressed unit. The node resolves both from the plugin's
validated sequence; plugins cannot invent either clock. Live drawing snapshots and
browser RTP maps include the observation clock. Desktop rings append an optional
8-byte observation timestamp per slot after the existing 16-byte identity table,
leaving every older slot and identity offset intact. The trusted local browser
preview sends matching sequence/observation metadata before each media unit;
plugin protocol media headers remain unchanged.

Live views compare observation clocks when both sides provide them, so Main and
Sub need not share a presentation-clock origin. A result holds only for its TTL
and never paints onto an earlier cached picture. Legacy identities and recorded
history keep presentation-time matching. Normalized geometry maps into the viewed
picture rectangle; source resolution does not enter that transform.

The desktop NV12 renderer brackets raw GL drawing with QPainter native-paint
boundaries and restores four-byte pixel-upload alignment before painting labels.
Qt alpha glyph rows are padded to four bytes; leaving the tightly packed video
alignment at one corrupts them into diagonal stripes. Raster/offscreen rendering
cannot exercise this failure. Run `tests/ui/test_gpu_annotations.py` on an OpenGL
display (a private Xvfb with Mesa suffices); ordinary offscreen runs skip it.


Per-item settings fields (2026-11-23). **Areas** (`nw:zones`): `items.properties` may hold fields beyond `id`, `name`, `kind`, `points`; each is shown for the selected area in the area editor (desktop `widgets/zone_editor.py` with `widgets/extra_fields.py`; parsed by `models/plugins.py` `extra_fields` into `FormField.area_fields`) with its `title`, `description` (tooltip), `minimum`, `maximum` and `default`, and saved inside that area's object. Types: `integer`/`number` (number input), `boolean` (check box), `array` of an `enum` (multi-choice, names from `x-nw-labels`; an empty list is the field's own "all"), `array` of numbers with `minItems == maxItems == N` (N number inputs in a row). `x-nw-zone-kinds: ["include"]` on a field shows it only for areas of those kinds. A missing or wrong-typed value shows and saves the default; fields of other types are kept untouched. **Classes** (`nw:classes`): `items.properties` may hold `integer`/`number` fields beyond `id` and `confidence`; each is a spin box per chosen class next to its confidence (title, description as tooltip, bounds, default), saved in that class's entry (`_ClassesPicker`); other keys of a class's entry are kept. The portal's area editor and class picker take the same conventions. **Detections:** an event a plugin marks `alert: false` is stored with `detection: true`, never sends alerts, and the desktop's event lists (Events tab and Playback, `widgets/event_list.py`) show a muted "Detection" tag after its kind; a missing field is false.

Layout hints (2026-12-23, optional; a NeuroWatch that does not know them ignores them). Put what everyone sets in view and fold the rest:

- `x-nw-section: "Event timing"` on a top-level property shows it in a closed section of that title, after the main form. The heading says "Defaults", "Changed: Ends after" or "3 changed". Drawn settings (`nw:zones`, `nw:lines`, `nw:lanes`, `nw:areas`) are never folded.
- `x-nw-widget: "nw:week"` on an array draws a week to paint, like a camera's recording schedule, with **Always** and **Only at chosen times** above it. The value is a list of at most 64 `{"days": [0, 4], "start": "18:00", "end": "08:00"}` (0 is Monday; an end before the start is on the next morning, the same time twice is a whole day; windows never overlap). An empty list means always. The plugin follows the times itself, on its own computer's clock, and reports `settling` with a detail such as "Paused until 22:00" outside them.
- `x-nw-advanced: true` on a class's or an area's field folds it: under the class's **Fine-tune** button, or under **More for this area**.
- `x-nw-alerts: "<key>"` on a `nw:classes` property shows the list setting `<key>` as an **Alert** switch on each class's row instead of a second list. It applies only when every choice of that list is one of the classes. The setting is saved as before; choices of classes not chosen now are kept.
- `x-nw-models: [{"id", "name", "prefix", "state", "kinds", "start", "error"}]` on a `nw:classes` property says which model knows which classes: those whose ids begin with `prefix` (`""`: the rest). `state` is `ready` or `failed` (with `error`). The form first asks which models the camera uses, and lists only their classes; ticking one chooses its `start` classes, unticking it drops its classes. Nothing extra is saved: a camera uses the models of the classes it chose. The desktop's Plugins page lists the models with their state. `x-nw-add-models: true` is NeuroWatch Detect's own: its models can be added from the desktop app on the same computer.
- `x-nw-ends: ["Finds more", "Fewer mistakes"]` on a class's `confidence` names the two ends of its slider.
- `x-nw-zero: "As the camera"` on a number of an area's per-kind entry (`minimum` 0) says what 0 means; it is shown for that value.

A closed section lists its settings' titles under its heading, so give them short ones, with the unit last in brackets. Opened by the user, it scrolls into view.

A list of more than 8 choices shows only the chosen and suggested ones (the schema's `default`, or for an area the classes being detected); the search box and **Show all** reach the rest.

## Hosted plugins and the key list

A plugin that serves recorders through NeuroWatch Cloud checks each ticket with `nw_analytics_sdk::entitlement::EntitlementGate`. New signing keys are published in the key list at least 10 minutes before they sign anything, so a ticket whose `kid` the plugin does not know yet is normally one the plugin has not fetched. Call `EntitlementGate::check_refreshing` with a `KeyListRefresher` (a closure that fetches the signed list) from a blocking context: it fetches the list at once when the ticket names an unknown key, at most once a minute, before refusing.

## Telling the recorder what rate a plugin wants

A plugin may set `target_fps` in a binding's status (`nw_analytics_protocol::messages::BindingStatus`): the pictures a second it wants to analyse for that camera. When a hosted plugin's reported `fps` stays under 80 % of it for 2 minutes, the recorder reports that to NeuroWatch Cloud. Leaving it out turns that check off for the binding.
