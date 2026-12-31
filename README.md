<p align="center">
  <img src="ui/neurowatch/resources/icons/neurowatch.svg" width="96" height="96" alt="NeuroWatch logo">
</p>

<h1 align="center">NeuroWatch</h1>

<p align="center">
  <b>Turn the computer you already have into a security camera recorder.</b><br>
  Watch every camera live, record around the clock to your own drive, and find any moment in seconds.<br>
  Free forever for up to 16 cameras; licenses for 32 to 256 cameras. Open source. No account needed for local use.
</p>

<p align="center">
  <img src="docs/images/app-live-and-playback.webp" width="100%" alt="The NeuroWatch window showing a live wall of cameras with a large parking lot tile and the camera list, and in front of it the Playback page playing four cameras in step above their recording timeline."><br>
  <sub>Live view and Playback, on test cameras. Footage: MEVA (Kitware, IARPA), <a href="https://creativecommons.org/licenses/by/4.0/">CC BY 4.0</a>.</sub>
</p>

<p align="center">
  <a href="https://neurowatch.app/downloads?version=latest&platform=windows&arch=x86_64&kind=installer"><img src="https://img.shields.io/badge/Download_for_Windows-10_%26_11,_64--bit-2563eb?style=for-the-badge" alt="Download NeuroWatch for Windows 10 and 11"></a>
  &nbsp;
  <a href="https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=deb"><img src="https://img.shields.io/badge/Download_for_Ubuntu_%2F_Debian-.deb,_64--bit-E95420?style=for-the-badge" alt="Download NeuroWatch for Ubuntu and Debian"></a>
</p>

<p align="center">
  Also for
  <a href="https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=rpm">Fedora (.rpm)</a> ·
  <a href="https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=arch">Arch Linux</a> ·
  <a href="https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=deb">Linux ARM (.deb)</a> ·
  <a href="https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=rpm">Fedora ARM</a> ·
  portable <a href="https://neurowatch.app/downloads?version=latest&platform=windows&arch=x86_64&kind=portable">Windows .zip</a>,
  <a href="https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=portable">Linux .tar.gz</a>,
  <a href="https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=portable">ARM .tar.gz</a><br>
  <a href="https://neurowatch.app">Website: neurowatch.app</a> ·
  <a href="https://github.com/ttheekw/Neurowatch/releases/latest">Release notes and checksums</a> ·
  <a href="#installing">Installation help</a> ·
  <a href="docs/system-requirements.md">System requirements</a> ·
  <a href="#how-many-cameras-can-a-6-core-pc-handle-64-cameras-recording-and-live">64-camera benchmark</a>
</p>

<p align="center">
  <a href="https://github.com/ttheekw/Neurowatch/releases/latest"><img src="https://img.shields.io/github/v/release/ttheekw/Neurowatch?include_prereleases&label=latest" alt="Latest version"></a>
  <a href="https://github.com/ttheekw/Neurowatch/actions/workflows/ci.yml?query=branch%3Amain"><img src="https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fttheekw%2FNeurowatch%2Fbadges%2Frust.json" alt="Rust tests passed"></a>
  <a href="https://github.com/ttheekw/Neurowatch/actions/workflows/ci.yml?query=branch%3Amain"><img src="https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fttheekw%2FNeurowatch%2Fbadges%2Fui.json" alt="UI tests passed"></a>
  <a href="https://github.com/ttheekw/Neurowatch/actions/workflows/ci.yml?query=branch%3Amain"><img src="https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fttheekw%2FNeurowatch%2Fbadges%2Fcoverage.json" alt="Rust line coverage"></a>
  <a href="#installing"><img src="https://img.shields.io/badge/platform-Linux%20%7C%20Windows-informational" alt="Linux and Windows"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="License: Apache-2.0"></a>
  <a href="https://neurowatch.app"><img src="https://img.shields.io/badge/website-neurowatch.app-2563eb" alt="Website: neurowatch.app"></a>
  <a href="https://deepwiki.com/ttheekw/Neurowatch"><img src="https://img.shields.io/badge/Ask-DeepWiki-1f6feb" alt="Ask DeepWiki"></a>
</p>

### Why NeuroWatch

- **Record to your own drive.** Cloud access and external alert notifications are optional; local recording works without a cloud account.
- **Free forever for up to 16 cameras.** A license raises the limit to 32, 64, 96, 128 or 256 cameras ([licensing](docs/licensing.md)); capacity depends on your computer. There is one download, open source, for use at home or in a business.
- **Connect your existing cameras.** Add RTSP streams or use **Search Network** to discover ONVIF cameras. Compatibility depends on the camera's streams and ONVIF support.
- **Keep recording in the background.** Recording carries on after you close the window, can start automatically, and reconnects cameras when they drop.
- **Watch from anywhere, if you want to.** Optional NeuroWatch Cloud access shows your cameras in a browser. Cloud plans are separate from the desktop editions.
- **Know what happened.** Free plugins find movement ([NeuroWatch Motion](#motion-detection)) and people, cars, animals and other objects ([NeuroWatch Detect](#object-detection)), on your own computer, without a graphics card to buy. Each find is an event you can open and play from the recording.
- **Light by design, in Rust.** Recording, browser viewing and clip export never decode video (the exceptions: converting H.265 for a browser that can't play it, and watermarked or H.264-converted exports you ask for), every reader of a camera stream shares one connection and one buffer, and a picture is decoded at most once however many walls and plugins use it. [How it works](#how-it-works).

<p align="center">
  <img src="docs/images/app-object-detection.webp" width="100%" alt="Four live cameras with labelled boxes around cars and people, such as Car 88% and Person 78%, and in front of them the Events page with a list of car and motion events and one event's picture, times and Play Recording button."><br>
  <sub>NeuroWatch Detect and Motion on test cameras, and the events they found. Footage: MEVA (Kitware, IARPA), <a href="https://creativecommons.org/licenses/by/4.0/">CC BY 4.0</a>.</sub>
</p>

Comparing recorders? See [NeuroWatch compared with Frigate, Shinobi, Bluecherry, ZoneMinder, Agent DVR, Viseron, Scrypted and Blue Iris](docs/comparison.md), including when each one is the better choice.

> **Release checks:** the release workflow checks installation and generated video on Windows, Ubuntu 22.04 and 24.04, Debian 12 and 13, Fedora 43 and Arch Linux before publishing. These checks do not qualify physical cameras, GPUs or displays. Found a problem? [Tell us](https://github.com/ttheekw/Neurowatch/issues), it makes the next release better.

NeuroWatch is **free and open source** ([Apache-2.0](LICENSE)), including its NeuroWatch Cloud client. The optional NeuroWatch Cloud, for watching from a browser, is an online service (see [Licensing](#licensing)).

## Contents

- [Features](#features)
- [How it works](#how-it-works)
- [Performance and reliability](#performance-and-reliability)
  - [How many cameras can a 6-core PC handle? 64 cameras recording and live](#how-many-cameras-can-a-6-core-pc-handle-64-cameras-recording-and-live)
- [Installing](#installing)
- [Getting started](#getting-started)
- [Everyday use](#everyday-use)
- [Running without a screen](#running-without-a-screen)
- [Running in Docker](#running-in-docker)
- [Troubleshooting](#troubleshooting)
- [Privacy and responsible use](#privacy-and-responsible-use)
- [Disclaimer](#disclaimer)
- [Licensing](#licensing)
- [For developers](#for-developers)

---

## Features

### Live video wall
- Watch all your cameras on one screen, in a square grid from 1×1 up to 8×8 (64 cameras a page).
- More cameras than fit? They continue on further pages. Flip through them with the arrows or keyboard, or let the wall **auto-scroll**. NeuroWatch keeps previews ready between page changes.
- **Arrange the wall with the mouse:** drag a camera onto another to swap them, drag it to an empty slot to move it, or drag its corner to make it larger (2×2, 3×2, …). Hold a camera at the edge of the wall to carry it to another page.
- **Double-click** any camera to watch it alone, full size. Hold **Ctrl** and scroll to zoom into a picture.
- **Full screen** with one key (the extra windows follow the main window into full screen and back), and **Hide panels** to leave nothing but the video. The status readings can stay on screen over the video, with an adjustable see-through background.
- **More windows and monitors:** move a page of cameras into its own window, put it on another monitor, and give it its own grid and layout. Single cameras move between windows too: drag a tile into another window, or right-click it → **Move to**. A window can hold several pages and cycle through them. Your windows come back where you left them the next time you start NeuroWatch.
- **Saved layouts:** save the whole wall under a name (**Layouts → Save Current Layout…**): the main wall's grid, cameras, tile sizes, page and auto-scroll, and every extra window with its grid, cameras, page and place on screen. Switch back from the **Layouts** menu or with `Ctrl+1` … `Ctrl+9`. Cameras added since a layout was saved take free places on the main wall; removed ones are left out. Layouts are kept in `wall-layouts.json` next to `config.json` (not part of **Export Config…**).
- **Bring alarms forward** (optional, off until you turn it on in the **Layouts** menu): when an alarm input, intrusion, tampering or line crossing starts on a camera, that camera is shown alone in the window that shows it, and the window goes back about 30 seconds after the event ends. Choose the kinds under **Alarm Kinds** (motion and plugin events too). Any click or key in that window keeps what it shows. It never switches tabs or brings a window forward.
- Uses your graphics card to decode video where possible (Intel/AMD and NVIDIA), and shows smaller grid streams in multi-camera views.

### Cameras
- **Search Network** finds ONVIF cameras on your network, shows their model and whether they're ready, need a password, or are already added. Then add them in a few clicks.
- **USB cameras** (a laptop's own webcam too): press **Add a USB Camera** on the first screen, choose one from the list, check its picture and press **Add Camera**. On Linux (V4L2) and Windows (Media Foundation).
- Or add one by its address on the **Camera** tab, two ways: **Automatic** asks the camera for its streams (enter its address, username and password, then **Load Streams**, and pick the main and grid stream from the lists): over ONVIF, or, when ONVIF is off, at the usual RTSP stream addresses of common camera makers, without locking the camera's account (it sends the password at most twice in total, over ONVIF and RTSP together, until the camera accepts it), or **Stream URLs** for any camera by its stream address: RTSP/RTSPS, RTMP, MJPEG over HTTP(S), or a video file. A USB camera is recorded only on a computer with a hardware H.264 encoder (see Troubleshooting).
- **Edit Camera** opens on the same tab with the camera's saved streams to choose from. Its password is kept unless you type a new one. A password or token written into a stream address (`?password=…`, `&token=…`) shows as `REDACTED`: leave it to keep the saved one (for the same camera address only), or type a new one in its place.
- **Several streams per camera:** NeuroWatch records the best-quality stream and shows a lighter one in the grid. You can pick another stream for any tile from its right-click menu.
- Test a camera before saving it, and see each camera's live status, codec and resolution on its tile.
- **Audio:** cameras that send supported sound (AAC, G.711, Opus or PCM) are recorded with it. Tiles of cameras with audio show a speaker at the top right: click it, or right-click → **Listen**, to hear that camera live. One camera at a time; the sound stops when the camera leaves the screen.
- **PTZ controls:** click a live camera to pan, tilt and zoom a compatible ONVIF camera with the controls under the camera list (over the video when the panels are hidden), or right-click it → **PTZ Controls…** for a separate window. Hold a direction or zoom button to move and release to stop; use Home and camera presets where supported.
- **Two-way audio:** click a live camera, then **Talk** under the camera list: click again to stop, or hold it while you speak. Or right-click the camera → **Talk…**, then hold **Hold to Talk** or the Space bar. Requires a microphone and a camera with an ONVIF audio backchannel (G.711 or AAC, chosen automatically). The button is hidden for cameras without a speaker. If you hear nothing at the camera, edit it → **Talk**, play the test sound and try the other format.
- NeuroWatch won't add the same camera twice, and reconnects by itself when a camera drops out.
- **ONVIF:** [which ONVIF operations NeuroWatch uses, and which cameras have been tested](docs/onvif.md). Tested a camera? [Send a camera report](https://github.com/ttheekw/Neurowatch/issues/new?template=camera-report.yml).

#### RTSPS cameras and their certificates

Most cameras that offer RTSPS (`rtsps://`, RTSP over TLS) use a self-signed certificate, which no certificate authority vouches for. NeuroWatch trusts such a certificate the first time it connects to the camera (trust on first use) and saves its SHA-256 fingerprint with the camera. From then on it connects only while the camera presents that same certificate. The first connection has nothing to compare with, so add RTSPS cameras over a network you trust. A certificate signed by an authority this computer trusts is accepted as before, with nothing to pin. **Test Connection** for a camera not added yet accepts the certificate it is shown without pinning it; a camera moved to another address starts again without a pin.

- **Edit Camera** shows the pinned fingerprint on the **Camera** tab (for `rtsps://` streams only), or "No certificate pinned yet; it will be trusted on first connect".
- **If the certificate changes**, NeuroWatch refuses the connection, keeps the pinned one and shows the camera as **Certificate changed**. The camera may have been reset or replaced, or someone may be intercepting the connection. Edit the camera to see the new fingerprint; if you expect the change (compare it with the one in the camera's own settings if you can), click **Accept New Certificate**.
- **Reset Pinned Certificate** forgets the pin: the camera connects again, and the certificate it presents then is trusted and pinned.
- **Skip certificate check (not recommended)** accepts any certificate and pins none. This exposes the stream to man-in-the-middle attacks: anyone on the network path could impersonate the camera, capture the login NeuroWatch sends to it, and read or alter the video. The connection is still encrypted, but not to a camera you have verified. It is off unless you turn it on for a camera.
- These settings are made on the recorder's own desktop; the web portal cannot change them.

### Motion detection

Motion detection is a free plugin, **[NeuroWatch Motion](https://github.com/ttheekw/Neurowatch-Motion)**, installed separately. It finds movement in your cameras' video and reports **Motion** events, with a box over what moved on the live wall. It runs as its own program, so recording carries on even if it stops (the status bar and tray then show **Plugin offline**), and it keeps working whether or not the NeuroWatch window is open.

**1. Install it with one click.** Open **Plugins** (administrators only). NeuroWatch Motion has its own card there (once you have plugins, a line at the top of the list): click **Install and Enable**. NeuroWatch downloads Motion's latest release from GitHub, checks it against the checksums signed by Motion's own release workflow, installs it for your account, starts it, adds it and approves it if every check passes. The card shows each step, and **Cancel** stops it until the installing begins. This works on Windows 10/11 and on Linux on 64-bit PCs and ARM; on Linux it needs a systemd user session (a normal desktop or login session has one), because Motion runs as a user service of your account, starting with your session.

- **Already have it installed?** The card shows **Enable** instead. It starts the copy if it is not running, adds it and checks whether it can be approved automatically. On Windows, a copy you installed with the plugin's own installer, or one whose program changed since NeuroWatch installed it, waits for you to approve it on its page. The install folder belongs to your account, so its location alone cannot confirm that the program is official.
- **Approved only when it checks out.** NeuroWatch approves Motion without asking only after you click, and only when every check passes: it answers at its usual address on this computer, its signed greeting names NeuroWatch Motion at a version with signed releases or later, the program behind that connection is run by your account and is either the Linux package's copy or the copy NeuroWatch installed, unchanged since, and it asks for nothing more than Motion needs. If a check fails, Motion is added but waits for you to approve it, as any plugin does, and the card says why.
- **Updates and removal.** For a copy NeuroWatch installed (on Windows, while its program still matches the one NeuroWatch installed), **Check for Update** asks GitHub for the latest release, and **Update to …** installs it the same way (never an older version). On Linux, **Reinstall** appears if its program was changed since. On Windows, NeuroWatch can no longer confirm a changed copy as the one it installed, so you approve it yourself when enabling it. **Uninstall…** removes NeuroWatch's own copy from the computer and from NeuroWatch, with its settings for each camera; events already recorded stay. A copy installed by its Linux package is updated and removed with the package manager. A Windows copy NeuroWatch cannot confirm is updated and removed with the plugin's own installer. Uninstalling NeuroWatch leaves Motion installed and running. Uninstall it on the Plugins page first if you no longer want it.

**Or install it yourself.** [Download NeuroWatch Motion](https://github.com/ttheekw/Neurowatch-Motion#download) for the computer NeuroWatch runs on:

| System | Install |
|---|---|
| Windows 10/11 | Run `nw-motion-windows-x86_64-setup.exe`. It installs for your account and starts at sign-in. |
| Ubuntu 22.04+, Debian 12+ | `sudo apt install ./nw-motion_amd64.deb` (ARM: `nw-motion_arm64.deb`) |
| Fedora and other RPM systems | `sudo dnf install ./nw-motion.x86_64.rpm` (ARM: `nw-motion.aarch64.rpm`) |
| Arch Linux | `sudo pacman -U nw-motion-x86_64.pkg.tar.zst` |

The Linux packages start it as your account, now and at every sign-in. Nothing else needs setting up: it waits for NeuroWatch on a private local connection and opens no network port. Portable ZIP and tarball downloads are also available; you start those by hand. Then click **Enable** on Motion's card, or add it by hand: **Plugins** → **Add Plugin…** → **Local** lists it, found on the same computer. Choose it and click **Add**, check the **Key fingerprint**, then click **Approve Key and Permissions**. This is needed once.

**2. Choose cameras and settings.** Choose NeuroWatch Motion, click **Bind Camera…**, pick a camera, and set its **Settings**, on the desktop or in the portal (recorder managers: **Plugins** → NeuroWatch Motion → the camera → **Settings**). Every setting explains itself:

| Setting | Default | What it does |
|---|---|---|
| Sensitivity | 5 (1–10) | Higher notices smaller changes, and gives more false alarms from rain, shadows or leaves |
| Minimum duration | 0.5 s | Movement shorter than this is ignored, such as a flash of light |
| Ends after quiet | 10 s | An event ends once nothing has moved for this long |
| Keyframes only (low CPU) | off | Looks at about one picture every one or two seconds: far less processing, and quick movement can be missed |
| Video decoder | Automatic | What decodes the video: a hardware decoder where one works, else the processor |

**3. Use it.** Motion events are kept like any other: the **Events** tab, [alerts](#alert-notifications), recording only when something happens, and the Motion sensor in [Home Assistant](#home-assistant-and-mqtt). On the Plugins page, **Live** shows its drawings and **Output** lists its events. In NeuroWatch Cloud, a recorder's **Plugin dashboards** and a camera's **Plugin** tab open the motion dashboard: each camera's motion today, how many motion events in the last hour, day and week, an hourly chart and recent motion to play.

  <img src="docs/images/portal-motion-dashboard.webp" width="640" alt="The NeuroWatch Motion dashboard in the web portal: two cameras with today's motion, one camera's counts for the last hour, today and 7 days, an hourly chart and recent motion events with Play buttons. The camera pictures are drawn mock scenes.">

- **Who decodes:** NeuroWatch sends the plugin each chosen camera's video as the camera sent it (H.264 or H.265). By default (**Automatic**) the plugin reuses pictures NeuroWatch already decodes, for a video wall or for a stream you set to **Decode on this recorder all the time** (Edit Camera → **Decoding**), and decodes the camera itself only when there are none. **Always decode in the plugin** (the camera's plugin **Settings**) makes it decode by itself. Diagnostics shows which is happening.
- **On another computer:** to take the work off the recorder, [download NeuroWatch Motion](https://github.com/ttheekw/Neurowatch-Motion#download) for that computer (Windows, or Linux on a 64-bit PC or ARM) and start it as its [remote mode instructions](https://github.com/ttheekw/Neurowatch-Motion#remote-mode-optional) show: `nw-motion --listen quic:0.0.0.0:7690` with an [access code](https://github.com/ttheekw/Neurowatch-Motion#access-codes) file, which limits which recorders may use it. Then in **Plugins → Add Plugin… → URL** enter `quic://that-computer:7690`, check that the key fingerprint matches the one the plugin prints, approve it, and enter the code under **Vendor Credential…**.
- **Earlier settings:** motion settings from NeuroWatch versions that had motion built in are kept; once Motion is installed and approved, they apply again.
- **Your camera's own detection** is separate and needs no plugin: see Camera motion events below.

### Object detection

People, cars, animals and other objects are found by a second free plugin, **[NeuroWatch Detect](https://github.com/ttheekw/Neurowatch-Detector)**, also a separate program, set up from the Plugins page like Motion. It runs beside NeuroWatch Motion.

- **What it finds:** its built-in model knows 80 everyday kinds of object, from people, cars, bicycles, buses and trucks to dogs, cats, birds, bags and suitcases. You tick the ones to report, and each is its own event, named after it ("Person", "Car", "Dog"; what a camera sees together shows in **Events** as one item, see [Events](#events)), with a labelled box such as **Car 87%** around each one on the live wall. It reports what it sees; it does not count, and it does not recognise faces.
- **How it works:** the model is small and built in, and runs on the processor: there is no graphics card to buy and no AI software to install. By default it looks at two pictures a second per camera.
- **Why a separate program:** recording must never fail, so detection runs beside it, not inside it. If the detector crashes, falls behind or is being updated, recording carries on (the status bar and tray then show **Plugin offline**), and it can run on another computer.

**1. Install it with one click.** On the **Plugins** page, click **Install and Enable** on NeuroWatch Detect's card. It is downloaded, checked, installed, started and approved as for [Motion](#motion-detection), with the same checks, and its card offers the same **Enable**, **Check for Update**, **Update**, **Reinstall** and **Uninstall…**. One camera can use both plugins.

**Or install it yourself.** [Download NeuroWatch Detect](https://github.com/ttheekw/Neurowatch-Detector#download) for the computer NeuroWatch runs on and install it as for Motion: `nw-detect-windows-x86_64-setup.exe` on Windows, `sudo apt install ./nw-detect_amd64.deb` on Ubuntu and Debian, `sudo dnf install ./nw-detect.x86_64.rpm` on Fedora, `sudo pacman -U nw-detect-x86_64.pkg.tar.zst` on Arch Linux (ARM builds too). It starts by itself, now and at every sign-in. Then click **Enable** on its card, or add it by hand: **Plugins** → **Add Plugin…** → **Local**, choose it and click **Add**, check the **Key fingerprint** and click **Approve Key and Permissions**.

**2. Choose cameras and settings.** Choose NeuroWatch Detect, **Bind Camera…**, and set the camera's **Settings** (on the desktop or in the portal). What to detect and where come first; the rest is in closed sections (**Event timing**, **Speed and hardware**, **Video and live wall**) whose headings say what you changed:

| Setting | Default | What it does |
|---|---|---|
| What to detect | Person and Car | The kinds in use, one row each; search, or **Show all**, to add another. **Confidence** (10–95%, starting at 50%) is how sure the detector must be: higher makes fewer mistakes, and small or distant objects can be missed. **Alert** on: the kind raises alerts; off: it is a detection, recorded and listed in **Events** with a **No alert** tag, never sending an alert. **Fine-tune** opens **Confirmed at** (10–99%, starting at 70%: an object counts once the middle of its recent scores reaches this, so one lucky sighting cannot start an event) and the box limits: **Smallest** and **Largest** (the box's share of the picture, 0–100%) and **Narrowest** and **Widest** (its width ÷ height, 0–20). Boxes outside them are ignored, such as a "person" that is really a distant sign |
| Minimum duration | 1 s | Something seen for less than this is not reported |
| Watched areas | whole picture | Draw areas on the camera's picture: **+ Watch Area** where movement counts, **+ Ignore Area** where it never does |
| Ends after | 10 s | An event ends once none of its kind has been seen for this long |
| Pictures analysed per second | 2 (1–10) | More catches quick visits and uses more processing |
| Keyframes only (low CPU) | off | About one picture every one or two seconds |
| Run detection on | Automatic | The processor, or a graphics card or other accelerator (NVIDIA, Intel, or any on Windows) once [its software is installed](https://github.com/ttheekw/Neurowatch-Detector#where-the-model-runs). One that cannot be used leaves detection on the processor, and the camera's page says why |
| Processor threads | 0 | How many processor threads look at one picture (0: as the plugin was started, normally one). The built-in model gains little from more |
| Video decoder | Automatic | A hardware decoder where one works, else the processor |
| Watched areas | whole picture | Areas to watch or ignore; an object counts where it stands, at the bottom of its box |

**3. Use it.** Each ticked kind is its own event: the **Events** tab shows "Car", "Dog" and so on (what a camera sees together as one item, "Person, Car"), and recording can keep only the moments something was found. Alerts come only from the kinds with **Alert** on (Person and Car to start with): for those, [alerts](#alert-notifications) can send "Car detected · Driveway" (and what the camera sees in the seconds after its first alert as one more, "Person, Car · Driveway"), and the NeuroWatch Detect sensor that [Home Assistant](#home-assistant-and-mqtt) gets for each camera turns on, its `label` saying what was found. The other ticked kinds are detections: recorded and listed, with a **No alert** tag, and never alerting. Switch on a kind's **Alert** to be alerted about it.

- **What to expect:** the built-in model is small. It is good on people and vehicles at normal camera distances in daylight, and weaker on small, distant or night-time objects. Where it reports things that are not there, raise that kind's confidence, limit its box size or shape, or use watched areas. A larger model with its own list of kinds can be used instead; see its [models guide](https://github.com/ttheekw/Neurowatch-Detector/blob/main/models/README.md).
- **Tuning:** **Plugins** → **NeuroWatch Detect** → a camera → **Settings** → **Tune Detection…** shows a camera's recent events of one kind as their saved pictures, each with its score (the highest the detector gave the object) and its box: size as a share of the picture (width × height) and shape (width ÷ height). Sort them by score, size or shape, preview limits to see how many events they would keep or hide, and mark false alarms to have a **Confidence**, **Smallest**, **Largest**, **Narrowest** or **Widest** value or an ignore area suggested that would hide them. It only shows: set the values you choose in the same settings. Double-click a picture to play the event.
- **On another computer:** [download NeuroWatch Detect](https://github.com/ttheekw/Neurowatch-Detector#download) there and start it as its [remote mode instructions](https://github.com/ttheekw/Neurowatch-Detector#remote-mode-optional) show, then add it in **Plugins → Add Plugin… → URL**, as for NeuroWatch Motion above.

### Events

- **Motion detection:** by the NeuroWatch Motion plugin; see [Motion detection](#motion-detection).
- **People, vehicles, animals and other objects:** by the NeuroWatch Detect plugin; see [Object detection](#object-detection).
- **Camera motion events:** compatible ONVIF cameras can report their own motion detection. Turn on **Use the camera's events** in **Edit Camera → Plugins & Events**, and NeuroWatch records each motion event without continuously decoding video for detection. Event pictures use a short, one-frame snapshot. Supported camera analytics also report intrusion, line crossing, tampering and alarm inputs. That tab shows whether the camera is sending its events. Set where and how sensitively the camera looks for motion in the camera's own web settings.
- Cameras send their events straight to NeuroWatch when they can reach your computer (TCP port 7681; allow it in your firewall if one blocks cameras). Otherwise NeuroWatch asks each camera for its events every few seconds, automatically; the same tab says which.
- **See events in the app:** the **Events** tab lists activity and alerts as they happen. Search your event history by camera, event or details; filter by camera, event type, ongoing/finished status, date range, detected object (a plugin's label, such as Person or Car), zone, lowest score (in percent) and time of day (from and to clock times, every day, on the recorder's clock; a window such as 22:00 to 06:00 runs past midnight). The list is newest first, or highest score first with unscored events last; choose **Load Older** (**Load More** by score) to go further back. The recorder applies these filters itself, so the portal's **Events** page offers the same ones for a recorder of this version or later. Each event's row shows how long its clip is. Select an event to play its clip in the details: from the camera's **Keep before each event** seconds ahead of it to its **Keep after** seconds past it (10 and 15 by default, in **Edit Camera → Recording**), pausing at the end; **Download Clip** saves that same clip as an MP4 in NeuroWatch's exports folder (**Show in Folder** opens it). Where the recording starts late or stops early, the clip is shorter and says by how much. Double-click an event to watch that moment in Playback. The tab counts new events while you're elsewhere; a camera's tile shows an orange **MOTION** badge while the camera sees motion.
- **Event pictures:** each event from the camera or a plugin keeps one picture. A plugin's event shows the moment it started, or the moment of its highest score when the plugin says which picture that was. **Settings → Recording → Event pictures** can draw the object's box on the picture and crop it to the object, for plugin events such as NeuroWatch Detect's (both off by default). Privacy masks stay blacked out in every event picture.
- **What happened together is one item:** two people and a car on one camera, with the motion around them, show as one review item: its picture, every label ("Motion, Person, Car"), and its events listed in the details. A camera's motion, line crossings, watched areas and plugin detections join an item when they overlap or start within 15 seconds of its last one ending (Cloud Backup's default post-roll), for up to 5 minutes from its first start. **Play Recording** starts from the item's beginning and **Export Clip…** prepares one clip from its first start to its last end, with the camera's usual padding; **Mark as Seen** marks all its events. Choose **Each event** at the top of the tab (or of the portal's Events page) to list every event on its own; the highest-score order always does. Each event is still stored and kept as before, and filters apply to the events themselves: filter by a plugin or a camera to see just those.
- **Motion alerts on tiles:** an orange bell icon at the top right stays after motion ends, including when you change pages or reopen the app. Click the icon to clear the events seen so far; new motion brings it back. Clearing the alert keeps the event history. In **Playback**, orange marks on each camera's timeline show motion, intrusion and line crossing: hover for the event's time and duration, or click there to seek through the recordings.
- **Problems are events too:** a camera going offline (and coming back), a recording that keeps failing, and a recording drive that is almost full are noted with their times, also when NeuroWatch runs without a screen.
- See them from a terminal with `neurowatch events` (the latest 20), `neurowatch events --follow` (and new ones as they happen) or `--camera "Front Door"`. Event history is kept for 30 days by default; kept bookmarks are retained until you release them.

### Alert notifications

- Open **≡ → Alert Notifications…** to add channels for **This computer**, **ntfy push**, **Telegram** or a **Webhook**. External channels can include an event picture and work without linking NeuroWatch Cloud.
- Choose which events and cameras send alerts, set active weekly hours and a cooldown, send a test, and check delivery history. Events are chosen by where they come from: **On the camera** (motion, intrusion, line crossed, tampering, alarm input; only what the camera says it supports), **From plugins** (any plugin that raises events, or one by name; the plugin's own settings decide which objects it reports), **Recorder problems** and **NeuroWatch Cloud**. Rules saved before this change keep working: a rule for person, vehicle, animal or object now fires for any plugin, and a rule for motion fires for the camera's motion and for the Motion plugin. Rules you save afterwards choose the Motion plugin separately from the camera's motion.
- **Few alerts for what happens together:** an alert about a camera's activity (motion, line crossed, intrusion, a plugin's detection) goes out at once. What else starts on that camera in the next 3 seconds and fires a rule follows as one alert per channel naming it all, such as "Person, Car · Driveway" (a webhook also gets each event), instead of one alert each. While the camera's review item goes on, a rule does not alert again for something it already named in that item; something new (a car after a person) still alerts, after the rule's cooldown as before. Problems, tampering and alarm inputs never wait, and email alerts from NeuroWatch Cloud are not grouped.
- Desktop notifications need the desktop app running. ntfy, Telegram and webhook deliveries run in the recorder, including headless mode. The recorder itself sends no email: email alerts are sent by NeuroWatch Cloud for a linked recorder (10 a day free), set up in the portal.

### Home Assistant and MQTT

- Open **Settings → Home Assistant**, tick **Send events to an MQTT broker**, enter your broker (for Home Assistant, the Mosquitto broker add-on's address, user name and password), press **Test Connection**, then **Save**. Leave **Add cameras to Home Assistant automatically (MQTT discovery)** ticked (it is by default) so the cameras appear by themselves.
- **Encrypted connection.** Tick **Encrypted connection (TLS)** if your broker offers it (usually on port 8883). A broker whose certificate comes from a public certificate authority needs nothing more. To trust your broker's own certificate instead, use one of these (not both):
  - **CA certificate**: the certificate authority that signed the broker's certificate, as a PEM file on this computer (**Browse…**). Only certificates it signed are trusted, and the broker's certificate must name the address you entered (as a subject alternative name).
  - **Certificate fingerprint**: for a self-signed broker certificate, its SHA-256 fingerprint. Only that exact certificate is accepted, whatever name it carries. The easiest way: leave it empty and press **Test Connection**. NeuroWatch shows the fingerprint of the certificate the broker presents and asks whether to trust it; your user name and password are not sent before you do. Compare it with the broker's own, choose **Trust Certificate**, then **Save**. To read it yourself, use the broker's certificate file with `openssl x509 -in broker.crt -noout -fingerprint -sha256`, or from the running broker with `openssl s_client -connect <broker>:8883 </dev/null | openssl x509 -noout -fingerprint -sha256` (over a network you trust). Enter it with or without colons; a new broker certificate needs the new fingerprint.

  Existing settings keep working as they were; nothing switches to TLS by itself. As with a new broker address, the saved password must be typed again when you turn TLS off or set, change or clear the CA certificate or fingerprint; other edits keep it. With a user name or password and TLS off, the settings show a warning (they are then sent unencrypted) and the recorder notes it once in its log when it starts the connection.
- Each camera then appears in Home Assistant by itself: **Motion** (any motion, the camera's or the Motion plugin's), **Online**, a **Last event** picture and one sensor for each plugin that raises events on that camera (for example NeuroWatch Detect), named after the plugin. A plugin's sensor is on while one of its alerts is open, and its `label` attribute says what it found (for example Person or Forklift; [NeuroWatch Detect](#object-detection) reports the kinds under its **Alerts for**). The **Person**, **Vehicle**, **Animal** and **Object** sensors of earlier versions are removed from Home Assistant when the recorder connects: change automations that used them to the plugin's sensor and its `label`. The recorder appears too, with a **Problem** sensor (recording failing, a drive full or missing, a plugin or Cloud Backup failing). Use them in automations like any other sensor.
- Not using Home Assistant? Any MQTT system can read the same topics: `neurowatch/<camera>/motion`, `…/online` and `…/plugin_<plugin id>` are `ON` or `OFF` (the plugin's `…/attributes` holds its `label`), `neurowatch/<camera>/picture` holds the latest event picture (JPEG), `neurowatch/problem` is `ON` while the recorder needs attention, `neurowatch/events` carries every event as JSON, and `neurowatch/status` says whether the recorder is `online` or `offline`. Give each recorder on the same broker its own topic prefix.

### Local accounts and permissions

- Open **≡ → Users & Permissions…** to create local accounts and enable sign-in. Accounts are optional and are off by default; they are separate from your NeuroWatch Cloud account.
- **Viewers** watch live video and recordings and review events. **Operators** can also control PTZ, talk, add bookmarks, export clips and start or stop recording. **Admins** manage cameras, settings, alerts and accounts.
- **Saved wall layouts** are for operators and admins: they save, switch, rename and delete them, and turn alarm views on or off. An operator's switch saves the camera places for the next start; the grid and the extra windows are kept for the next start only when an admin switches.
- Limit viewers and operators to selected cameras. Local accounts control access through the app; keep the computer account and configuration files secure too.
- **Two-step sign-in:** each user can ask for a code from an authenticator app after their password. Signed in, open **≡ → Two-Step Sign-In…**, enter your password, scan the QR code with an authenticator app that supports time-based codes (TOTP), or type the key into it, then enter the 6-digit code it shows. From then on, signing in asks for your password and then a code. It is off for every user until they turn it on, and users without it sign in as before.
- When you turn it on, NeuroWatch shows **10 recovery codes** once. Store them somewhere other than your phone: each one works once in place of a code. **New Recovery Codes…** in the same window makes a new set (it needs a current code, and the old set stops working). **Turn Off…** needs your password and a code or a recovery code.
- Lost your phone? An admin can turn two-step sign-in off for you in **≡ → Users & Permissions…**: select the user, then **Reset Two-Step…**. You then sign in with your password and can turn it on again.
- Codes change every 30 seconds, and the recorder accepts the code before and after the current one, so the recorder's clock must be right to within about 30 seconds.
- The authenticator secret is stored encrypted in the configuration. Its key is a separate file, `accounts/two-step.key` next to `config.json` (on Linux, readable only by the computer user that runs the recorder); **Export Config…** does not include it, so a copy of the configuration cannot produce codes. If the key file is lost, codes for those users are refused until an admin resets their two-step sign-in; their recovery codes still work.
- **Directory sign-in (LDAP and Active Directory):** people can also sign in with their organization's directory account, with their groups deciding their role and cameras. Off by default. Local accounts keep working, and at least one local admin is required so you can always sign in when the directory cannot be reached. The connection is encrypted (LDAPS or StartTLS) unless you explicitly allow plain LDAP, the service account's password is stored encrypted, and signed-in directory users are checked again every 15 minutes. Set it up on the **Directory (LDAP / Active Directory)** page of **≡ → Users & Permissions…**; see [Directory sign-in](docs/directory-sign-in.md).
- **Single sign-on (OpenID Connect):** people can sign in in their browser with Microsoft Entra ID, Okta, Keycloak, Google or another OpenID Connect provider, with their groups deciding their role and cameras. Off by default. It uses the authorization code flow with PKCE and a `127.0.0.1` redirect, checks every ID token's signature, issuer, audience, nonce and times, stores a client secret encrypted, keeps tokens in memory only, and checks signed-in users with the provider again every 15 minutes. The provider's MFA can stand for NeuroWatch's two-step sign-in. Local accounts keep working, and at least one local admin is required. Set it up on the **Single sign-on (OIDC)** page of **≡ → Users & Permissions…**; see [Single sign-on](docs/oidc-sign-in.md).
- **Single sign-on (SAML 2.0):** people can sign in in their browser with Microsoft Entra ID, Okta, Keycloak, AD FS, Shibboleth or another SAML 2.0 identity provider, with their groups deciding their role and cameras. Off by default. NeuroWatch is the service provider: it sends an `AuthnRequest` and receives the signed answer on a `127.0.0.1` address, checks the XML signature against the IdP's certificates only (RSA or ECDSA, SHA-256 or stronger, never SHA-1), refuses document types and signature wrapping, checks the issuer, audience, recipient, request ID and times of every assertion, and accepts each assertion once. The IdP's metadata can be imported from its address or pasted, and this recorder's metadata copied. The IdP's MFA can stand for NeuroWatch's two-step sign-in. Local accounts keep working, and at least one local admin is required. Set it up on the **SAML 2.0** page of **≡ → Users & Permissions…**; see [Single sign-on (SAML 2.0)](docs/saml-sign-in.md).
- **Locked out as the last admin** (lost password, or lost phone and recovery codes): stop NeuroWatch first (on Linux run `neurowatch service stop`; on Windows use the tray icon; do not open the app until you are done), because the recorder rewrites its configuration when it saves and an edit made while it runs is lost. Then, as the computer user that runs it, open `config.json` (`~/.config/neurowatch/config.json` on Linux) and either delete that user's `"two_step"` block or set `"enabled": false` under `"accounts"` to turn sign-in off. Start NeuroWatch again.

### Audit log

- Admins open **≡ → Audit Log…** to see who did what on this recorder. Viewers and operators do not see it, and the recorder refuses them if they ask for it.
- **What is recorded:** sign-ins (and failed ones: wrong password, unknown user name, a wrong or out-of-date two-step code, or a name locked after too many wrong passwords or codes; directory sign-ins also say why the directory refused one). A two-step sign-in is recorded once, when its code is checked: a right password still waiting for its code is not a sign-in, and one left without its code leaves no entry. Also recorded: directory settings changes and directory sessions ended by a re-check, sign-outs, password changes, users added, changed (role, cameras, password reset) or removed, turning required sign-in on or off, settings changes with the old and new value, cameras added, changed (which fields) or removed, clips exported (from the app or the web portal), events and bookmarks deleted, and exports of the audit log itself. Failed attempts are recorded too, marked **Failed**.
- **Secrets are never written:** passwords, camera and broker logins, tokens, keys, webhook addresses and plugin credentials appear as `[redacted]`, and user names and passwords are removed from camera addresses (password and token values in them read `REDACTED`).
- **Who:** the signed-in user. With sign-in off nobody is named, so entries say **unknown**; changes the recorder makes by itself say **system**, and requests from the NeuroWatch Cloud web portal say **portal** (a camera added or changed there says `portal:` and the portal user's id when NeuroWatch Cloud names who sent the request). **Source** is the other computer's address for connections from another computer, and empty for this computer.
- **Not recorded:** automatic clean-ups (recording retention, disk cleanup, archive moves, deleting old exported clips), the wall layout, window positions and display preferences the app saves as you use it, and changes made outside the app by editing or importing the configuration file.
- **Kept** for 90 days (change it in **Settings → Recording → Audit log**, 1 to 3650 days) and at most 100,000 entries; the oldest go first. Entries cannot be changed or deleted through NeuroWatch. Like the configuration, the database file can still be changed by the computer account NeuroWatch runs as.
- Filter by time, user, action and text; times are shown in the recorder's [time zone](#time-zone). **Export CSV…** saves the entries that match the filters, with times in UTC. A cell that starts with `=`, `+`, `-` or `@` gets a leading apostrophe, so a spreadsheet shows it as text instead of running it as a formula.

### Recording and playback
- Record all cameras or only the ones you choose, around the clock, to your computer's drive.
- **Weekly recording schedules:** right-click a camera tile, choose **Edit Camera → Recording**, then choose Continuous, Events only or Off, then drag across the weekly grid to paint hours or 15-minute intervals. Use **Exact Times…** for minute precision, including overnight. Faint cells use the default; erase restores it and **Undo** reverses edits. Schedules follow the recorder’s local clock through daylight-saving changes. Manual Start/Stop overrides the schedule until the recorder restarts. The hosted portal offers the same policy controls.
- **Copy recording policies:** in **Edit Camera → Recording → Copy to Cameras…**, select cameras and confirm. This saves the shown modes, schedule, padding and retention settings to those cameras immediately. Each camera keeps its own **Record this camera** choice, storage path, quota and motion settings. The source camera still needs **Save**.
- **Event retention** records continuously, then trims footage without events; it saves space, not disk writes. Choose footage before/after events and how long to keep non-event footage. Cleanup waits through a safety grace and pauses if recording or detection is unhealthy; older continuous footage is not enrolled. Quota and drive limits still apply to event footage.
- **Choose Drive…** lists your drives with their free space and records to the one you pick. The new location takes effect immediately.
- **Disk cleanup:** when the recording drive gets fuller than a limit you choose (90% by default), NeuroWatch deletes eligible older recordings to make room. Configure it in **Settings → Recording**; each camera can also have its own **Space limit** (**Edit Camera → Recording**). Cleanup leaves your other files and footage protected by kept bookmarks alone. It cannot guarantee free space if other files or kept footage fill the drive.
- **Missing-drive protection:** if a recording drive is disconnected or a network share is not mounted, NeuroWatch pauses recording there instead of quietly filling your computer's own disk. The cameras show recording **failed**, a **Recording storage missing** event (and alert, if you set one up) says which folder, and recording carries on by itself once the drive is back. NeuroWatch recognises its folders by a small `.neurowatch-storage` file; please leave it there. A missing marker also blocks recording even if the folder exists.
- **Several recording drives:** **Settings → Recording → More Drives** records to more drives beside the storage path. Cameras are spread over them so they fill evenly: two equal drives fill at the same pace, and a drive twice the size takes twice as much. If a drive goes missing, can't be written or is full, its cameras record on the others, and a missing drive raises a **Recording storage missing** event that names it. It gets cameras again once it has worked for two minutes. Playback and Export find recordings on every drive. If you remove a drive from the list, its recordings stay there and still play, but they are no longer cleaned up. Nothing is copied between the drives, so this adds space, not a second copy. The web portal's recorder settings show the same list.
- **Failover folder:** **Settings → Recording → Failover Folder** names a second folder, ideally on another drive. While the recording folder can't be used (its drive is missing, can't be written or is full), cameras record to the failover folder instead of stopping, and a **Recording storage missing** event says so. Once the recording folder has worked again for two minutes, recording goes back there. Recordings made in the failover folder stay there and Playback and Export find them; nothing is moved or deleted between the two folders. Leave it empty to turn it off.
- **Archive to a NAS:** **Settings → Archive** moves recordings older than a few days (7 by default) to another folder, such as a network share, and Playback and Export still find them there. Each recording is checked against the original before it is removed from the recording drive. You can limit the archive's size, the hours it runs (for example only at night) and its speed. This lets you keep new recordings on the computer while moving older footage to the NAS.
- **Disk space:** **Settings → Disk Space** shows what NeuroWatch keeps on the recorder's computer, largest first: recordings, events and their pictures, plugin drawings, exported clips, logs and more. Tick what you no longer need, choose an age (1 month, 1 year, or your own years and months) and delete what is older. Recordings, bookmarks with **Keep this footage** on and anything from the last 24 hours are never deleted there. It works in the background in small steps, so recording and live view go on. Owners and admins can do the same from a paired browser, in the recorder's settings on the web; the audit log says who deleted what.
- **Playback:** a timeline with several cameras side by side, with play/pause, seek and speed controls. Turn on **Events only** to skip quiet time and pause at the last recorded event; turn it off for normal review. **Event List** opens a sidebar listing the events in the loaded range: search it, or filter by camera, type and new events. Each row shows the event's saved picture when there is one, and **Show More** lists 500 more. Each row shows how long the event's clip is. Select an event to play its clip (with the camera's padding) in a small player with **Download Clip**, see its zone names, peak score and changed-area details when available, and to **Review** it or **Export Clip…**.
- **Review events while playing recordings:** open **Event List** on the desktop timeline or **Review events** in the portal. Filter the loaded range by event type, acknowledgement or text (and camera on desktop), see a saved event picture, and review its recording with a short lead-in. Coloured timeline marks distinguish motion, bookmarks and camera alerts; hover shows the type and full time.
- **Bookmarks:** right-click a live camera → **Add Bookmark…**, or use **Add Bookmark** in Playback, to mark a moment or time span with a note. **Keep this footage** protects the matching recordings, with 30 seconds of padding on each side, from quota, disk and event-retention cleanup until you unmark it. Kept footage still uses disk space.
- **Export an event:** select the event and choose **Export Clip…** on desktop to prepare a clip with that camera's pre/post padding. In portal recording review, select an event and choose **Prepare event clip** with the padding you want (it starts from the camera's own; where export is available). Review the yellow handles, then export; missing footage and clip limits are explained. To save an event's clip as it is, use **Download Clip** (desktop) or **Download clip** (portal) beside its player.
- **Export Video:** **≡ → Export Video…** saves a clip as an MP4 file you can share. Load a camera's recordings, drag the yellow handles on the timeline to the part you want (a preview plays it), press **Export…** and choose where to save. The video is copied as recorded, so it is quick and keeps the camera's quality (unless the export watermark below is on for that camera). A clip may start a moment before the time you chose, and gaps where nothing was recorded are left out. Exported clips are kept until you delete them; **Settings → Recording → Exported clips** can delete clips in NeuroWatch's own exports folder after a number of days.
- **Signed exports:** each clip exported from the desktop comes with a manifest of its files' checksums, signed by the recorder's own key, and the window shows the key's fingerprint. **Verify Export…** in the same window (or `nw-backend --verify-export`, or a standalone Python script) says whether a clip is exactly as the recorder exported it, which file changed if not, or that it is unsigned or signed by another recorder. What a valid signature does and does not prove: [Signed exports](docs/signed-exports.md).
- **Evidence packs:** **Evidence Pack…** (in the Export Video window, beside an event's **Export Clip…**, or on a bookmark) saves one incident's footage from up to 16 cameras as one folder or `.zip`: a clip per camera, a contact sheet of stills, a summary (`summary.txt` and `summary.json`: title, notes, time range, gaps, events, and how far each ONVIF camera's clock was from the recorder's), and one signed manifest covering every file. Clips are copied as recorded; **Play anywhere** makes every clip H.264 instead; **Burn in timestamp** draws the recording time into the pictures. It runs in the background at low priority with progress and **Cancel**, and the window shows the pack's path, number of files, whether it was signed and the key fingerprint. Packs are checked like any signed export, as a folder or as the `.zip`, and are never deleted by the exported-clips clean-up. See [Evidence packs](docs/signed-exports.md#evidence-packs).
- **Export from the web portal:** a camera's **Export** tab in NeuroWatch Cloud lets you play its recordings and drag the start and end of a clip on the timeline; the recorder makes the MP4 and uploads it for download through the portal.
- **Export watermark (optional, off by default):** **Settings → Recording → Export watermark** burns the camera name, the recording time of each picture, the site name and who exported it into exported clips and snapshots, for every camera or per camera. Recordings and live view are not changed. Watermarked exports need a hardware H.264 encoder (on Windows, Media Foundation's, which may run on the CPU) and are refused without one. See [docs/watermark.md](docs/watermark.md).
- **Search motion in an area:** in desktop Playback, click **Search Motion in Area…**, choose one camera and a time range of up to 24 hours, then **Load Recorded Picture**. Drag a rectangle on the still and click **Search Area**. The list shows when the area changed. Select a moment and click **Review Selected Moment** to jump to it in Playback. The search runs on the recorder and can be cancelled. It works with ordinary saved recordings, including USB camera recordings, without a motion plugin. It samples recorded pictures about five times per second (fewer if the recording has fewer), compares grayscale pixels in the rectangle at 320 × 240, and also compares with a picture about half a second older to catch gradual changes. A change of at least 20 gray levels must affect at least 5% of the unmasked rectangle, or form a compact patch: at least 16 changed pixels in one fixed 8 × 8 tile of the reduced picture, each next to at least two pixels that changed the same way (darker or brighter). Scattered changes, typical of compression noise, do not count toward a patch. For selections of at least 80 unmasked pixels, when about three quarters of the sampled pixels show a similar brightness shift, the search also requires that the changes differ from that shift by at least 20 gray levels. This reduces hits from roughly uniform lighting changes. Movement that starts and ends between two samples, objects smaller than about 7 × 7 pixels of the reduced picture, low-contrast movement, changes in colour alone, and broad changes resembling a uniform brightness shift may be missed. Local shadows, uneven lighting, heavy compression artefacts and camera movement can still count. A changed moment can begin before the visible change and extend briefly after it because the search compares pictures over time. Gaps are skipped, and unreadable files are reported. Privacy masks already in recordings stay black, and current masks are also excluded from the search and its drawing picture. Only one search runs at a time, using one decoder. Narrow the range if the search reaches 5,000 changed moments or 20,000 indexed files. Newly saved footage is available after it enters the recording index. Inter-frame video still needs its reference pictures decoded, so long searches take time.
- **Playback with sound:** recordings with audio play it back. The first camera with audio is heard; click another tile's speaker to switch, or the same one to mute. Sound keeps its normal pitch from 0.5× to 2× speed and is muted at faster or slower speeds.
- **Sound in the web portal:** live view and recordings watched in the portal carry the camera's sound too. It starts muted; click **Sound off** above the video to hear it. Recordings play their sound at 1× speed.

### Time zone
- NeuroWatch uses the computer's time zone (or `TZ`, as in [Docker](#running-in-docker)) unless you choose another for the recorder: **Settings → General → Time zone**, `neurowatch timezone set Asia/Tokyo` on the command line (`neurowatch timezone set system` goes back to the computer's, `neurowatch timezone` shows the zone in use), or the recorder's **Settings** in NeuroWatch Cloud (owners and admins). Choose a time zone by its name (such as `Asia/Tokyo` or `Europe/Berlin`) or **System default**; UTC offsets such as `+09:00` and POSIX `TZ` rules such as `EST5EDT` are not taken.
- It applies at once, without a restart, to the dates of the recording folders, recording schedules, alert rule hours and alert messages, the archive's hours, exported clips' names and watermarks, and the times the desktop app and the `neurowatch` commands show. The backend's log and the audit log's CSV export stay in UTC.
- Changing the time zone near midnight moves new recordings to the day folder of the new zone's date; recordings already written keep their folders, and playback finds them all.
- A linked recorder reports the time zone it uses to NeuroWatch Cloud, for the times in email alerts and the day of the daily email allowance (unless the recorder has its own **Time zone for email alerts** in the portal). The portal shows times in your browser's time zone and names the recorder's.

### Always recording, in the background
- NeuroWatch keeps recording after you close the window. By default it starts by itself when you log in. Configure **Settings → Startup** to change this or to record from boot, before anyone signs in (Linux and Windows; see [Recording before sign-in on Windows](#recording-before-sign-in-on-windows)).
- A **tray icon** shows NeuroWatch's state at a glance. Hover over it for a short summary, or open its menu to open NeuroWatch or start, stop or restart recording.
  - The **bottom dot** is green when everything is fine, amber when something needs attention, red when NeuroWatch is stopped or every camera is offline, and grey while starting or stopping.
  - A small **red dot at the top** appears when there's a problem: cameras offline, a recording that failed, the cloud unreachable, or the computer struggling (CPU, memory or graphics). The menu names each problem.
- **Headless mode** for a computer without a screen: NeuroWatch can run without the desktop window. On Linux with a systemd user service and boot startup enabled, recording starts even if nobody logs in. See [Running without a screen](#running-without-a-screen).

### NeuroWatch Cloud (optional)
NeuroWatch Cloud is an optional online service for browser access. Its plans are separate from the desktop license; see [neurowatch.app](https://neurowatch.app) for current plans. Cloud support is built into every download and source build.
- Link NeuroWatch to your NeuroWatch Cloud account with a one-time code (**Settings → Cloud**, or click **Cloud** in the status bar).
- Then watch live video and recordings from a web browser, with camera thumbnails.
- Manage it from the web portal, with or without a screen: add and edit cameras, turn recording on or off, and choose the recording drive. The desktop app shows changes made there at once. You can also see the same diagnostics as in the desktop app.
- The portal's settings, camera management, event and plugin requests (camera addresses and passwords included) are encrypted between your browser and your recorder, so the cloud only passes them along and can't read them, and the recorder answers them only for browsers and phones it approved with a one-time pairing code made at the recorder, each with its own role. Live viewing, playback, Talk, clip exports, camera tile pictures and diagnostics also need such a browser or phone; the video itself is encrypted on the way but not end to end. See [Encryption in NeuroWatch](docs/encryption.md#neurowatch-cloud).
- Linking sends camera names and status, recording availability, the recorder's time zone and a short health summary to the cloud. If you set up email alerts in NeuroWatch Cloud, the recorder also sends the kind, camera, time and number of the events those rules ask for (no pictures or detail text). Live viewing, playback and clip exports send the data needed for those features; a clip export uploads the requested MP4.
- **Cloud Backup** (coming soon) copies chosen cameras off site as they record: everything they send, or only **event clips** around their motion and detections (5 seconds before and 15 after each by default). See [Cloud Backup](docs/cloud-backup.md).
- Without linking, NeuroWatch does not send recorder data to NeuroWatch Cloud. External alerts, if configured, send data to the destinations you choose independently.

### Floor plans
- Add pictures of your site as **floor plans** (PNG or JPEG) and place your cameras on them. Zoom in, set how large the cameras are drawn on each plan and turn them the way they face. Click a camera on a plan to watch it live; each camera shows whether it is online, recording, or has something going on now.
- Administrators add plans and place cameras; viewers and operators see them, limited to their own cameras. See [Floor plans](docs/floor-plans.md).

### Status and diagnostics
- A status bar shows disk space, CPU, memory, network speed, whether video is decoded by the graphics card, and the recorder and cloud connections.
- Open **≡ → Diagnostics** to see in plain words how your cameras and this computer are doing, and what to do about a camera that needs a look. Those come first; with many cameras you can search and filter.
- **Technical Details** shows how hard the computer is working and graphics card usage where the driver reports it. **Details** on a camera shows its frame rates and dropped frames, and draws each stream as a tree: its codec and incoming rate, its shared frame buffer, then everything reading it (Recording, Video wall, Web, plugins), with a box wherever a picture is decoded. The same view is in the portal. See [How it works](#how-it-works).
- **Camera security** (in Diagnostics, for admins) checks each camera and says in plain words what to fix: a default, empty or short saved password (compared with a list on this computer; nothing is tried on the camera), streams or camera control without encryption (`rtsp://`, `http://`), a changed or unchecked RTSPS certificate, the firmware version and when it changed (from ONVIF), and a camera set up at a public internet address. It cannot see port forwarding on your router. USB cameras and checks that do not apply are marked N/A. **Check Again** runs in the background; passwords never appear in the report.
- Light and dark themes.

### Coming later
A local web interface, a multi-site desktop dashboard and native mobile apps remain planned.

---

## How it works

For the technically curious: NeuroWatch is built so that the expensive part of a video recorder, decoding video, happens as rarely as possible.

```mermaid
flowchart LR
  cam([Camera]) -->|"RTSP · H.264 / H.265"| conn["One connection per stream<br/>parsed, never decoded"]
  conn --> buf[("Frame buffer<br/>latest GOP, compressed")]
  buf -->|reference| rec["Recording<br/>MKV segments, as sent"]
  buf -->|reference| web["Browser<br/>WebRTC, forwarded as-is"]
  buf -->|reference| plug["Plugin<br/>local socket · TLS · QUIC"]
  buf -->|reference| dec{{"Decoder<br/>only for a wall on screen<br/>or a stream you choose"}}
  dec --> wall["Desktop wall"]
  dec -.->|"shared pictures"| plug
```

- **One connection, one buffer.** Each camera stream is opened once. Its compressed units go into a buffer that keeps the latest group of pictures (from the last keyframe), and recording, the desktop wall, browsers and plugins all read references to the same units, not copies. A new viewer or plugin starts from that keyframe straight away.
- **Bounded, independent readers.** Every reader has its own bounded queue that skips ahead to the next keyframe or drops its oldest units when it falls behind. A slow browser or a busy plugin never holds up the camera or recording.
- **Recording and viewing without decoding.** Video goes to disk as the camera compressed it (segmented Matroska), browsers receive it forwarded unchanged over WebRTC, and exports copy it into MP4. None of these decodes or re-encodes video, with one exception: when a browser can't play a camera's H.265 and the camera has no H.264 stream to show instead, the recorder converts it for that browser (to H.264 on the graphics card, or VP8 on the processor) and says so on screen; the conversion stops when the last such viewer leaves.
- **Decode once, share the pictures.** The desktop decodes only the cameras on screen, on the graphics card where it can (VA-API, NVDEC, Direct3D 11/12, Quick Sync, V4L2), with smaller substreams in grids. Plugins on the same computer reuse those pictures, or the pictures of a stream you choose to decode all the time, instead of decoding the camera again; a wall showing that stream borrows them too. Pictures are copied into each plugin's private read-only buffer, and graphics memory never leaves its pool.
- **Pictures never reopen a camera.** Event pictures and portal thumbnails come from a recorded keyframe or a stream that is already open; only when there is neither does NeuroWatch ask the camera.
- **Streams close when unused.** A stream nobody needs lingers a few seconds, then disconnects, and opens again on demand.

**Why Rust.** A recorder runs for months, so the engine (`nw-backend`) is compiled Rust on the Tokio async runtime: no garbage collector to pause it while video arrives, memory safety checked at build time for a program that parses video from devices on your network, and ownership rules that let one compressed unit be shared by many threads without copies or data races. GStreamer parses the media; the code in its streaming callbacks only wraps each unit and hands it on. The desktop window (Qt, Python) and every analytics plugin run as separate processes, so closing the window or a crashing plugin never stops recording, and a supervisor restarts the recorder if it ever exits unexpectedly.

**See it for yourself.** Diagnostics draws this path live for every camera, on the desktop and in the portal. Below, the Car park's sub stream is decoded all the time and shared by its wall and the motion plugin; the Front entrance's plugin reuses the wall's pictures; the Loading bay's plugin decodes by itself.

<img src="docs/images/desktop-diagnostics-flow.webp" alt="Desktop Diagnostics: three camera cards, each stream with its codec and incoming rate, its frame buffer, and its consumers; decoder boxes for an always-on stream, a video wall and a plugin that decodes by itself, and dashed boxes where the motion plugin reuses decoded pictures.">

<img src="docs/images/portal-diagnostics-flow.webp" alt="The same three cameras in the NeuroWatch Cloud portal's Diagnostics page, drawn as trees in the portal's light theme.">

Load figures for your setup are not something a README can give: the load depends on your cameras, codecs, graphics hardware and how many are on screen. Measured runs on named machines are below, and Diagnostics shows the real numbers for your own recorder. The full design, with sequence diagrams, is in [docs/technical](docs/technical/README.md) (also at [neurowatch.app/docs](https://neurowatch.app/docs)), and [docs/analytics-plugins.md](docs/analytics-plugins.md) describes the plugin protocol and SDKs.

**Technical documentation**, with sequence diagrams, is on the website at [neurowatch.app/docs](https://neurowatch.app/docs) and in this repository under [docs/technical](docs/technical/README.md), generated from the same source.

---

## Performance and reliability

### How many cameras can a 6-core PC handle? 64 cameras recording and live

**About a third of a 6-core CPU recorded 64 cameras while all 64 were decoded and shown live.**

On 31 December 2026, NeuroWatch recorded 64 cameras and, at the same time, decoded all 64 and showed them live on one 8×8 video wall. The PC had an Intel Core i7-8750H (6 cores, 12 threads), 16 GB RAM, an NVIDIA GTX 1060 6 GB and Windows 11. NeuroWatch used 33.8% of the CPU with Direct3D 12, 34.0% with NVIDIA NVDEC and 47.4% with CPU-only decoding. 100% CPU means the whole machine. This 6-core PC with a GTX 1060 handled 64 simulated camera streams, decoding every one for live view while recording them all.

How it was measured: the same 64-camera setup was run in three decoding modes, with all 64 cameras recording and displayed live at the same time. Resource use was recorded for NeuroWatch recording and decoding, for drawing the video wall, for NeuroWatch memory, and for the whole system. Results apply to this machine and setup.

*The machine and the cameras*

|  |  |
|---|---|
| Processor | Intel Core i7-8750H, 6 cores, 12 threads |
| Memory | 16 GB RAM |
| Graphics card | NVIDIA GTX 1060 6 GB |
| System | Windows 11 |
| Cameras | 64 simulated cameras: 32 H.264 cameras and 32 H.265 cameras |
| Recording | each camera recorded at 1920×1080, 15 fps |
| Live view | each camera decoded and shown live at 640×360, 15 fps, all 64 together on one 8×8 video wall |

CPU percentages are shares of the whole machine. 100% CPU means the whole machine.

*Results in three decoding modes*

| Measurement | CPU only | Direct3D 12 | NVIDIA NVDEC |
|---|---|---|---|
| Decoded by CPU / graphics card | 64 / 0 | 0 / 64 | 8 / 56 |
| CPU: recording + decoding | 34.9% | 21.5% | 22.0% |
| CPU: drawing the video wall | 12.5% | 12.3% | 12.1% |
| CPU: NeuroWatch in total | 47.4% | 33.8% | 34.0% |
| CPU: whole system, everything running | 60% | 46% | 53% |
| Memory: recorder | 0.96 GB | 2.19 GB | 4.11 GB |
| Memory: video wall window | 0.62 GB | 0.55 GB | 0.56 GB |
| Memory: NeuroWatch in total | 1.6 GB | 2.7 GB | 4.7 GB |
| Graphics card: video decoder load | 0% | 24% | 22% |
| Graphics card: memory used | Not measured | 1.1 GB | 4.3 GB |

The benchmark is also published at [neurowatch.app/benchmarks/64-cameras](https://neurowatch.app/benchmarks/64-cameras/). Earlier runs are in [Performance and reliability](docs/technical/performance.md).

### Earlier runs, 3 to 5 December 2026

Measured runs on real machines; the full figures are in
[Performance and reliability](docs/technical/performance.md), also at
[neurowatch.app/docs/performance](https://neurowatch.app/docs/performance).
Results are for these machines and cameras; other setups differ.

| Run | Machine | What it used |
|---|---|---|
| 21 hours, 6 cameras recording (1080p, H.264 and H.265) | Raspberry Pi 3 B+, 1 GB, SD card | about 37% of one core (9% of the Pi), under 75 MB of memory, no restart |
| 13 hours, 5 cameras recording (1080p) | Intel Core i7-8750H, 6 cores, 12 threads, 16 GB, Windows 11 | about half of one core (4% of the whole machine), under 90 MB of memory, no restart |
| A night on 0.2.3, checked camera by camera | both of the above | every camera that stayed online recorded 100% of the time |
| **64 cameras recorded and viewed live at the same time**, across two monitors | Core i7-8650U, 16 GB, integrated graphics, two monitors | recording alone about 1.5 cores and 66 GB of disk an hour; with cameras on both screens the graphics chip was the first limit (83% busy), then memory |

<img src="docs/images/performance-64-cameras-walls.webp" alt="Two monitors side by side, a NeuroWatch window on each: a 4×4 and a 5×5 wall of live cameras, 41 of the 64 cameras on screen while all 64 record.">

***Two monitors, one window each:** 41 of the 64 cameras live on screen while all 64 record. Footage: MEVA (Kitware, IARPA), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).*

To plan a recorder from these runs (disk space per camera, what runs out first, and how to check your own machine), see [Sizing a recorder](docs/sizing.md).

---

## Installing

Each link below opens the [downloads page](https://neurowatch.app/downloads) at the newest version. There is one download for everyone:

- **Free tier**: everything described here, for up to 16 cameras, free forever.
- **Licenses** for more cameras: 32 cameras $99, 64 cameras $299, 96 cameras $499, 128 cameras $699, 256 cameras $999; more than 256 cameras: [contact sales](mailto:hello@neurowatch.app). See [neurowatch.app/pricing](https://neurowatch.app/pricing). Activate a license in **Settings → License**, online with an activation key or offline with a license file; no reinstall is needed.

The desktop license and optional NeuroWatch Cloud plans are separate.

A license only limits **adding** cameras: cameras already configured keep running, even when there are more of them than the tier allows or the license file is missing or damaged. The one exception is a free trial: 14 days after it ends, with warnings, the cameras added over your limit stop until you add a license; cameras you had before the trial never stop. Adding another camera at the limit shows an upgrade prompt. See [Licensing](docs/licensing.md). Older versions, release notes and checksums are on the [Releases page](https://github.com/ttheekw/Neurowatch/releases). NeuroWatch is new: it works, but hasn't been tested on many computers yet, so please [report problems](https://github.com/ttheekw/Neurowatch/issues).

On Ubuntu, Debian, Linux Mint and Fedora you can **double-click** the downloaded package and choose **Install**; the terminal command next to it does the same, run in the folder you downloaded it to (usually `~/Downloads`):

| System | Download | Install |
|---|---|---|
| Windows 10/11 (64-bit) | [Installer (.exe)](https://neurowatch.app/downloads?version=latest&platform=windows&arch=x86_64&kind=installer) | Run the installer, then open NeuroWatch from Start. Windows may warn that the installer is unrecognised: choose **More info → Run anyway** ([why](#windows-protected-your-pc)). |
| Windows 10/11 (portable) | [.zip](https://neurowatch.app/downloads?version=latest&platform=windows&arch=x86_64&kind=portable) | Extract it, then run `neurowatch.cmd` |
| Ubuntu 22.04+, Debian 12+, Linux Mint 21+ (64-bit PC) | [.deb](https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=deb) | Double-click → **Install**, or `sudo apt install ./neurowatch*_amd64.deb` |
| Ubuntu 24.04+, Debian 13+ (ARM64) | [.deb](https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=deb) | Double-click → **Install**, or `sudo apt install ./neurowatch*_arm64.deb` |
| Fedora 43+ (64-bit PC) | [.rpm](https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=rpm) | Double-click → **Install**, or `sudo dnf install ./neurowatch*.x86_64.rpm` |
| Fedora 43+ (ARM64) | [.rpm](https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=rpm) | Double-click → **Install**, or `sudo dnf install ./neurowatch*.aarch64.rpm` |
| Arch Linux (64-bit PC) | [.pkg.tar.zst](https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=arch) | `sudo pacman -U ./neurowatch*-x86_64.pkg.tar.zst` |
| Other Linux (portable) | [x86_64](https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=portable) or [ARM](https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=portable) .tar.gz | `tar xzf neurowatch*-linux-*.tar.gz && ./neurowatch/neurowatch` (needs the system's desktop and audio libraries) |

Double-clicking opens the package in your software centre (App Center on Ubuntu 24.04 and later, Software on Fedora), which asks for your password and installs the system libraries NeuroWatch needs as well; then open **NeuroWatch** from your applications. If double-clicking opens another program (for example on Ubuntu 22.04), use the terminal command instead, with the `./` so the required libraries are installed too. Downloads include the video components NeuroWatch needs; you don't have to install any yourself. Motion detection and object detection are separate plugins: install them with one click on the **Plugins** page (see [Motion detection](#motion-detection) and [Object detection](#object-detection)).

On Linux the packages also add the account that runs the installation (through `sudo` or `pkexec`) to the `render` and `video` groups where those groups exist, so recording can access the graphics card, hardware video decoder and USB cameras before sign-in. Sign out and in again, or restart, for group changes to take effect. Other accounts, and the portable download, add themselves to the device groups their distribution uses; if both exist, run `sudo usermod -aG render,video "$USER"`. Windows starts NeuroWatch when you sign in, or when Windows starts if you choose [recording before sign-in](#recording-before-sign-in-on-windows).

The Windows installer installs for your account and adds a Start Menu shortcut. Uninstalling stops the service and removes its startup entry; your configuration and recordings are preserved. Before removing a Linux package, run `neurowatch service stop` and `neurowatch service uninstall` from your own account.

<a id="windows-protected-your-pc"></a>**"Windows protected your PC" (SmartScreen).** Windows shows this blue warning, with "Unknown publisher", for programs that are not signed with a paid code-signing certificate, until many people have downloaded them. NeuroWatch's Windows downloads are not signed that way yet. The warning means only that Windows does not know who made the file; it does not mean anything was found in it. To install, choose **More info**, then **Run anyway**. Some antivirus programs warn about unsigned programs too; download only from [neurowatch.app/downloads](https://neurowatch.app/downloads) or the [Releases page](https://github.com/ttheekw/Neurowatch/releases). To make sure the file is the one we published, compare it with `SHA256SUMS` (see [Checking a download](#checking-a-download)); on Windows, `Get-FileHash .\neurowatch-*-setup.exe` in PowerShell prints the value to compare. If Windows blocks `neurowatch.cmd` from the portable version, right-click the downloaded `.zip` → **Properties** → tick **Unblock** → **OK**, then extract it again.

**System requirements**
- **64-bit PC (x86_64):** Ubuntu 22.04 or newer, Debian 12 or newer, Fedora 43 or newer, Arch Linux, or a similarly recent distribution (glibc 2.35 and GLib 2.72 or newer); or Windows 10/11.
- **64-bit ARM (arm64):** Ubuntu 24.04 or newer, Debian 13 or newer, Fedora 43 or newer, 64-bit Raspberry Pi OS based on Debian 13 (Trixie), or a similarly recent distribution (glibc 2.39 and GLib 2.80 or newer). Raspberry Pi OS Bookworm is too old: its glibc 2.36 is older than the 2.39 the ARM build needs, so the package refuses to install. 32-bit systems are not supported.
- **Raspberry Pi:** Tested by us on a Raspberry Pi 3 B+ (1 GB, Raspberry Pi OS 64-bit Trixie): NeuroWatch 0.2.2 ran headless and recorded six 1080p cameras for 21 hours with no restart, and on 0.2.3 every camera that stayed online was recorded all night. Other Pi models are not tested yet. Decoder support and performance depend on the model. H.265 is decoded on the processor on every Pi: NeuroWatch cannot use the Pi 4's and Pi 5's H.265 decoder yet, and says so in **Diagnostics** when it matters. Set cameras shown on the wall to H.264. Recording never decodes, so it is not affected. See [Raspberry Pi requirements](docs/system-requirements.md#raspberry-pi).
- macOS is not supported.
- To decode video on your graphics card, install its driver (on Linux, the Intel/AMD video acceleration driver or the NVIDIA driver). Without it, video is decoded on the processor.
- The release checks cover package installation on Ubuntu 22.04/24.04,
  Debian 12/13, Fedora 43 and Arch Linux. ARM installation checks cover Ubuntu
  24.04, Debian 13 and Fedora 43. Arch Linux ARM, RHEL, openSUSE and Alpine are
  not supported. See [system requirements](docs/system-requirements.md) for the
  minimum version of each distribution.

<a id="checking-a-download"></a>**Checking a download (optional).** Each release includes a `SHA256SUMS` file. Put it next to your download and run `sha256sum --ignore-missing -c SHA256SUMS` (Linux). `SHA256SUMS` is signed without a certificate of ours (Sigstore, from the release workflow's GitHub identity): download `SHA256SUMS.sigstore.json` too and check it with [cosign](https://docs.sigstore.dev/cosign/system_config/installation/) 3 or newer:

```
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity-regexp '^https://github\.com/<owner>/<repo>/\.github/workflows/release\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS
```

Replace `<owner>/<repo>` with this repository's name on GitHub. Windows installers are not Authenticode-signed yet, so Windows may show an "unknown publisher" warning ([why, and what to do](#windows-protected-your-pc)).

---

## Getting started

1. **Open NeuroWatch** from your applications menu, or run `neurowatch`. The first time, it sets up its background service and tray icon, so recording carries on after you close the window and resumes after a restart.
2. **Add a camera:** click **＋ Add Camera**.
   - **Search Network** lists the cameras NeuroWatch finds. Pick one, enter its password, choose its streams, and add it.
   - Or open the **Camera** tab and choose **Automatic** to load streams by address (over ONVIF, or at the usual RTSP addresses when ONVIF is off), or **Stream URLs** to enter one yourself, for example `rtsp://192.168.1.100:554/stream1`. Enter the camera's username and password in their fields. **Test Connection** checks the selected streams before you save.
3. **Recording:** new cameras are set to record by default (**Record this camera** on the camera's **Recording** tab). To record every camera at once, turn on **Enable local recording for all cameras** in **Settings → Recording**. That page is also where you choose the drive to record to.
4. **Watch recordings** in the **Playback** tab.
5. **Optional:** link to NeuroWatch Cloud from **Settings → Cloud** to watch from a browser.

On a new setup, a **Getting started** checklist in the corner of the live wall walks you through these steps. A step is ticked only once it is really done: a camera is added, video is being written to disk (a camera that is connected but not yet writing does not count), and the drive where recordings are saved has at least 10 GB free. Linking NeuroWatch Cloud and adding a plugin are optional steps. Each step has a button that opens the place to do it. The checklist closes by itself once the first three steps are done, or when you click its **✕**; **≡ → Getting Started** shows it again. Only administrators see it.

---

## Everyday use

### Keyboard and mouse

| Input | Action |
|---|---|
| `F11` | Full screen on/off |
| `Escape` | Leave single-camera view, or leave full screen |
| `Page Up` / `Page Down` | Previous / next page of cameras |
| `Home` / `End` | First / last page |
| `Ctrl+Shift+H` | Hide or show the panels around the video |
| `Ctrl+Shift+N` | Move a page of cameras to a new window |
| `Ctrl+1` … `Ctrl+9` | Switch to saved layout 1 … 9 (on the Live tab or in an extra window; not while typing in a text field) |
| Double-click a camera | Watch it alone; double-click again to go back |
| `Ctrl` + scroll | Zoom into a camera's picture |
| Drag a camera | Swap it with another, or move it to an empty slot |
| Drag a camera's corner | Make it larger or smaller |
| Right-click a camera | Edit, remove, choose stream or tile size, listen, PTZ, bookmark or talk (depending on the camera and your permissions) |

### The background service

NeuroWatch's recorder keeps running when the window is closed. **Settings → Startup** chooses what happens when you sign in: start NeuroWatch or not, stay in the background (tray icon) or open the window, record from boot before anyone signs in (Linux and Windows), and open the window in fullscreen. Use the tray icon to stop or restart it, or these commands (Linux; on Windows, use the tray icon):

| Command | What it does |
|---|---|
| `neurowatch service status` | Is NeuroWatch running, and does it start at login or boot? |
| `neurowatch service stop` | Stop recording (until you open NeuroWatch or start it again) |
| `neurowatch service start` / `restart` | Start or restart it |
| `neurowatch service uninstall` | Don't start NeuroWatch at login any more (it keeps running for now) |
| `neurowatch --no-autostart` | Open NeuroWatch without setting it up to start at login |

**Exit** in the tray menu asks whether to keep recording (only the icon closes) or to stop recording too.

#### Recording before sign-in on Windows

The installer ticks **Start recording when Windows starts** on a new installation, so cameras record after a restart even when nobody signs in. Windows asks for an administrator's permission to turn it on, and again to turn it off. If you refuse, or untick it, NeuroWatch starts when you sign in, and after a restart nothing is recorded until then. Updates and silent installs leave it as it is. Change it any time with **Record from boot** in **Settings → Startup**.

- NeuroWatch then registers a Windows Task Scheduler task, **NeuroWatch Recorder**, that starts the recorder 30 seconds after Windows starts, as your Windows account, without storing your password. It uses your settings, cameras and recordings.
- When you sign in, the NeuroWatch window and tray icon connect to that recorder instead of starting another one.
- Started this way, the recorder runs without your Windows password, so it can reach only this computer's own drives: keep recordings and exports on a local drive, not a network share or mapped drive.
- Until someone signs in, cameras record but NeuroWatch Cloud stays disconnected: the portal shows the recorder as offline and sends no alerts. Windows keeps the cloud key locked until then. When you sign in, the window or tray icon hands the key to the recorder, which takes it only if it is its own: its public half must match `cloud-node/node.pub`, which the recorder saves whenever it opens the key itself. A recorder started from boot may never do that, so if that file is missing, the window or tray icon creates it from the key it has just unlocked in your session before handing the key over. It never replaces the file. To connect before sign-in too, tick **Also connect to NeuroWatch Cloud before sign-in** under **Record from boot**. The cloud key is then locked to the computer instead of to your sign-in, so an administrator of that computer, or someone who steals its disk if the disk is not encrypted, could copy it and pose as your recorder. Leave it off on a shared computer. Turn it off before moving back to an older NeuroWatch version.
- To turn it off, untick **Record from boot**. Uninstalling NeuroWatch removes the task too (it asks for an administrator's permission). If you refuse that prompt, the uninstall stops: accept the prompt, or turn **Record from boot** off in **Settings → Startup**, then uninstall again.
- Before going back to an older NeuroWatch version, turn **Record from boot** off in **Settings → Startup**: versions released before it do not know the startup task and cannot remove it, not even when uninstalling.

---

## Running without a screen

On a Linux server or a small Linux computer with no display, you can set everything up over SSH.

**1. Install it.** Download the package for the computer from the downloads page ([Ubuntu/Debian 64-bit PC](https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=deb), [Ubuntu/Debian/Raspberry Pi OS ARM64](https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=deb), [Fedora 43+](https://neurowatch.app/downloads?version=latest&platform=linux&arch=x86_64&kind=rpm), [Fedora 43+ ARM64](https://neurowatch.app/downloads?version=latest&platform=linux&arch=arm64&kind=rpm)), copy it across if you downloaded it on another computer (for example with `scp`), and install it:

```bash
sudo apt install ./neurowatch_*.deb      # Ubuntu, Debian, Raspberry Pi OS (Trixie)
sudo dnf install ./neurowatch*.rpm       # Fedora 43+
```

**2. Link it to NeuroWatch Cloud and start it.** Create a one-time enrollment code on the **Recorders** page of [NeuroWatch Cloud](https://neurowatch.app) (valid five minutes), then, as the account that should own the recordings (not root):

```bash
neurowatch --headless --link CODE --name "Head Office"
```

**3. Pair your browser.** A recorder takes changes, and starts video, only for browsers and phones paired with it. In another terminal on the recorder:

```bash
neurowatch cloud pair
```

Signed in to NeuroWatch Cloud, scan the QR code or open the link it prints, then press **Pair this browser**; check that the page shows the same fingerprint as the terminal. A code works for one browser or phone and lasts 10 minutes. Pairing needs NeuroWatch 0.3.0 or newer.

**4. Add cameras from your browser:** open the recorder in NeuroWatch Cloud, then **Settings**, to search for cameras, turn on recording and choose the drive.

Without NeuroWatch Cloud, start it with just:

```bash
neurowatch --headless
```

NeuroWatch starts as a background service. On Linux with systemd, it enables startup at boot using user lingering; if permission is needed, follow the command shown or see Troubleshooting below. The terminal shows what it's doing: cameras coming online, recording starting, events such as motion or a camera going offline, and the cloud connection. Press **Ctrl+C** to stop watching; NeuroWatch keeps recording. `neurowatch events` lists what happened while you weren't watching.

To record to another folder, for example on a ZFS dataset or an NFS or SMB share, `neurowatch storage list` shows the drives recordings can go to and `neurowatch storage set PATH` records to an existing folder on one of them. Recordings made so far stay where they are. See [Recording to a ZFS dataset or a NAS share](docs/docker.md#recording-to-a-zfs-dataset-or-a-nas-share). `neurowatch storage add PATH` records to one more folder, on another drive, and `neurowatch storage remove PATH` stops using one; cameras are spread over them so the drives fill evenly. `neurowatch storage failover PATH` sets a failover folder recording continues in while the recording folder can't be used (`neurowatch storage failover` shows its status, `off` turns it off).

The recorder uses the computer's time zone (or `TZ`) unless you choose another: `neurowatch timezone` shows the time zone in use, `neurowatch timezone set Asia/Tokyo` sets it and `neurowatch timezone set system` goes back to the computer's. See [Time zone](#time-zone).

With NeuroWatch Cloud:
- Once linked, manage its cameras, recording and drive from the web portal (open the recorder, then **Settings**).
- From another terminal: `neurowatch cloud status`, `neurowatch cloud link CODE --name NAME`, `neurowatch cloud unlink --yes`.
- Approve the browsers and phones that may watch and change settings from the web portal: `neurowatch cloud pair` prints a one-time pairing code with its QR code, and `neurowatch cloud devices` lists the approved ones (`neurowatch cloud revoke DEVICE_ID` and `neurowatch cloud set-role DEVICE_ID ROLE` change them). In the desktop app: **Settings → Cloud**. See [Encryption in NeuroWatch](docs/encryption.md#neurowatch-cloud).
- Let an AI app on this computer (an MCP client) use the recorder within limits you choose: `neurowatch mcp enable [--access view|manage] [--pictures]` turns on the local assistant server, which is off by default, and the AI app then starts `neurowatch mcp` (over SSH from another computer: `ssh HOST neurowatch mcp`). `neurowatch mcp status`, `neurowatch mcp policy` and `neurowatch mcp disable` show, change and turn it off; in the desktop app: **Settings → Cloud → AI assistant on this computer**. Its requests stay on this computer, and changes that need a one-time confirmation (removing a camera, making a camera record or keep less, or removing, turning off or narrowing an alert rule) are done in the desktop app. It needs a recorder linked to NeuroWatch Cloud, and the Windows app cannot be started by an AI app this way yet. See [Encryption in NeuroWatch](docs/encryption.md#neurowatch-cloud).
- Opening the desktop app on the same computer switches NeuroWatch back to desktop mode.

---

## Running in Docker

NeuroWatch is also published as two container images for Linux (64-bit PC and ARM64):

- `ghcr.io/ttheekw/neurowatch:latest`: the **headless** recorder, without a window. Use it on a server and watch through NeuroWatch Cloud.
- `ghcr.io/ttheekw/neurowatch:gui`: the full app, with its **window** on your screen.

Both keep their settings and recordings in two folders you create first:

```bash
mkdir -p ~/neurowatch/data ~/neurowatch/recordings
```

**Headless recorder** (starts again with Docker until you stop it):

```bash
docker run -d --name neurowatch --restart unless-stopped --network host \
  --user "$(id -u):$(id -g)" --stop-timeout 30 \
  --cap-drop ALL --security-opt no-new-privileges \
  -v ~/neurowatch/data:/data -v ~/neurowatch/recordings:/recordings \
  ghcr.io/ttheekw/neurowatch:latest
```

Link it to NeuroWatch Cloud with an enrollment code from the web portal:

```bash
docker exec --user "$(id -u):$(id -g)" neurowatch neurowatch-docker cloud link CODE --name "Head Office"
```

Then pair your browser, so it can watch, add cameras and change settings (NeuroWatch 0.3.0 or newer):

```bash
docker exec --user "$(id -u):$(id -g)" neurowatch neurowatch-docker cloud pair
```

Signed in to NeuroWatch Cloud, scan the QR code or open the link it prints, then press **Pair this browser**; check that the page shows the same fingerprint as the terminal.

**With the window** (run from your desktop session; on Wayland desktops this uses XWayland):

```bash
xhost +SI:localuser:$(id -un)
docker run -d --name neurowatch-gui --network host \
  --user "$(id -u):$(id -g)" --stop-timeout 30 --shm-size 1g \
  --cap-drop ALL --security-opt no-new-privileges \
  -e DISPLAY -v /tmp/.X11-unix:/tmp/.X11-unix:ro \
  -v ~/neurowatch/data:/data -v ~/neurowatch/recordings:/recordings \
  ghcr.io/ttheekw/neurowatch:gui
```

Closing the window stops the container and recording, so use the headless image to record around the clock.

**Graphics card, sound and time zone.** Add these options to either command, before the image name:

| For | Add | Needs on the computer |
|---|---|---|
| Your time zone (recording schedules, folder dates and the times commands print; otherwise UTC, unless you choose one in NeuroWatch, see below) | `-e TZ=Europe/Berlin` (your zone's name) | Nothing |
| Intel or AMD graphics (VA-API) | `--device /dev/dri --group-add "$(stat -c %g /dev/dri/renderD128)"` | The graphics driver (included with Linux) |
| NVIDIA graphics (NVDEC) | `--gpus all` | The NVIDIA driver and the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html) |
| Camera sound through your speakers (window only) | `-v "$XDG_RUNTIME_DIR/pulse/native:/run/host/pulse" -e PULSE_SERVER=unix:/run/host/pulse` | PulseAudio or PipeWire (most desktops); check that `$XDG_RUNTIME_DIR/pulse/native` exists first |

A time zone chosen in NeuroWatch overrides `TZ` and needs no new container: `docker exec --user "$(id -u):$(id -g)" neurowatch neurowatch-docker timezone set Asia/Tokyo` (`timezone set system` goes back to `TZ`, `timezone` shows the zone in use), **Settings → General → Time zone** in the window, or the recorder's **Settings** in NeuroWatch Cloud. See [Time zone](docs/docker.md#time-zone).

With a graphics card option, the status bar shows **VA-API** or **NVIDIA NVDEC** instead of **CPU Decode** (or check with `docker logs neurowatch 2>&1 | grep "Hardware acceleration"`). Without one, video is decoded on the processor. After changing options, remove the container and run it again (`docker stop neurowatch && docker rm neurowatch`); your settings and recordings stay. Step-by-step setup for each card, the NVIDIA Container Toolkit, and what to do if it still says CPU Decode: [Decoding on the graphics card](docs/docker.md#decoding-on-the-graphics-card-va-api-nvidia).

**Day-to-day:** `docker logs -f neurowatch` shows what it's doing, `docker stop neurowatch` stops it (it finishes its recordings first), `docker start neurowatch` starts it again. Run only one of the two at a time: they share the data folder.

**Updating:** `docker pull ghcr.io/ttheekw/neurowatch:latest` (or `:gui`), then `docker stop neurowatch && docker rm neurowatch` (or `neurowatch-gui`) and run the same command again. Your cameras and recordings stay in the folders.

From a copy of this repository, `scripts/docker.sh headless` or `scripts/docker.sh gui` does all of the above, including the graphics card and sound, and `scripts/docker.sh status | logs | stop` controls it. The images are the one official build: without a license they run up to 16 cameras, and a license activated in **Settings → License** (kept under `/data`) raises the limit ([Licensing](docs/licensing.md)). Details: [NeuroWatch in Docker](docs/docker.md).

**Unraid:** a template for the headless recorder, with the setup steps (folders for `nobody:users`, linking to NeuroWatch Cloud from the Unraid terminal, the graphics card), is in [`packaging/unraid/`](packaging/unraid/README.md).

---

## Troubleshooting

**No picture from any camera.** Check each camera with **Test Connection** in its settings, and make sure this computer can reach it.

**One camera shows no picture.** Check its address and password with **Test Connection** in the camera's settings. Make sure the camera is reachable from this computer. TCP (the default) works through most networks; UDP doesn't always.

**A camera shows "Certificate changed".** The camera presented another RTSPS certificate than the one NeuroWatch trusted when it first connected, so NeuroWatch does not connect to it. See [RTSPS cameras and their certificates](#rtsps-cameras-and-their-certificates) to review and accept the new certificate, or reset the pinned one.

**A camera shows a picture but "Recording failed".** NeuroWatch checks that video is actually being saved, not only that the camera is connected. If nothing reaches the recording drive, it restarts that camera's recording and then reconnects the camera. If that doesn't help, within a few minutes a **Recording failed** entry in Events says why: for example the drive is full, read-only or not writable, or the camera sends video nothing can be made of. It keeps trying, and recording resumes by itself once the cause is gone.

**A USB camera shows a picture but is not recorded.** A USB camera sends pictures that must be compressed before they can be recorded. NeuroWatch does that once, as H.264, on the computer's graphics hardware: VA-API (Intel or AMD graphics on Linux), NVENC (NVIDIA), Quick Sync (Intel), Media Foundation (Windows) or V4L2 (some single-board computers). It does this only while the camera's recording is on; a USB camera that is not recorded is shown directly, as before. It never uses a software H.264 encoder such as x264. On some Windows PCs, the Media Foundation encoder may run on the CPU rather than the graphics hardware. On a computer without one that works, the camera is still shown live and its recording reads **Recording failed**, saying a hardware H.264 encoder is needed. If an encoder stops working for a camera, NeuroWatch goes back to showing that camera directly, without recording it, until it is restarted. While a USB camera is recorded, NeuroWatch is the only program reading it, so a **Test Connection** on it can say the device is busy.

**The web portal says USB cameras are turned off.** For privacy, the portal cannot see or add the recorder's USB cameras until you allow it on that computer: **Settings → Cloud → Let owners and admins add this computer's USB cameras from the web**. It is off to begin with, and nobody can turn it on from the web. On a computer without a display, set `"web_portal": {"add_usb_cameras": true}` in `config.json` and restart the recorder. USB cameras you added in the app show in the portal either way.

**A USB camera can't be watched live in the web portal.** The portal shows a USB camera live only while it is being recorded, because the browser is sent the H.264 video made for the recording. Turn on the camera's recording. The computer needs a hardware H.264 encoder (see above).

**Events shows "Recording problem", "Archive failing" or "Recording index not written".** The entry's text says what is wrong. *Recording problem*: the camera is recorded, but it keeps only footage with events and nothing has reported an event for a day (check its detection), or the camera's video has faulty timestamps or a format that keeps changing (restarting the camera usually helps). *Archive failing*: check the archive drive is connected, writable and not full. *Recording index not written*: the drive holding NeuroWatch's own data is probably full.

**Windows: a "Recording problem" says disk defragmentation is running.** Windows' disk defragmentation (**Optimize Drives**) keeps a hard disk busy for a long time, and video written to that disk meanwhile can stall or slow down. NeuroWatch checks every few minutes, without administrator rights, whether it is running while a recording drive is a hard disk (SSDs are only "retrimmed", and network shares are not affected), and says so in Events until it stops. When it is only scheduled, **System Health** shows a note instead. To keep it off the recording drive, open **Optimize Drives** (search the Start menu for `dfrgui`), select **Change settings**, then **Choose**, and untick the recording drive, or make it run less often. Or turn off the **ScheduledDefrag** task in Task Scheduler (**Task Scheduler Library → Microsoft → Windows → Defrag**).

**Linux: a "Recording problem" says disk maintenance is running.** Some Linux maintenance jobs keep a disk busy for minutes or hours, and video written to it meanwhile can stall: a software RAID check, resync or rebuild, a ZFS or btrfs scrub, a btrfs balance, `e4defrag` or `xfs_fsr`, and long runs of `fstrim` or `updatedb`. NeuroWatch checks every few minutes, as an ordinary user, whether one of them is working on a recording drive (network shares are not affected, and a quick trim or index run is not reported), and says so in Events until it stops. When one is only scheduled by a systemd timer, **System Health** shows a note instead. What to change:

- `updatedb`: add the recording folder to `PRUNEPATHS` in `/etc/updatedb.conf` so the file index leaves the recordings out.
- `fstrim`: run it less often or at a quiet time (`sudo systemctl edit fstrim.timer`), or leave the recording filesystem out with the mount option `X-fstrim.notrim` in `/etc/fstab`.
- RAID checks and rebuilds: let them finish. A rebuild restores the array's redundancy. Schedule checks for a quiet time (the `mdadm` checkarray cron job or `mdcheck_start.timer`) rather than turning them off.
- ZFS and btrfs scrubs: schedule them for a quiet time rather than turning them off. A running ZFS scrub can be paused with `sudo zpool scrub -p <pool>`.

**The tray icon doesn't appear (Ubuntu/GNOME).** GNOME needs the *AppIndicator* extension to show tray icons. Ubuntu includes it. On other GNOME desktops, install "AppIndicator and KStatusNotifierItem Support". NeuroWatch keeps recording either way.

**NeuroWatch doesn't start, or stops.** Run `neurowatch service status`; if NeuroWatch could not start, it and the tray say why. The service log is at `~/.local/state/neurowatch/logs/service.log` (Linux) or `%LOCALAPPDATA%\Neurowatch\logs\service.log` (Windows). On Linux with the system service, `journalctl --user -u neurowatch-backend` also shows it. If the recorder stops unexpectedly, it starts again by itself, and the log says how it stopped. To find out more, turn on Settings → **Debug** → **Write an extended debug log**: it writes `backend-debug.log` in the same folder (**Open Folder**). Turn it off when you are done.

**A headless computer doesn't start NeuroWatch at boot.** Some systems don't let an account start its services at boot. Run `sudo loginctl enable-linger $USER` once.

**`Could not load the Qt platform plugin "xcb"`** (portable download). Run `sudo apt install libxcb-cursor0`. The `.deb`, `.rpm` and Arch packages install it for you.

---

## Privacy and responsible use

- Recordings are stored on your own drives. Linking NeuroWatch Cloud sends camera names and status, recording availability, the recorder's time zone and a short health summary, and supports remote video, diagnostics and clip exports for paired browsers. Exported clips are uploaded for download through the portal.
- **Cloud Backup** (coming soon: new backups can't be started yet; optional, per camera, paid in the portal) is the one feature that stores your video in the cloud. It sends only cameras with a plan, as they record: everything they send, or only event clips around their motion and detections if the plan says so ([Cloud Backup](docs/cloud-backup.md)). Footage stays on the backup server for the package's instant-playback time, then in archive storage for its archive days. Clips you keep, and footage held after a recorder goes offline without warning, are kept 7 days. The recorder encrypts each minute of video (and sound, if the plan includes it) before it leaves, to a key your browser makes and an owner approves on the recorder from a paired browser: NeuroWatch Cloud has only the key's public half, and the backup server stores only encrypted footage. Without the secret half, stored footage cannot be opened or recovered. Footage waiting on the recorder while the backup server can't be reached is kept encrypted too. A camera without a valid, approved backup key is not backed up, and nothing is sent to a backup server that is not up to date. The backup server still sees each file's times and size. See [Encryption](docs/encryption.md#neurowatch-cloud).
- **Email alerts** (optional, set up in NeuroWatch Cloud, which sends the email): for events an email rule asks for, the recorder sends the cloud each event's kind, camera, start time and number, and nothing else (no picture, detail text or camera-supplied text). With no email rules it sends none.
- External alerts do not require a cloud link. ntfy, Telegram and webhook channels send event details and, if enabled, pictures to their configured destinations.
- **Checking for new versions:** while it is open, the desktop window checks `neurowatch.app` for a new NeuroWatch version, sending nothing about you or your recorder; see [desktop update notices](docs/desktop-updates.md), which also says how to switch it off.
- **Installing plugins:** NeuroWatch downloads NeuroWatch Motion or NeuroWatch Detect only when an administrator clicks **Install and Enable**, **Update** or **Reinstall** on the Plugins page, and asks for the latest version only when one clicks **Check for Update**; opening the Plugins page never goes online. It then connects only to GitHub: `github.com`, and `objects.githubusercontent.com` or `release-assets.githubusercontent.com`, where GitHub serves release files. The requests carry the name `NeuroWatch-PluginInstall` and nothing that identifies you, this computer, your cameras or your NeuroWatch version; like any website, GitHub sees your IP address.
- Camera addresses can contain passwords. NeuroWatch stores them in its settings file (`~/.config/neurowatch/config.json` on Linux), so keep your computer account secure and don't share that file.
- **Encryption:** connections to NeuroWatch Cloud are encrypted; connections to cameras are encrypted only when the camera offers it (`rtsps://` or HTTPS). NeuroWatch does not encrypt recordings, exports or its settings file on disk: use disk encryption (BitLocker on Windows, LUKS on Linux) or encrypted network storage for every drive NeuroWatch uses. Which connections are encrypted and what is stored where: [Encryption in NeuroWatch](docs/encryption.md).
- **Use NeuroWatch lawfully.** Video surveillance is regulated in many places. You are responsible for following the rules that apply to you, for example privacy and data-protection law, notices and signage, consent, and how long you keep footage. Don't record people where they expect privacy, and don't use NeuroWatch for anything unlawful. The NeuroWatch authors don't operate your local installation; optional cloud access and external alerts transmit data as described above.

---

## Disclaimer

NeuroWatch is free, open-source software provided **as is, without any warranty**, and used at your own risk. To the extent the law allows, its authors and contributors are **not liable** for any loss or damage from using it, including missed, lost or corrupted recordings. It is not a guaranteed security, safety or alarm system: test that it works for you and keep backups of footage you need. The full disclaimer is in [`NOTICE`](NOTICE); the [licence](LICENSE) (sections 7 and 8) governs.

---

## Licensing

This is a summary, not legal advice; the licence texts govern.

**Local recording is free and Apache-licensed, and it will stay that way.**

- **The NeuroWatch app is open source** under the [Apache License 2.0](LICENSE): live view, recording, playback, export and headless mode, free for any use, including business use. Without a license it runs up to 16 cameras, free forever; a [license](docs/licensing.md) raises the limit to 32 to 256 cameras. Capacity depends on your hardware.
- **You may use, change and share it**, also in your own products, open or closed. When you share it, keep the [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE) files and mark the files you changed. The licence includes a patent grant from contributors.
- **NeuroWatch Cloud is an online service with its own terms.** The cloud-related code in this repository is open source under the same licence. Hosted service plans are separate from the desktop purchase; see [neurowatch.app](https://neurowatch.app) for current plans.
- **Trademark:** "NeuroWatch" and its logo are not licensed under the Apache License (see [`NOTICE`](NOTICE)). A modified version must use another name and must not be presented as the official NeuroWatch.

NeuroWatch builds on third-party software under its own licences, including GStreamer, Qt/PySide6 and many Rust and Python libraries. You are responsible for any codec or patent licensing that applies where you use it (for example H.264/H.265).

---

## For developers

Source builds include the same built-in NeuroWatch Cloud support as packaged downloads. A development build can also connect to a local development portal; release builds use NeuroWatch Cloud.

Build and run from source on Ubuntu/Debian:

```bash
git clone https://github.com/ttheekw/Neurowatch.git
cd Neurowatch
./neurowatch.sh --bootstrap --system --yes   # install the build tools and libraries (uses sudo)
./neurowatch.sh                              # build and open NeuroWatch
```

When launched from a source checkout, the desktop app stops the development recorder when you close its window and does not register login startup. Set `NW_DEV_KEEP_SERVICE=1` when launching to keep it running like an installed download. To use the real cloud instead of an automatically loaded local development portal, run `NW_CLOUD_ENDPOINT=https://neurowatch.app ./neurowatch.sh`.

More detail:
- [docs/system-requirements.md](docs/system-requirements.md): minimum OS version for each download
- [docs/sizing.md](docs/sizing.md): planning disk space and hardware for a recorder
- [docs/releasing.md](docs/releasing.md): building and publishing releases (pushing a `v*` tag builds and publishes one)
- [docs/code-signing.md](docs/code-signing.md): Windows code signing through SignPath (prepared, off until configured)

**Tests.** Pushes to `main` or `develop`, and pull requests targeting those branches, run Rust formatting, lints and workspace tests (with an 85% line-coverage gate on the Rust code), and Python lint, format, type and app tests, plus release and CI contract checks. Every push also runs the core guarantee scenarios: the real recorder against mock cameras and a fake cloud, checking that footage keeps being recorded and the cloud link survives. Optional media tests are separate. The **Rust** and **UI** badges at the top show how many of the tests that ran in the last run on `main` passed (UI: the desktop app's tests with the release and CI contract checks; skipped tests are not counted) and turn red when any failed; the **coverage** badge shows the Rust code's line coverage. Open a [run](https://github.com/ttheekw/Neurowatch/actions/workflows/ci.yml) to see its summary, a table of passed, failed and skipped tests per suite with the names of any failures, and the coverage report. To run the checks locally, see [CONTRIBUTING.md](CONTRIBUTING.md).

**Contributing.** Bug reports, ideas and pull requests are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md). Contributions are licensed under the Apache License 2.0, like the rest of NeuroWatch.
