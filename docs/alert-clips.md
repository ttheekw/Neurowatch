# Event clips in alert notifications

In **Alert Notifications → Channels**, edit a channel and enable the event
clip option (the channel’s boolean `attach_clip` setting in `config.json`).
It is off by default. Network channels with this option send the
event picture too, when one is available. Rules still select the events,
cameras, hours and cooldown as before.

For a camera event, NeuroWatch waits until the event ends, then includes the
camera's recording padding (10 seconds before and 15 seconds after by
default). It waits for the segment containing the end of that range to finish
writing and uses the normal MP4 export engine. The clip can begin a little
earlier at a video keyframe and recording gaps may be left out. Other alert
channels continue to receive their alerts while the clip is being prepared.

If an event continues for more than a minute after it triggers the alert, or
the padded range is longer than two minutes, the normal alert is sent.
NeuroWatch waits up to the configured recording segment length plus 30 seconds
(at most five minutes) for the footage, and up to another minute for the
export. Missing recordings, unavailable export capacity or unsupported video
also result in the normal alert. Up to 16 events can wait for clips at once.

| Channel | How the clip is delivered | Maximum clip size |
|---|---|---|
| This computer | Click the notification to open the local MP4 | Limited by available disk space |
| ntfy | A second notification with an MP4 attachment | 15 MB |
| Telegram | A second message with the MP4 as a document | 49 MB |
| Webhook | Base64 MP4 in the optional `clip_mp4_b64` JSON field, beside `picture_jpeg_b64` | 8 MB before base64 encoding |

On Linux desktops that provide the freedesktop notification service with
action support, clicking a system notification opens the clip for that
particular alert, even when several notifications are still visible. The
tray requests the default action and associates the service's notification
ID with the alert until the notification is clicked or closed. It keeps up
to 128 such associations in memory while running. Older or expired
notifications with no matching association are ignored.

On Windows, or on Linux when the notification service does not support
actions, is inaccessible (for example in some sandboxes), or fails, the
tray uses Qt's system-tray notifications. Qt's `messageClicked()` signal
carries no notification ID. A click therefore opens the clip of the most
recent alert shown through this fallback, if it has one. Windows tray
balloon callbacks (`NIN_BALLOONUSERCLICK`) identify only the tray icon.
Native Windows app notifications can carry activation arguments. Using
them would require a WinRT or Windows App SDK notification integration,
including application identity and activation handling for the installed
and portable apps. The installer's shortcut application ID alone does
not provide these callbacks. The existing tray uses Qt in both builds.

Some Linux services broadcast click signals to all listeners, including
Qt's tray backend. While native notifications may still be visible, Qt
clicks are ignored to avoid opening an unrelated clip when native and
fallback notifications coexist. The fallback messages are still displayed,
and individually tracked clicks still work. Subsequent fallback messages
can use Qt clicks once the native notifications have all closed and none
were evicted from the tracking limit, or the notification service restarts.

In-app alert cards also open the clip for the particular card clicked. If
the associated clip is missing or cannot be opened, a tray click opens
NeuroWatch and an in-app click opens the Events tab.

ntfy's [default attachment limit](https://docs.ntfy.sh/publish/#attachments)
is 15 MB, and the [Telegram Bot API](https://core.telegram.org/bots/api#senddocument)
accepts 50 MB files. The recorder uses decimal MB and leaves room for Telegram's
multipart request headers. The webhook limit bounds the size of its JSON
request, which grows by about a third with base64 encoding. A receiving server
may have smaller limits, quotas or other restrictions. If a clip exceeds the
limit or its upload is refused, the picture alert still goes through the usual
delivery path. A webhook that refuses the combined payload is retried with the
picture alone. The recorder does not provision public clip URLs.

Automatic clips are saved to the usual local exports folder and follow the
configured export retention setting. Automatic alert clips are unsigned.
They use the camera's recorded video,
including the privacy masks in effect when that footage was recorded, and
apply its export watermark settings. As with any export, footage recorded
before a privacy mask was saved is unchanged. USB camera recordings can
also be used when the recorder has a supported hardware encoder and recorded
the requested footage.

The channel's test button sends a test notification without event footage.
Cloud email alerts are unaffected.
