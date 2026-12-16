# NeuroWatch on Unraid

This folder holds the Unraid template for the headless NeuroWatch recorder
(`ghcr.io/ttheekw/neurowatch:latest`): it records your IP cameras to a share
on the server. It has no window or web page of its own: you add, watch and
manage cameras in [NeuroWatch Cloud](https://neurowatch.app) after linking the
recorder. The image is the free edition, which records up to 16 cameras.

| File | What it is |
|---|---|
| `neurowatch.xml` | The container template |
| `ca_profile.xml` | The maintainer profile Community Applications shows for a template repository |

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

## Known limits

- **Time zone:** the container image has no time zone data, so the recorder
  uses UTC whatever `TZ` Unraid passes (schedules and timestamps follow UTC).

## Submitting to Community Applications

For the maintainer; the submission is done by the project owner.

1. Community Applications scans a GitHub repository. It needs
   `ca_profile.xml` at the **root** of that repository and one XML file per
   app (`templates/` is the usual folder): copy `packaging/unraid/ca_profile.xml`
   to the root and `packaging/unraid/neurowatch.xml` to `templates/`.
2. Submit the repository at <https://ca.unraid.net/submit> (new submission,
   then validate and scan).
3. Point `<TemplateURL>` in the copied template at the submitted file's raw
   URL. In this repository it points at `packaging/unraid/neurowatch.xml`
   here and may need updating to the submitted location.
