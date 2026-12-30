# NeuroWatch on Unraid

This folder holds the Unraid template for the headless NeuroWatch recorder
(`ghcr.io/ttheekw/neurowatch:latest`): it records your IP cameras to a share
on the server. It has no window or web page of its own: you add, watch and
manage cameras in [NeuroWatch Cloud](https://neurowatch.app) after linking the
recorder. It records up to 16 cameras for free; a license adds more.

| File | What it is |
|---|---|
| `neurowatch.xml` | The container template |
| `ca_profile.xml` | The maintainer profile Community Applications shows for a template repository |

These files are the source. They are copied to the template repository
[ttheekw/unraid-templates](https://github.com/ttheekw/unraid-templates), which
Community Applications reads: `ca_profile.xml` to its root and
`neurowatch.xml` to `neurowatch/neurowatch.xml`. Change them here, then copy
them there (see [Submitting to Community
Applications](#submitting-to-community-applications)).

## Install the template

NeuroWatch is not listed in Community Applications yet. Until it is, add the
template by hand once:

1. Open the Unraid terminal: the **>_** icon at the top right of the Unraid web
   page (this is the server's own terminal, not a container's console).
2. Download the template into your user templates:

   ```bash
   wget -O /boot/config/plugins/dockerMan/templates-user/my-NeuroWatch.xml \
     https://raw.githubusercontent.com/ttheekw/Neurowatch/main/packaging/unraid/neurowatch.xml
   ```

   This downloads the source copy from the NeuroWatch repository, which is
   always the newest: the template repository holds the same file once it has
   been copied there, and may lag behind.

3. Create the two folders and give them to the user the container runs as,
   `nobody:users` (99:100). `/mnt/user/neurowatch` becomes a new share; choose
   another path if you keep recordings elsewhere, and use it in step 4.

   ```bash
   mkdir -p /mnt/user/appdata/neurowatch /mnt/user/neurowatch
   chown 99:100 /mnt/user/appdata/neurowatch /mnt/user/neurowatch
   ```

4. On the **Docker** tab, choose **Add Container**, pick **NeuroWatch** under
   **Template**, check the two folders, and choose **Apply**.

## What the template sets

| Setting | Value | Why |
|---|---|---|
| Name | `NeuroWatch` | The container's name; the commands below use it |
| Network | `host` | Camera discovery (ONVIF multicast) and the camera event port 7681 |
| WebUI | `https://neurowatch.app` | The container's **WebUI** entry opens NeuroWatch Cloud, where you watch and manage the recorder |
| Data | `/mnt/user/appdata/neurowatch` → `/data` | Settings, recording index, cloud link key and logs |
| Recordings | `/mnt/user/neurowatch` → `/recordings` | Where the cameras record |
| Extra Parameters | `--user 99:100 --cap-drop ALL --security-opt no-new-privileges --stop-timeout 30 --restart unless-stopped` | Runs as `nobody:users` with no Linux capabilities and no way to gain privileges; gives the recorder 30 s to finish its files when stopped; starts it again if it stops by itself |

Keep `--user 99:100`, `--cap-drop ALL` and `--security-opt
no-new-privileges` when you edit Extra Parameters: the recorder needs none of
what they take away. If the container stops at once and its log says
`/data is not writable by uid 99`, run the `chown` from step 3 again for the
folder you chose.

## Link it to NeuroWatch Cloud

1. Create a one-time enrollment code on the **Recorders** page of
   [NeuroWatch Cloud](https://neurowatch.app) (valid five minutes) and copy it.
2. In the Unraid terminal (the **>_** icon, as above), run:

   ```bash
   docker exec -it --user 99:100 NeuroWatch neurowatch-docker cloud link --name "Unraid"
   ```

   Paste the code when it asks for it (`Enrollment code:`; what you paste is
   not shown). `--name` is the name the portal shows for this recorder. The
   command also reads the code from standard input, or you can give it as an
   argument
   (`… cloud link CODE --name "Unraid"`), but then it is visible in the
   server's process list while the command runs.
3. Check the link: `docker exec --user 99:100 NeuroWatch neurowatch-docker cloud status`.
4. Pair your browser, so it can add cameras and change settings (NeuroWatch
   0.3.0 or newer): run
   `docker exec --user 99:100 NeuroWatch neurowatch-docker cloud pair`, then,
   signed in to NeuroWatch Cloud, scan the QR code or open the link it prints
   and press **Pair this browser**. A code works once and lasts 10 minutes.

Then add your cameras in the portal (open the recorder, then **Settings**).

Run these commands from the Unraid terminal, not from the container's
**Console** in the Docker tab. The Console opens a shell as root, and root in
this container has no capabilities: it cannot read the recorder's files or
reach it, so the commands fail with `Operation not permitted`. Always pass
`--user 99:100` to `docker exec`. If you renamed the container, use its name
instead of `NeuroWatch`.

Other commands work the same way, for example:

```bash
docker exec --user 99:100 NeuroWatch neurowatch-docker service status
docker exec --user 99:100 NeuroWatch neurowatch-docker events
```

## Decoding on the graphics card (Intel or AMD)

Recording needs no decoding. The recorder decodes video only for a few things,
such as the pictures the portal shows and H.265 cameras watched in a browser
that can't play H.265; without a graphics card it does that on the processor.
To use an Intel or AMD card (VA-API):

1. In the Unraid terminal, find the card's group id:

   ```bash
   stat -c %g /dev/dri/renderD128
   ```

2. Edit the container and add this to **Extra Parameters** (switch to
   **Advanced View** to see them), with the number from step 1 in place of
   `NUMBER`:

   ```
   --device /dev/dri --group-add NUMBER
   ```

   `--group-add` is needed: the container runs as `nobody`, which is not in
   the card's group, so without it the card can't be opened. The container's
   log then says `/dev/dri/renderD128 is not accessible to uid 99; add
   --group-add N` with the number to use.
3. Apply. The log shows `Hardware acceleration: VA-API` when the card is in
   use.

NVIDIA cards and other details: [Decoding on the graphics
card](https://github.com/ttheekw/Neurowatch/blob/main/docs/docker.md#decoding-on-the-graphics-card-va-api-nvidia).

## Where recordings go

The cameras record to the **Recordings** folder (`/recordings` in the
container). `/mnt/user/...` paths are Unraid user shares, which reach the
container as a FUSE file system: NeuroWatch records there, but its
`storage list` and `storage set` commands leave FUSE file systems out, so they
do not offer that folder. To record somewhere else, change the **Recordings**
path in the template rather than using `storage set`.

## Updating and stopping

- **Update:** the Docker tab shows when a new image is out; choose **apply
  update**. Settings and recordings stay in the two folders.
- **Stop:** stopping the container (or the array) gives the recorder 30 s to
  finish its recordings. Recording stops until it starts again.
- **Logs:** the container's log icon on the Docker tab, or
  `docker logs NeuroWatch` in the terminal.

More about the images: [NeuroWatch in
Docker](https://github.com/ttheekw/Neurowatch/blob/main/docs/docker.md).

## Time zone

Unraid passes its own time zone (**Settings → Date and Time**) to the
container as `TZ`, and `TZ` sets the recorder's time zone: recording schedules,
the dates of the recording folders, exported videos' names and time stamps,
alert messages and the times the `neurowatch-docker` commands print (`events`,
`cloud status`) follow it. The image carries the time
zone data for this. A `TZ` the data does not know (a misspelt name, for
example) leaves the recorder on UTC. The recorder's own log (`docker logs`)
keeps UTC times, marked with a `Z`.

To give the recorder a different time zone than Unraid's, choose one in
NeuroWatch: it overrides `TZ` and is kept in the settings folder.

```bash
docker exec --user 99:100 NeuroWatch neurowatch-docker timezone                  # the setting and the zone in use
docker exec --user 99:100 NeuroWatch neurowatch-docker timezone set Asia/Tokyo   # use Tokyo time from now on
docker exec --user 99:100 NeuroWatch neurowatch-docker timezone set system       # back to Unraid's time zone (TZ)
```

From NeuroWatch Cloud it is the recorder's **Settings**, **Time zone** (owners
and admins). Only time zone names such as `Asia/Tokyo` are taken, not UTC
offsets such as `+09:00`. A change applies at once, without restarting the
container. Changing it near midnight moves new recordings to the day folder of
the new zone's date; recordings already written keep their folders.

The recorder reports the time zone it follows (the setting, else `TZ`) to
NeuroWatch Cloud, for the times in email alerts and the day of the daily email
allowance, unless the recorder has its own **Time zone for email alerts** in
the portal.

## Submitting to Community Applications

For the maintainer; the submission is done by the project owner.

Community Applications scans a public GitHub repository with
`ca_profile.xml` at its **root** and one XML file per app in a folder. For
NeuroWatch that is [ttheekw/unraid-templates](https://github.com/ttheekw/unraid-templates):

```
ca_profile.xml              ← packaging/unraid/ca_profile.xml
neurowatch/neurowatch.xml   ← packaging/unraid/neurowatch.xml
```

1. Check the files here: `scripts/unraid_lint.sh`.
2. Copy them to the template repository as above, unchanged, and push to its
   `main` branch. The template's `<TemplateURL>` already names that copy
   (`https://raw.githubusercontent.com/ttheekw/unraid-templates/main/neurowatch/neurowatch.xml`).
3. The first time, submit the template repository at
   <https://ca.unraid.net/submit> (new submission, then validate and scan).
   Later changes need only steps 1 and 2: Community Applications scans the
   repository again by itself.
