# Core guarantee tests

The two things a customer relies on, proved on every push: **footage keeps being
recorded** and **the cloud link survives**. They run the real `nw-backend` binary in a
sandbox, against mock RTSP cameras and a fake cloud, and judge it only over its own
control socket (`system.status`, `recording.*`, `export.*`, `cloud.*`, `plugins.*`) and
the files it writes.

## Running them

```bash
cargo build -p nw-backend -p nw-analytics-sdk     # a DEBUG build (needs clang >= 21):
                                                  # release builds ignore NW_CLOUD_ENDPOINT
uv run python tests/core/run_parallel.py          # all scenarios side by side (CI does this)
uv run python tests/core/run_parallel.py --only R1,R5
uv run pytest tests/core/test_r2_camera_dropout.py   # one scenario, or all in turn
```

Needs `ffmpeg`/`ffprobe`, GStreamer with x264 (`gstreamer1.0-plugins-ugly`) and the RTSP
server bindings for the mock cameras (`python3-gi gir1.2-gst-rtsp-server-1.0`; the cameras
run under the system Python, `nwcore/rtsp_camera.py`). `tests/core` is not in `testpaths`:
`uv run pytest` does not collect it.

Nothing touches your own NeuroWatch: every scenario gets a private directory (short, for the
Unix socket) with its own `NW_CONFIG`, `XDG_*`, `HOME`, recordings and `NW_IPC_ENDPOINT`, the
camera-event port (`events.push_port`) is 0, and `NW_CLOUD_*` / `NW_SERVICE` from your shell
are removed.

| Variable | Effect |
|---|---|
| `NW_CORE_BACKEND` | use this `nw-backend` instead of `target/debug/nw-backend` |
| `NW_CORE_BRIDGE` | use this `nw-analytics-bridge` (R6) |
| `NW_CORE_KEEP=1` | keep each sandbox (config, logs, footage) and print where |
| `NW_CORE_LOGS=dir` | on failure copy the recorder's logs into `dir/<test>/` (CI uploads them) |
| `NW_CORE_REQUIRE_SMALL_FS=1` | R4 and R11 fail instead of skipping when no small filesystem can be made |
| `NW_CORE_SMALL_FS=sudo\|userns` | force how R4 and R11 make their filesystems |
| `NW_CORE_GI_RUNTIME` | an unpacked `.../usr/lib` holding `*/girepository-1.0` with `GstRtspServer` |

## The scenarios

Segments are one minute long, the shortest the recorder allows (`recording.segment_minutes`).

| # | File | Passes when |
|---|---|---|
| R1 | `test_r1_recording.py` | 3 cameras record 200 s: every segment plays (decodes end to end), gaps < 2 s, every segment indexed (while recording and after), an export across a segment boundary is a valid MP4 |
| R2 | `test_r2_camera_dropout.py` | a camera stops for over a minute: reported `offline`; recording again <= 15 s after it returns; no empty or unplayable file; the other camera gapless |
| R3 | `test_r3_backend_killed.py` | `kill -9` of the backend under `nw-backend --supervise`: recording again <= 20 s; the cut-off segment still decodes; no empty file; the index catches up |
| R4 | `test_r4_storage.py` | on a 30 MB tmpfs at a 50 % threshold: cleanup deletes oldest indexed segments first, never the files the index does not know, and holds the drive at the threshold. Recording across local midnight (a `TZ` rule) puts segments in the new day's folder and the index sees it |
| R5 | `test_r5_cloud_misbehaves.py` | the fake cloud answers 401 (3 requests), has its clock 3 min ahead then behind, 422s the inventory, 500s everything, hangs, closes and aborts sockets, lists operations without one the recorder uses, stops listening, and finally closes with 4401: recording is never interrupted (same process, fresh footage, no gap over 2 s), the link is back <= 60 s after each (connected, inventory accepted), and `link_refused` appears only after the 4401 |
| R6 | `test_r6_plugin.py` | a plugin (Python SDK + bridge, `nwcore/hostile_plugin.py`) floods results, hangs its callback and crashes in a loop while bound to both cameras: recording uninterrupted |
| R7 | `test_r7_upgrade.py` | the config, index, recordings and cloud identity a real 0.2.1 recorder wrote (`fixtures/v0.2.1`): same camera records, every old row and file kept and playable, an old recording exports, linked again <= 60 s with the same node key |
| R8 | `test_r8_clock.py` | the recorder's clock stepped +3 min, -3 min and back (LD_PRELOAD shim, Linux): recording continues, the cloud clock offset is learnt, the link is back <= 60 s without reconnecting repeatedly; local time jumping an hour across midnight (a DST rule) while recording: the new day's folder is indexed |
| R9 | `test_r9_keyframes_stop.py` | a camera goes on sending video but no keyframe (the mock drops them on `SIGUSR1`, `MockCamera.stop_keyframes()`): within 90 s it no longer reads `recording` and the log says why; over three minutes the recorder's memory grows by less than 30 MB; recording is again under way within 60 s of the keyframes returning; no empty or unplayable file; the other camera gapless |
| R10 | `test_r10_drive_not_writable.py` | the camera's recording folder becomes read-only while the camera is fine: within 3 min its recording reads `failed` while the camera does not read offline, a **Recording failed** event says the drive cannot be written, no camera-offline event is raised; recording is again under way within 60 s of the folder being writable; the other camera gapless |
| R11 | `test_r11_recording_drives.py` | four cameras, two recording drives (small filesystems mounted as R4's is): equal cameras are split evenly over two empty drives; with one unmounted under the recorder, all cameras record to the other one within 60 s, one **Recording storage missing** event says recording continues, nothing is written into its empty folder; mounted again it is used after two minutes; no camera has a gap over 2 s and every file plays |
| R12 | `test_r12_wall_walk.py` | the real desktop window (offscreen) is used at random for 130 s, about 450 actions from a fixed seed, while four cameras record: grids, pages, extra windows, one camera or a SMARTV alone, full screen, layouts, the app closed and opened; first and now and then the SMARTV goes to an extra window and is opened large there. After every action the wall is whole, each camera on screen shows new pictures of its own within 15 s and one shown alone its main stream; no recording has a gap over 2 s and every file plays |
| R13 | `test_r13_disk_space.py` | 40,000 old events and 20,000 pictures are deleted (Settings → Disk Space) while two cameras record: gaps < 2 s, every segment kept, playable and indexed, the recorder answers within 1 s throughout, events of the last day stay |

R12 uses the actions of `tests/ui/wall_walk.py`, which `tests/ui/test_wall_walk.py` runs without a
recorder in every UI test run. `NW_WALK_SEEDS=7` walks another way; a failure prints its steps. The
fast one shortens them (`NW_WALK_SEEDS=0-99 NW_WALK_STEPS=250 uv run pytest tests/ui/test_wall_walk.py`
hunts wider); steps that found a bug go into its `FOUND`, and a new wall action into `ACTIONS`.

`test_fakecloud.py` (seconds, no recorder) holds the fake cloud to the shared fixtures.

## The fake cloud (`nwcore/fakecloud.py`)

Enrollment over HTTP (`claim-parameters`, `claim`, `confirm`, the real flow through
`cloud.begin`), then the node WebSocket: `challenge` / `authenticate` (the reply lists
`operations`) and one `challenge` + operation per request, `heartbeat`, `server_time` in every
reply, the portal's window for a request's times (more than 15 s ahead or 120 s behind its
clock: 409 `clock_skew`), 404 `unknown_operation` for an unlisted operation, close 4401 for a
node it no longer accepts. Misbehaviour is programmed per method (`rule`), the clock with
`set_skew`, the listener with `down`/`up`.

It is a stand-in, so it is checked against the shared fixtures
(`crates/nw-backend/src/cloud/link/fixtures`, which the portal keeps copies of): the challenge
reply and the claim parameters are compared key for key (`test_fakecloud.py`). **Not covered by
any fixture**: the `authenticate` reply,
inventory, check-in, coverage, thumbnail/config/diagnostics/export/event-notice pulls, publish
directives, backup and service tickets, the heartbeat reply and the WebSocket envelope. Request
signatures are **not verified** (the Rust tests and `node-auth-v1.json` cover signing). DNS
failure cannot be emulated (a refused connection stands in for it).

## R4's small filesystem

Cleanup holds the drive at `recording.disk_threshold_percent` of the drive's size, so the test
needs a drive a few minutes of footage can fill. A tmpfs is mounted with `sudo -n mount`
(GitHub's runners have passwordless sudo), else the recorder runs inside an unprivileged user
and mount namespace (`unshare -Urm`) and the test reads its files through `/proc/<pid>/root`.
Where neither works the test skips (fails when `NW_CORE_REQUIRE_SMALL_FS=1`).

## The v0.2.1 fixture

`fixtures/v0.2.1` is frozen on purpose: what a 0.2.1 recorder left on disk. Regenerate only
for a new previous release, with that release's binary:
`uv run python tests/core/fixtures/make_v0_2_1_fixture.py /path/to/nw-backend-v0.2.1`. The test
puts back paths and addresses (`@REC@`, `@CAMERA_URL@`, `@CLOUD@`) and sets `events.push_port`
to 0. `cloud-node/node.key` is a throwaway key of a fake node.

## Limits

* Windows: only `cargo test -p nw-backend --lib -- windows_zone local_time clock` runs there
  (`core-windows`, merges to main); the scenarios need GStreamer's RTSP server bindings, a
  Unix socket, signals and a mount namespace.
* The system clock cannot be set unprivileged; R8 steps the recorder's own clock instead. Time
  zone changes under a running recorder (it reads `TZ` once) are not covered.
* Segments are at least a minute, so R1 sees a handful of segments per camera, not many.
* Real cameras (odd RTSP servers, ONVIF, audio) and real hardware decoders are out of scope.

## The v0.2.1 fixture's key

`fixtures/v0.2.1/cloud-node/node.key` is a throwaway node identity, made by a 0.2.1 recorder linked only to the fake cloud in this sandbox (tenant and node ids are the fake cloud's random ones). It grants nothing anywhere; it is there so R7 can check that an upgraded recorder keeps its identity.
