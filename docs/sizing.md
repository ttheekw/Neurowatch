# Sizing a recorder

NeuroWatch is an open-source NVR (network video recorder) for IP cameras on Linux and Windows. This page helps you plan one recorder: how much disk each camera needs, what runs out first, which machines have been measured, and how to check your own. It uses only the measured runs on the [Performance and reliability](technical/performance.md) page, the [64-camera benchmark of 31 December 2026](https://neurowatch.app/benchmarks/64-cameras/) and the arithmetic shown here.

There is no single "how many cameras" figure. The load depends on your cameras, their codecs and bit rates, your graphics hardware and how many cameras are on screen ([why runs, not a camera count](technical/performance.md#in-short)). Plan from the runs below, then check your own machine with Diagnostics.

Without a license NeuroWatch runs up to 16 cameras; a license raises the limit to 32, 64, 96, 128 or 256 cameras (see [Licensing](licensing.md)). The 64-camera run of 5 December 2026 below used a build without the limit.

## Contents

- [Storage](#storage)
- [Measured machines](#measured-machines)
  - [64 cameras on Windows with an NVIDIA graphics card, 31 December 2026](#64-cameras-on-windows-with-an-nvidia-graphics-card-31-december-2026)
- [What runs out first](#what-runs-out-first)
- [Size your own recorder](#size-your-own-recorder)
- [Not measured yet](#not-measured-yet)

## Storage

NeuroWatch records video as the camera sent it, without converting it ([how recording works](technical/recording.md#segments)). So a camera fills the disk at the bit rate of the stream it records, its **Main stream**.

The arithmetic, in decimal units as drives are sold (1 GB = 1000 MB):

- GB an hour = Mbit/s × 3600 seconds ÷ 8 bits a byte ÷ 1000 MB a GB = Mbit/s × 0.45
- GB a day = GB an hour × 24 = Mbit/s × 10.8
- GB in 30 days = GB a day × 30 = Mbit/s × 324
- Written to disk, in MB/s = Mbit/s ÷ 8

One camera, recording all the time. The bit rates are examples; 2.2 Mbit/s is the rate of the cameras in the 64-camera run of 5 December 2026.

| Main stream | An hour | A day | 30 days | Written to disk |
|---|---|---|---|---|
| 1 Mbit/s | 0.45 GB | 10.8 GB | 324 GB | 0.125 MB/s |
| 2 Mbit/s | 0.9 GB | 21.6 GB | 648 GB | 0.25 MB/s |
| 2.2 Mbit/s | 0.99 GB | 23.8 GB | 713 GB | 0.275 MB/s |
| 4 Mbit/s | 1.8 GB | 43.2 GB | 1,296 GB | 0.5 MB/s |
| 8 Mbit/s | 3.6 GB | 86.4 GB | 2,592 GB | 1 MB/s |

### Example: 16 cameras for 30 days

16 cameras, the free download's limit, at 2 Mbit/s each, kept for 30 days:

- Together: 16 × 2 = 32 Mbit/s.
- An hour: 32 × 0.45 = 14.4 GB. A day: 14.4 × 24 = 345.6 GB. 30 days: 345.6 × 30 = 10,368 GB, about 10.4 TB.
- **Disk Cleanup** starts when the drive is 90% full (the default), and it counts the space the filesystem reserves as used. Linux ext4 drives reserve 5% by default, so recordings can fill about 85% of the drive (90% less 5%). A drive used only for recordings then needs 10,368 ÷ 0.85 = 12,198 GB, about 12.2 TB. On a drive with no reserved space it is 10,368 ÷ 0.9 = 11,520 GB, about 11.5 TB.
- Written to disk: 32 ÷ 8 = 4 MB/s.

### Check against the 64-camera run

The formula is close to what the [64-camera run of 5 December 2026](technical/performance.md#sixty-four) measured:

- Formula: 64 × 2.2 = 140.8 Mbit/s. An hour: 140.8 × 0.45 = 63.36 GB, about 63 GB. A day: 63.36 × 24 = 1,520.64 GB, about 1.5 TB. Written: 140.8 ÷ 8 = 17.6 MB/s.
- Measured: 18 to 19 MB/s written. At MB/s × 3.6 that is 64.8 to 68.4 GB an hour. The run gives it as about 66 GB an hour and 1.6 TB a day (66 × 24 = 1,584 GB).

The measured figure is about 4% above the formula (66 ÷ 63.36 = 1.04). The cameras' rate is given as about 2.2 Mbit/s, so plan from what your recorder really writes: run a pilot (see [Size your own recorder](#size-your-own-recorder)) and compare.

### Less than continuous

These figures are for recording all the time. The **Events only** mode (**Edit Camera → Recording**, for the whole camera or painted into its weekly schedule) still records all the time, then trims footage without events later. It keeps less footage, by an amount that depends on how much happens; that has not been measured. It saves space, not disk writes.

To cap one camera, set its **Space limit** in **Edit Camera → Recording**. To keep footage for longer, **Settings → Archive** moves older recordings to another folder, such as a NAS.

### Units in the app

The **Space limit** and the **Storage calculator** (**Settings → Recording**) count in steps of 1024 where this page uses 1000:

- A Space limit of 1 GB is 1024 × 1024 × 1024 = 1,073,741,824 bytes. To keep the 648 GB of 30 days at 2 Mbit/s, enter 604 (648,000,000,000 ÷ 1,073,741,824 = 603.497, rounded up).
- For the 16-camera example the calculator shows about 9.9 TB, not 10.4 TB: 16 × 2 × 0.125 × 86,400 × 30 = 10,368,000 MB, and 10,368,000 ÷ 1024 ÷ 1024 = 9.89. It does not add room for Disk Cleanup.

## Measured machines

Each column is one machine, copied from the [Performance and reliability](technical/performance.md) page. Processor figures are the recorder's own; one core means one processor core fully busy.

| | Raspberry Pi | Intel Core i7-8750H | 64 cameras |
|---|---|---|---|
| Machine | Raspberry Pi 3 Model B+: Cortex-A53, 4 cores, 1.4 GHz; 1 GB memory; 64 GB SD card; Debian 13 (Raspberry Pi OS), 64-bit, headless | Intel Core i7-8750H, 6 cores, 12 threads; 16 GB memory; 1 TB SATA hard disk; Windows 11 Home | Intel Core i7-8650U: 4 cores, 8 threads, 1.9 GHz base; Intel UHD Graphics 620 (integrated), decoding with VA-API; 16 GB memory; NVMe SSD; Ubuntu 26.04; two monitors |
| NeuroWatch | 0.2.2 for 21 hours; 0.2.3 for a night | 0.2.2 for 13 hours; 0.2.3 for a night | 0.2.3, built without the 16-camera limit |
| Cameras | 6 at 1920×1080: four H.265, two H.264 | 5 at 1920×1080: four H.265, one H.264 | 64, half H.264 and half H.265: main stream 1920×1080 at 15 fps and about 2.2 Mbit/s (recorded), sub stream 640×360 at 15 fps (shown on the wall) |
| Video received | 10 to 19 Mbit/s | 6 to 12 Mbit/s | about 2.2 Mbit/s for each camera's main stream |
| Recording | median 37% of one core (9% of the Pi); memory 36 to 70 MB | median 50% of one core (4% of the whole machine); memory 68 to 85 MB | about 1.4 to 1.5 cores; memory 0.20 GB; graphics chip 2% busy; 18 to 19 MB/s written |
| Live view | not measured (headless) | not measured | 41 on screen, up to 64: recorder 2.20 cores, desktop app 0.96 cores; graphics chip 83% busy; memory 1.96 GB and 1.57 GB; 19 MB/s written |
| Reliability | no restart or crash in 21 hours; overnight on 0.2.3, every camera that stayed online was recorded 100% of the time | no restart or crash in 13 hours; overnight on 0.2.3, every camera that stayed online was recorded 100% of the time | every camera on screen decoded at its full 15 fps, with no decoder drops |
| Details | [Continuous recording](technical/performance.md#continuous), [A night of recording](technical/performance.md#overnight) | [Continuous recording](technical/performance.md#continuous), [A night of recording](technical/performance.md#overnight) | [64 cameras on one machine](technical/performance.md#sixty-four) |

The live-view figures in this table are for those earlier runs, 3 to 5 December 2026. Live view on Windows was measured on 31 December 2026: see the next section.

### 64 cameras on Windows with an NVIDIA graphics card, 31 December 2026

On 31 December 2026, NeuroWatch recorded 64 cameras and decoded all 64 for live view on one 8×8 video wall at the same time, on Windows 11 with an Intel Core i7-8750H (6 cores, 12 threads), 16 GB RAM and an NVIDIA GTX 1060 6 GB. The cameras were simulated: 32 H.264 and 32 H.265. Each was recorded at 1920×1080, 15 fps and decoded and shown live at 640×360, 15 fps.

The same setup was run in three decoding modes. CPU figures here are shares of the whole machine, not of one core: 100% CPU means the whole machine.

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

Results apply to this machine and setup. The full benchmark is at [neurowatch.app/benchmarks/64-cameras](https://neurowatch.app/benchmarks/64-cameras/).

## What runs out first

In the order the 64-camera run of 5 December 2026 met them:

1. **Recording is light.** NeuroWatch stores video as the camera sent it, so recording a camera costs a parse and a disk write, not a decode. 64 cameras recording with nothing on screen used about 1.4 to 1.5 cores, 0.20 GB of recorder memory and 2% of the graphics chip.
2. **Live view is the cost that varies, and the graphics chip was the first limit.** Only the cameras on screen are decoded: the desktop app asks for them, the recorder decodes them and the app paints the pictures ([how live view is decoded](technical/hardware-decoding.md#view-leases)). Grids use smaller sub streams. With 41 to 64 sub streams on screen, the recorder went from about 1.4 to 1.5 cores to 2.20 cores and from 0.20 GB to 1.96 GB of memory, and the integrated graphics chip was 83% busy. A larger wall, sharper sub streams or 25 fps cameras need more. Without a graphics driver, video is decoded on the processor, and on a Raspberry Pi a dense wall can saturate it.
3. **Memory was second.** With the wall open, the recorder and the desktop app held about 3.5 GB together (1.96 + 1.57 = 3.53 GB). Plan for 16 GB at this scale.
4. **Disk space and write rate grow with the bit rate.** See [Storage](#storage). 64 cameras at about 2.2 Mbit/s wrote 18 to 19 MB/s. The drive's own write limit was not measured.
5. **Plugins that decode add work.** NeuroWatch Motion and NeuroWatch Detect reuse pictures the recorder already decodes, or decode the camera themselves when there are none. A stream set to **Decode on this recorder all the time** (**Edit Camera → Decoding**) uses the processor or graphics card even when nobody watches. Plugin load at scale has not been measured.

## Size your own recorder

1. Find each camera's main stream bit rate, in the camera's own settings or in **≡ → Diagnostics**, which shows each stream's codec and incoming video rate. Recorded sound adds its own rate, shown under **Details**.
2. Add up the bit rates and use the formulas in [Storage](#storage). For the default **Disk Cleanup** limit (**Settings → Recording**), divide by 0.85 on a Linux ext4 drive, or by 0.9 on a drive with no reserved space (see the [example](#example-16-cameras-for-30-days)). Or give each camera a **Space limit**. **Choose Drive…** on the same page picks the recording drive.
3. For video walls, set a light **Grid stream** in **Edit Camera → Camera** and keep the full one as **Main stream**. A tile's right-click **Stream** menu picks another stream for that tile. Grids go from 1×1 to 8×8 (**Settings → Video Wall → Default Grid**).
4. Install the graphics driver. The status bar shows whether video is decoded by the graphics card.
5. Run a pilot for a day on the real machine, with the real cameras and the walls and plugins you will use.
6. Open **≡ → Diagnostics**. The banner names the current bottleneck. Read **Backend CPU (one-core scale)**, **System CPU** and **System Memory**, graphics card usage where the driver reports it, and each camera's frame rate and dropped frames. Compare how much the recording folder grows in an hour with [Storage](#storage).
7. A recorder can also run without a screen, as the Raspberry Pi did: see [Running without a screen](../README.md#running-without-a-screen).

### Measure your own recordings

[`scripts/measure_bitrate.py`](../scripts/measure_bitrate.py) reports what a pilot actually recorded. It needs Python 3.12 or newer and `ffprobe` (part of FFmpeg), nothing else. Point it at the recording folder (by default `~/Videos/neurowatch`), one camera's folder or one day's folder:

```bash
python3 scripts/measure_bitrate.py ~/Videos/neurowatch
python3 scripts/measure_bitrate.py ~/Videos/neurowatch/front_door --index ~/.local/share/neurowatch/neurowatch.db
```

For each camera it shows the recorded time, the mean bit rate of the files (sound and container included: what the disk takes), the video bit rate and its 95th percentile over one-second windows, the GB a day of continuous recording takes (Mbit/s × 10.8, as in [Storage](#storage)), and the GB each calendar day actually took, with how much of the day was recorded.

- **`--index`** reads the recorder's index (`neurowatch.db`) and adds the share of recorded time inside motion events, from 5 seconds before to 15 seconds after each (`--pre-roll`, `--post-roll`, `--event-types`), and the GB a day recording only that footage would take at that share.
- **`--motion-only`** is for files that already hold only motion footage: their GB a day is counted over the calendar days they cover.
- **`--compare 2,4`** shows reference bit rates, their GB a day, and each camera's measured rate as a percentage of them.
- **`--format markdown|csv|json`**, `--output FILE` and `--per-file` choose the output; `--utc` counts days in UTC instead of local time, like the day folders; `--no-packets` is a faster estimate from each file's size and length.

It changes nothing: recordings are only read by `ffprobe`, and the index is opened read-only for one short query, so it can run while the recorder records. (SQLite may create the index's usual `-wal` and `-shm` files beside it if they are missing; the index's content is not changed.) Each file's length is measured from its own video, so files cut by other tools, such as FFmpeg's segment muxer, are placed in time correctly too; `--no-packets` relies on the length the container states. On Windows, the file `ffprobe` is reading at that moment cannot be deleted; if cleanup picks it, it is deleted on cleanup's next pass. Exit status: 0 when the report was written, 1 when nothing could be measured, 2 for a wrong command line, 3 when `ffprobe` is missing, 4 when the index cannot be read.

### How many days the recorder keeps

**Settings → Recording → Retention** shows what the recorder itself measured, a few minutes after it starts and again every half hour: the oldest footage, about how many days are kept, the GB recorded a day (the average of the last complete local days, up to a week), when the drive fills and how many days fit at that rate, overall and per camera. A day counts from midnight in the recorder's time zone; today, and a camera's first, partly recorded day, do not count. The space recordings may use is the Disk Cleanup limit less what other files take on the drive, summed over the recording drives a camera can use; a camera's **Space limit** caps it, an archive on another drive adds its days after **Move after**, and footage kept by bookmarks is set aside.

With **Keep at least** set (for all cameras or for one), a shortfall is shown with the measured reasons and is also a **Recording problem** event: one for all of them, at most once a day. The forecast only reads the index and the drives' free space; it never changes what cleanup deletes.

## Not measured yet

No camera count is given for any of these:

- Raspberry Pi 4 and Pi 5, and live view on any Raspberry Pi.
- AMD graphics.
- The plugins, NeuroWatch Motion and NeuroWatch Detect, at scale.
- 25 fps cameras, sharper sub streams or higher bit rates at the 64-camera scale.
- Playback, export and browser viewing while many cameras record.

Your own Diagnostics are the figure to trust. A measured run on another machine is welcome: [tell us](https://github.com/ttheekw/Neurowatch/issues).

---

Related: [Performance and reliability](technical/performance.md) · [System requirements](system-requirements.md) · [README](../README.md)
