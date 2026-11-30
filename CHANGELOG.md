# Changelog

What changed in each NeuroWatch release, newest first. The release workflow
publishes each version's section as its release notes, so every version needs one
before it is tagged (`scripts/release_notes.py`). Earlier releases are listed on
the [releases page](https://github.com/ttheekw/Neurowatch/releases).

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
