#!/usr/bin/env python3
"""Report the bitrate and storage per day of a camera's recordings.

    python3 measure_bitrate.py PATH [PATH ...] [--index neurowatch.db] [--format table]

Each PATH is a recording file or a folder, such as the recording folder, one
camera's folder or one day's folder (``<location>/<camera>/<YYYY-MM-DD>/``).
Folders are searched for ``.mkv``, ``.mp4`` and ``.ts`` files. Files are read
with ``ffprobe`` (part of FFmpeg), which must be installed; the script itself
needs only Python 3.12 or newer and its standard library.

For each camera it reports the recorded time, the mean bitrate (file bytes,
so sound and the container are included: what the disk takes), the video
bitrate and its 95th percentile over one-second windows, the storage a day of
continuous recording takes, and what each calendar day actually took. With
``--index`` (the recorder's ``neurowatch.db``) it also reports the share of
recorded time inside motion events, with a pre- and post-roll, and the storage
a day of motion-only recording would take at that share.

Units are decimal, as drives are sold: 1 GB = 1,000,000,000 bytes, and
GB a day = Mbit/s x 10.8 (``docs/sizing.md``).

Nothing is changed: recordings are only read by ffprobe, and the index is
opened read-only for one short query, so its content stays as it is. For an
index in WAL mode, SQLite itself may create the usual ``-wal`` and ``-shm``
files beside it when they are missing (the recorder has them while it runs);
a reader needs them to see what the recorder committed last. On Windows, a
file that ffprobe is reading cannot be deleted at that moment; if the
recorder's cleanup picks that file, it deletes it on a later pass.

A file's length is taken from its own packets (the first picture to the end
of the last), not from its container, whose duration is an end time in some
files (FFmpeg's segment muxer with continuing timestamps). ``--no-packets``
uses the container's duration, read as the run's files fit together (see
``container_length``).

Exit status: 0 when a report was written (files that could not be read are
listed as warnings); 1 when nothing could be measured; 2 for bad usage, a path
that does not exist or an output file that cannot be written; 3 when ffprobe
is missing or does not run; 4 when the index cannot be read or has no events
table.
"""

from __future__ import annotations

import argparse
import bisect
import csv
import io
import json
import math
import os
import re
import sqlite3
import statistics
import subprocess
import sys
import urllib.parse
from collections.abc import Callable, Iterable, Iterator, Sequence
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass, field
from datetime import UTC, date, datetime, time, timedelta
from itertools import pairwise
from pathlib import Path
from typing import Any

REPORT_FORMAT = "neurowatch-bitrate-report"
REPORT_VERSION = 1
EXTENSIONS = (".mkv", ".mp4", ".ts")
GB = 1_000_000_000
SECONDS_PER_DAY = 86_400
#: GB a day for 1 Mbit/s: 1e6 / 8 bytes a second x 86,400 s / 1e9.
GB_PER_DAY_PER_MBPS = 10.8
#: A calendar day at least this much recorded counts as a full day.
FULL_DAY = 0.95
#: A later file of a run continues the run's timeline when its first
#: timestamp is at least this share of the earlier files' total duration.
RUN_CONTINUES = 0.5
#: At most this many packet times per file are kept to find their spacing.
SPACING_SAMPLES = 4096
#: Files at most this far apart are continuous for the p95 windows (file
#: times are rounded to milliseconds).
JOIN_GAP = 0.05
#: Seconds a file's place may move once its packets give its length and
#: keep what was counted at its first place; a file moving further is read
#: again at its new place.
REREAD_SHIFT = 0.05
FORMAT_ENTRIES = "format=start_time,duration,bit_rate"
STREAM_ENTRIES = "stream=codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate,start_time"
PACKET_ENTRIES = "packet=pts_time,dts_time,duration_time,size"

EXIT_OK = 0
EXIT_NOTHING = 1
EXIT_USAGE = 2
EXIT_FFPROBE = 3
EXIT_INDEX = 4

_DATE_FOLDER = re.compile(r"^\d{4}-\d{2}-\d{2}$")
_NUMERIC_CELL = re.compile(r"[\d.,:%d ]+")


class UsageError(Exception):
    """Bad arguments (exit status 2)."""


class FfprobeError(Exception):
    """ffprobe is missing or does not run (exit status 3)."""


class IndexReadError(Exception):
    """The index cannot be read (exit status 4)."""


# ---------------------------------------------------------------------------
# Arithmetic
# ---------------------------------------------------------------------------


def gb_per_day(mbps: float) -> float:
    """GB (1e9 bytes) a day of continuous recording at ``mbps`` Mbit/s."""
    return round(mbps * GB_PER_DAY_PER_MBPS, 6)


def bytes_per_day_gb(total_bytes: float, seconds: float) -> float | None:
    """GB a day at the rate of ``total_bytes`` in ``seconds``."""
    if seconds <= 0:
        return None
    return total_bytes / seconds * SECONDS_PER_DAY / GB


def percentile(values: Sequence[float], share: float = 0.95) -> float | None:
    """Nearest-rank percentile: the smallest value that at least ``share``
    of the values are at or below."""
    if not values:
        return None
    ordered = sorted(values)
    # Rounded first, so 0.95 x 100 is rank 95 and never 96 by float error.
    rank = max(1, math.ceil(round(share * len(ordered), 9)))
    return ordered[rank - 1]


def merge_spans(
    spans: Iterable[tuple[float, float]],
    gap: float = 0.0,
) -> list[tuple[float, float]]:
    """Sorted, non-overlapping spans covering the same time as ``spans``;
    spans at most ``gap`` seconds apart are joined."""
    merged: list[tuple[float, float]] = []
    for start, end in sorted(span for span in spans if span[1] > span[0]):
        if merged and start <= merged[-1][1] + gap:
            if end > merged[-1][1]:
                merged[-1] = (merged[-1][0], end)
        else:
            merged.append((start, end))
    return merged


def total_length(spans: Iterable[tuple[float, float]]) -> float:
    return sum(end - start for start, end in spans)


def overlap(a: Sequence[tuple[float, float]], b: Sequence[tuple[float, float]]) -> float:
    """Seconds that both lists of merged spans cover."""
    covered = 0.0
    i = j = 0
    while i < len(a) and j < len(b):
        start = max(a[i][0], b[j][0])
        end = min(a[i][1], b[j][1])
        if end > start:
            covered += end - start
        if a[i][1] < b[j][1]:
            i += 1
        else:
            j += 1
    return covered


def event_windows(
    events: Iterable[tuple[float, float]],
    pre_roll: float,
    post_roll: float,
) -> list[tuple[float, float]]:
    """Each event ``(start, end)``, widened by the rolls, merged."""
    widened = [(start - pre_roll, max(end, start) + post_roll) for start, end in events]
    return merge_spans(widened)


def inside(spans: Sequence[tuple[float, float]], starts: Sequence[float], moment: float) -> bool:
    """Whether ``moment`` lies in one of the merged ``spans`` (``starts``: their starts)."""
    at = bisect.bisect_right(starts, moment) - 1
    return at >= 0 and moment < spans[at][1]


# ---------------------------------------------------------------------------
# Files and cameras
# ---------------------------------------------------------------------------


def parse_recorder_name(name: str) -> tuple[str, int, int, int] | None:
    """``(camera, run start ms, sequence, fragment)`` of a recorder file name,
    ``{camera}_{run start ms}_{sequence}_{fragment}.mkv``. It is split from the
    right, so camera ids may contain ``_``. None for any other name."""
    stem, extension = os.path.splitext(name)
    if extension.lower() not in EXTENSIONS:
        return None
    parts = stem.rsplit("_", 3)
    if len(parts) != 4 or not parts[0]:
        return None
    camera, run, sequence, fragment = parts
    if not (run.isdigit() and sequence.isdigit() and fragment.isdigit()):
        return None
    if int(run) <= 0:
        return None
    return camera, int(run), int(sequence), int(fragment)


def camera_of(path: Path, override: str | None = None) -> str:
    """The camera a file belongs to: ``override`` (``--camera``), else the
    folder above a ``YYYY-MM-DD`` day folder, else the camera in a recorder
    file name, else the file's folder."""
    if override:
        return override
    parent = path.parent
    if _DATE_FOLDER.match(parent.name) and parent.parent.name:
        return parent.parent.name
    parsed = parse_recorder_name(path.name)
    if parsed is not None:
        return parsed[0]
    return parent.name or "(unknown)"


def find_files(paths: Sequence[str]) -> tuple[list[Path], list[str]]:
    """The recording files given or found under ``paths``, and the folders searched."""
    found: list[Path] = []
    searched: list[str] = []
    for given in paths:
        path = Path(given)
        if not path.exists():
            raise UsageError(f"{given}: no such file or folder")
        if path.is_file():
            found.append(path)
            continue
        searched.append(str(path))
        for folder, folders, names in os.walk(path):
            folders.sort()
            for name in sorted(names):
                if name.lower().endswith(EXTENSIONS):
                    found.append(Path(folder) / name)
    unique: dict[str, Path] = {}
    for path in found:
        unique.setdefault(os.path.normcase(os.path.abspath(path)), path)
    return sorted(unique.values(), key=str), searched


class DayClock:
    """The calendar days (local, or UTC) of moments, the current day cached."""

    def __init__(self, utc: bool) -> None:
        self.utc = utc
        self._start = 0.0
        self._end = -1.0
        self._key = ""

    def bounds(self, day: date) -> tuple[float, float]:
        """Where ``day`` starts and ends, in seconds since 1970."""
        zone = UTC if self.utc else None
        start = datetime.combine(day, time(), tzinfo=zone)
        end = datetime.combine(day + timedelta(days=1), time(), tzinfo=zone)
        return start.timestamp(), end.timestamp()

    def day(self, moment: float) -> date:
        zone = UTC if self.utc else None
        return datetime.fromtimestamp(moment, tz=zone).date()

    def key(self, moment: float) -> str:
        """``YYYY-MM-DD`` of ``moment``."""
        if not self._start <= moment < self._end:
            day = self.day(moment)
            self._start, self._end = self.bounds(day)
            self._key = day.isoformat()
        return self._key

    def split(self, start: float, end: float) -> Iterator[tuple[str, float, float]]:
        """``(day, start, end)``: the pieces of ``start``..``end`` on each day."""
        moment = start
        while moment < end:
            day = self.day(moment)
            _, day_end = self.bounds(day)
            piece_end = min(end, day_end)
            if piece_end <= moment:
                break
            yield day.isoformat(), moment, piece_end
            moment = piece_end


# ---------------------------------------------------------------------------
# ffprobe
# ---------------------------------------------------------------------------


def check_ffprobe(ffprobe: str) -> None:
    """Raise FfprobeError unless ``ffprobe -version`` runs."""
    try:
        done = subprocess.run(
            [ffprobe, "-version"],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise FfprobeError(f"ffprobe could not be run ({ffprobe}): {error}") from error
    if done.returncode != 0:
        raise FfprobeError(f"ffprobe ({ffprobe}) failed with exit status {done.returncode}")


def _number(value: Any) -> float | None:
    try:
        number = float(value)
    except (TypeError, ValueError):
        return None
    return number if math.isfinite(number) else None


def _rate(value: Any) -> float | None:
    """``"30000/1001"`` (or a plain number) as a number; None for ``0/0``."""
    if not isinstance(value, str) or "/" not in value:
        return _number(value)
    top, _, bottom = value.partition("/")
    numerator = _number(top)
    denominator = _number(bottom)
    if not numerator or not denominator:
        return None
    return numerator / denominator


@dataclass
class Probe:
    """What ffprobe says about a file's format and first video stream."""

    codec: str
    width: int | None
    height: int | None
    fps: float | None
    start_time: float
    duration: float | None
    bit_rate: float | None


def probe_format(ffprobe: str, path: Path) -> Probe:
    """The file's codec, picture size, frame rate, start and duration.
    ValueError when it is not a video file ffprobe can read."""
    command = [
        ffprobe,
        "-v",
        "error",
        "-show_entries",
        f"{FORMAT_ENTRIES}:{STREAM_ENTRIES}",
        "-of",
        "json",
        str(path),
    ]
    done = subprocess.run(command, capture_output=True, text=True, timeout=300, check=False)
    if done.returncode != 0:
        reason = done.stderr.strip().splitlines()
        raise ValueError(reason[-1] if reason else f"ffprobe exit status {done.returncode}")
    try:
        data = json.loads(done.stdout or "{}")
    except ValueError as error:
        raise ValueError(f"ffprobe's output is not JSON: {error}") from error
    streams = [s for s in data.get("streams") or [] if s.get("codec_type") == "video"]
    if not streams:
        raise ValueError("no video stream")
    video = streams[0]
    form = data.get("format") or {}
    fps = _rate(video.get("avg_frame_rate")) or _rate(video.get("r_frame_rate"))
    start = _number(video.get("start_time"))
    if start is None:
        start = _number(form.get("start_time")) or 0.0
    width = video.get("width")
    height = video.get("height")
    return Probe(
        codec=str(video.get("codec_name") or "unknown"),
        width=width if isinstance(width, int) else None,
        height=height if isinstance(height, int) else None,
        fps=round(fps, 3) if fps else None,
        start_time=start,
        duration=_number(form.get("duration")),
        bit_rate=_number(form.get("bit_rate")),
    )


def _fields(line: str) -> dict[str, str]:
    """A line of ffprobe's compact output (``key=value|key=value``) as a dict."""
    pairs = (part.split("=", 1) for part in line.strip().split("|"))
    return {pair[0]: pair[1] for pair in pairs if len(pair) == 2}


def read_packets(ffprobe: str, path: Path) -> Iterator[tuple[float, float | None, int]]:
    """``(time, duration, size)`` of each video packet, read as ffprobe lists them."""
    command = [
        ffprobe,
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        PACKET_ENTRIES,
        "-of",
        "compact=p=0:nk=0",
        str(path),
    ]
    process = subprocess.Popen(
        command,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    with process:
        try:
            for line in process.stdout or ():
                fields = _fields(line)
                moment = _number(fields.get("pts_time"))
                if moment is None:
                    moment = _number(fields.get("dts_time"))
                size = _number(fields.get("size"))
                if moment is None or size is None:
                    continue
                yield moment, _number(fields.get("duration_time")), int(size)
        finally:
            if process.poll() is None:
                process.kill()


# ---------------------------------------------------------------------------
# Measuring
# ---------------------------------------------------------------------------


@dataclass
class Source:
    """One file, and where its timestamps sit in wall-clock time."""

    path: Path
    camera: str
    size: int
    mtime: float
    probe: Probe
    fragment: int = 0
    timing: str = "mtime"
    #: Wall-clock seconds = ``offset`` + the file's timestamp.
    offset: float = 0.0
    #: Where the file's pictures start on its own timeline, and how long
    #: they last: from its packets once read (``from_packets``), else
    #: ``place`` sets them from the container (see ``container_length``).
    first: float = 0.0
    length: float = 0.0
    from_packets: bool = False

    @property
    def span(self) -> tuple[float, float]:
        """Where the file's pictures lie in wall-clock time."""
        start = self.offset + self.first
        return start, start + self.length


@dataclass
class Measured:
    """The totals of one file's video packets."""

    packets: int = 0
    video_bytes: int = 0
    first: float | None = None
    end: float | None = None
    #: Window number -> video bytes, in wall-clock windows.
    windows: dict[int, int] = field(default_factory=dict)
    #: Calendar day -> video bytes.
    days: dict[str, int] = field(default_factory=dict)
    motion_video_bytes: int = 0


RunKey = tuple[str, int, int]


def _runs(sources: Iterable[Source]) -> tuple[dict[RunKey, list[Source]], list[Source]]:
    """The recorder's runs (``(camera, run start ms, sequence)`` -> its files
    in fragment order; sets each file's ``fragment``), and the other files."""
    runs: dict[RunKey, list[Source]] = {}
    others: list[Source] = []
    for source in sources:
        parsed = parse_recorder_name(source.path.name)
        if parsed is None:
            others.append(source)
            continue
        camera, run_ms, sequence, fragment = parsed
        source.fragment = fragment
        runs.setdefault((camera, run_ms, sequence), []).append(source)
    for members in runs.values():
        members.sort(key=lambda s: (s.fragment, str(s.path)))
    return runs, others


def container_length(members: Sequence[Source], at: int) -> float:
    """The length of the run's file ``members[at]`` by its container, for
    when its packets are not read.

    A container's duration is not always a length. Matroska files of the
    recorder (GStreamer) hold the file's length, but FFmpeg's segment muxer
    with continuing timestamps (``-reset_timestamps 0``) stores the file's
    end on the run's timeline. The two readings (the duration, or the
    duration less the start) differ only for a file starting after 0; the run tells
    them apart: the file should end where the next fragment starts, and a
    file with no next fragment should last about as long as the run's files
    before it did on average (its start over its fragment number). The
    reading that fits better is kept; without either clue the duration is
    taken as the length."""
    source = members[at]
    start = source.probe.start_time
    duration = max(0.0, source.probe.duration or 0.0)
    if start <= 0 or duration <= start:
        return duration
    after = members[at + 1] if at + 1 < len(members) else None
    if (
        after is not None
        and after.fragment == source.fragment + 1
        and after.probe.start_time > start
    ):
        as_length = abs(start + duration - after.probe.start_time)
        as_end = abs(duration - after.probe.start_time)
    elif source.fragment > 0:
        usual = start / source.fragment
        as_length = abs(duration - usual)
        as_end = abs(duration - start - usual)
    else:
        return duration
    return duration - start if as_end < as_length else duration


def place(sources: list[Source]) -> None:
    """Set each file's ``timing`` and ``offset``.

    The recorder's files of one run (the same run start and sequence) share
    the run's timeline, so a picture's time is the run's start plus its
    timestamp (``run``). Files whose timestamps start again in each file (a
    re-muxed copy) are laid end to end from the run's start (``chained``). Any
    other file is taken to end at its modification time (``mtime``,
    approximate).

    A later file of a run continues the run's timeline when it starts at
    least half way through the earlier files' total length. Lengths come
    from each file's packets once they are read (``from_packets``); until
    then from its container (``container_length``)."""
    runs, others = _runs(sources)
    for source in others:
        if not source.from_packets:
            source.first = source.probe.start_time
            source.length = max(0.0, source.probe.duration or 0.0)
        source.timing = "mtime"
        source.offset = source.mtime - (source.first + source.length)
    for (_, run_ms, _), members in runs.items():
        for at, source in enumerate(members):
            if not source.from_packets:
                source.first = source.probe.start_time
                source.length = container_length(members, at)
        run_start = run_ms / 1000.0
        before = 0.0  # the run's earlier files' total length
        last_end = 0.0  # where the previous file ended, on the run's timeline
        for at, source in enumerate(members):
            start = source.first
            if at == 0 or start >= RUN_CONTINUES * before:
                source.timing = "run"
                source.offset = run_start
                last_end = max(last_end, start + source.length)
            else:
                source.timing = "chained"
                source.offset = run_start + last_end - start
                last_end += source.length
            before += source.length


def time_range(sources: Iterable[Source]) -> tuple[float, float]:
    """The earliest start and latest end of the placed ``sources``."""
    spans = [source.span for source in sources]
    return min(start for start, _ in spans), max(end for _, end in spans)


PacketReader = Callable[[str, Path], Iterable[tuple[float, float | None, int]]]


def measure(
    ffprobe: str,
    source: Source,
    window: float,
    clock: DayClock,
    motion: list[tuple[float, float]] | None,
    packets: PacketReader | None = None,
) -> Measured:
    """Add up a file's video packets by wall-clock window, day and motion."""
    reader = packets or read_packets
    result = Measured()
    motion_starts = [start for start, _ in motion] if motion else []
    times: list[float] = []
    last_time: float | None = None
    last_duration: float | None = None
    for moment, duration, size in reader(ffprobe, source.path):
        result.packets += 1
        result.video_bytes += size
        if result.first is None or moment < result.first:
            result.first = moment
        if last_time is None or moment >= last_time:
            last_time = moment
            last_duration = duration
        if len(times) < SPACING_SAMPLES:
            times.append(moment)
        wall = source.offset + moment
        number = math.floor(wall / window)
        result.windows[number] = result.windows.get(number, 0) + size
        day = clock.key(wall)
        result.days[day] = result.days.get(day, 0) + size
        if motion and inside(motion, motion_starts, wall):
            result.motion_video_bytes += size
    if last_time is not None:
        step = last_duration if last_duration and last_duration > 0 else _spacing(times)
        result.end = last_time + step
    return result


def _spacing(times: list[float]) -> float:
    """The median time between pictures, for a last packet without a duration."""
    ordered = sorted(times)
    gaps = [b - a for a, b in pairwise(ordered) if b > a]
    return statistics.median(gaps) if gaps else 0.0


# ---------------------------------------------------------------------------
# The index
# ---------------------------------------------------------------------------


def open_index(index: str) -> sqlite3.Connection:
    """The index, opened read-only (``mode=ro``, ``query_only``).

    The database's content is never changed. In WAL mode SQLite creates the
    ``-wal`` and ``-shm`` files beside a database when they are missing and
    the folder is writable, even for a read-only connection, and leaves them
    for the recorder. ``immutable=1`` would avoid them but reads only the main
    file: it misses what is still in the WAL and is unsafe while the recorder
    writes, so it is not used."""
    uri = "file:" + urllib.parse.quote(os.path.abspath(index)) + "?mode=ro"
    try:
        connection = sqlite3.connect(uri, uri=True, timeout=5)
    except sqlite3.Error as error:
        raise IndexReadError(f"{index}: cannot be opened read-only: {error}") from error
    try:
        connection.execute("PRAGMA query_only = ON")
    except sqlite3.Error as error:
        connection.close()
        raise IndexReadError(f"{index}: cannot be read: {error}") from error
    return connection


def read_events(
    index: str,
    cameras: Sequence[str],
    kinds: Sequence[str],
    since: float,
    until: float,
) -> dict[str, list[tuple[float, float]]]:
    """``camera -> [(start, end)]`` in seconds: the chosen events touching
    ``since``..``until``. The index is opened read-only, read with one query
    and closed at once; its content is not changed (see ``open_index``). An
    event's end is ``end_ts``, else
    ``last_ts`` (an event still going on), else ``ts`` (older indexes)."""
    connection = open_index(index)
    try:
        columns = {row[1] for row in connection.execute("PRAGMA table_info(events)")}
        if not {"ts", "camera_id", "event_type"} <= columns:
            raise IndexReadError(f"{index}: has no events table (is it a NeuroWatch index?)")
        ends = [name for name in ("end_ts", "last_ts") if name in columns]
        # COALESCE takes two or more arguments; an index without either has only ``ts``.
        end = f"COALESCE({', '.join(ends)}, ts)" if ends else "ts"
        cameras_in = ", ".join("?" for _ in cameras)
        kinds_in = ", ".join("?" for _ in kinds)
        query = (
            f"SELECT camera_id, ts, {end} FROM events "
            f"WHERE camera_id IN ({cameras_in}) AND event_type IN ({kinds_in}) "
            f"AND ts <= ? AND {end} >= ? ORDER BY camera_id, ts"
        )
        bounds = [int(until * 1000) + 1, int(since * 1000) - 1]
        rows = connection.execute(query, [*cameras, *kinds, *bounds]).fetchall()
    except sqlite3.Error as error:
        raise IndexReadError(f"{index}: cannot be read: {error}") from error
    finally:
        connection.close()
    events: dict[str, list[tuple[float, float]]] = {}
    for camera, start_ms, end_ms in rows:
        if start_ms is None:
            continue
        stop = end_ms if end_ms is not None else start_ms
        events.setdefault(str(camera), []).append((start_ms / 1000.0, stop / 1000.0))
    return events


# ---------------------------------------------------------------------------
# Results
# ---------------------------------------------------------------------------


@dataclass
class FileResult:
    path: str
    camera: str
    codec: str
    resolution: str | None
    fps: float | None
    timing: str
    start: str | None
    end: str | None
    duration_s: float
    size_bytes: int
    video_bytes: int | None
    mean_mbps: float | None
    video_mbps: float | None
    packets: int


@dataclass
class DayResult:
    day: str
    bytes: int
    gb: float
    recorded_s: float
    coverage: float
    full: bool


@dataclass
class MotionResult:
    #: ``index`` (events from the index) or ``clips`` (``--motion-only``).
    source: str
    events: int | None
    share: float | None
    seconds: float
    bytes: int
    gb: float
    gb_per_day: float | None
    #: How motion bytes were counted: ``packets``, ``proportional``,
    #: ``mixed``, or ``clips`` (every byte).
    method: str


@dataclass
class CameraResult:
    camera: str
    files: int
    first: str | None
    last: str | None
    recorded_s: float
    size_bytes: int
    mean_mbps: float | None
    video_mbps: float | None
    video_p95_mbps: float | None
    p95_windows: int
    codecs: list[str]
    resolutions: list[str]
    frame_rates: list[float]
    timing: list[str]
    approximate: bool
    gb_per_day: float | None
    days: list[DayResult]
    motion: MotionResult | None


@dataclass
class Reference:
    mbps: float
    gb_per_day: float
    #: Camera -> its measured mean as a percentage of this reference.
    measured_percent: dict[str, float | None]


@dataclass
class Report:
    format: str
    version: int
    generated_at: str
    days_in: str
    window_s: float
    pre_roll_s: float | None
    post_roll_s: float | None
    event_types: list[str] | None
    cameras: list[CameraResult]
    references: list[Reference]
    files: list[FileResult] | None
    warnings: list[str]


def _iso(moment: float | None, utc: bool) -> str | None:
    if moment is None:
        return None
    if utc:
        return datetime.fromtimestamp(moment, tz=UTC).isoformat(timespec="seconds")
    return datetime.fromtimestamp(moment).astimezone().isoformat(timespec="seconds")


def _mbps(total_bytes: float, seconds: float) -> float | None:
    return total_bytes * 8 / seconds / 1e6 if seconds > 0 else None


def _round(value: float | None, digits: int = 3) -> float | None:
    return None if value is None else round(value, digits)


@dataclass
class _Read:
    source: Source
    measured: Measured | None

    @property
    def has_packets(self) -> bool:
        return self.measured is not None and self.measured.packets > 0

    @property
    def span(self) -> tuple[float, float]:
        """Where the file's pictures lie in wall-clock time."""
        return self.source.span

    @property
    def duration(self) -> float:
        start, end = self.span
        return max(0.0, end - start)

    @property
    def scale(self) -> float:
        """File bytes per video byte (sound and the container included)."""
        m = self.measured
        if m is None or not m.video_bytes:
            return 1.0
        return self.source.size / m.video_bytes


def _p95(reads: list[_Read], spans: list[tuple[float, float]], window: float) -> list[float]:
    """Mbit/s of each wall-clock window lying wholly inside recorded time."""
    windows: dict[int, int] = {}
    for read in reads:
        if read.measured is None:
            continue
        for number, amount in read.measured.windows.items():
            windows[number] = windows.get(number, 0) + amount
    starts = [start for start, _ in spans]
    rates: list[float] = []
    for number, amount in windows.items():
        begin = number * window
        finish = begin + window
        at = bisect.bisect_right(starts, begin) - 1
        if at >= 0 and spans[at][0] <= begin and finish <= spans[at][1]:
            rates.append(amount * 8 / window / 1e6)
    return rates


def _days(
    reads: list[_Read],
    spans: list[tuple[float, float]],
    clock: DayClock,
) -> list[DayResult]:
    """Bytes per calendar day (sound and container included) and how much of
    each day was recorded."""
    day_bytes: dict[str, float] = {}
    for read in reads:
        if read.measured is not None and read.has_packets:
            for day, amount in read.measured.days.items():
                day_bytes[day] = day_bytes.get(day, 0.0) + amount * read.scale
            continue
        start, end = read.span
        for day, piece_start, piece_end in clock.split(start, end):
            share = (piece_end - piece_start) / (end - start)
            day_bytes[day] = day_bytes.get(day, 0.0) + read.source.size * share
    days: list[DayResult] = []
    for day in sorted(day_bytes):
        begin, finish = clock.bounds(date.fromisoformat(day))
        covered = overlap(spans, [(begin, finish)])
        coverage = covered / (finish - begin)
        result = DayResult(
            day=day,
            bytes=round(day_bytes[day]),
            gb=round(day_bytes[day] / GB, 6),
            recorded_s=round(covered, 3),
            coverage=round(coverage, 4),
            full=coverage >= FULL_DAY,
        )
        days.append(result)
    return days


def _motion(
    reads: list[_Read],
    spans: list[tuple[float, float]],
    windows: list[tuple[float, float]],
    events: int | None,
) -> MotionResult:
    """The share of recorded time inside the motion windows, and its bytes."""
    recorded = total_length(spans)
    inside_s = overlap(spans, windows)
    motion_bytes = 0.0
    methods: set[str] = set()
    for read in reads:
        if read.measured is not None and read.has_packets:
            motion_bytes += read.measured.motion_video_bytes * read.scale
            methods.add("packets")
            continue
        start, end = read.span
        if end > start:
            covered = overlap([(start, end)], windows)
            motion_bytes += read.source.size * covered / (end - start)
        methods.add("proportional")
    method = methods.pop() if len(methods) == 1 else "mixed"
    return MotionResult(
        source="index",
        events=events,
        share=round(inside_s / recorded, 4) if recorded > 0 else None,
        seconds=round(inside_s, 3),
        bytes=round(motion_bytes),
        gb=round(motion_bytes / GB, 6),
        gb_per_day=_round(bytes_per_day_gb(motion_bytes, recorded), 6),
        method=method,
    )


def _clips(spans: list[tuple[float, float]], size: int, clock: DayClock) -> MotionResult:
    """Motion-only clips: every byte is motion footage, spread over the
    calendar days from the first clip to the last."""
    calendar = 0
    if spans:
        first = clock.day(spans[0][0])
        last = clock.day(spans[-1][1] - 1e-6)
        calendar = (last - first).days + 1
    recorded = total_length(spans)
    return MotionResult(
        source="clips",
        events=None,
        share=None,
        seconds=round(recorded, 3),
        bytes=size,
        gb=round(size / GB, 6),
        gb_per_day=round(size / GB / calendar, 6) if calendar else None,
        method="clips",
    )


def summarise_camera(
    camera: str,
    reads: list[_Read],
    window: float,
    clock: DayClock,
    motion_windows: list[tuple[float, float]] | None,
    event_count: int | None,
    motion_only: bool,
) -> CameraResult:
    """One camera's figures from its files."""
    spans = merge_spans(read.span for read in reads)
    recorded = total_length(spans)
    size = sum(read.source.size for read in reads)
    duration = sum(read.duration for read in reads)
    with_packets = [read for read in reads if read.has_packets]
    video_bytes = sum(read.measured.video_bytes for read in with_packets if read.measured)
    video_seconds = sum(read.duration for read in with_packets)
    rates = _p95(with_packets, merge_spans(spans, JOIN_GAP), window)
    motion: MotionResult | None = None
    if motion_only:
        motion = _clips(spans, size, clock)
    elif motion_windows is not None:
        motion = _motion(reads, spans, motion_windows, event_count)
    mean = _mbps(size, duration)
    probes = [read.source.probe for read in reads]
    resolutions = {f"{p.width}x{p.height}" for p in probes if p.width and p.height}
    timing = sorted({read.source.timing for read in reads})
    return CameraResult(
        camera=camera,
        files=len(reads),
        first=_iso(spans[0][0], clock.utc) if spans else None,
        last=_iso(spans[-1][1], clock.utc) if spans else None,
        recorded_s=round(recorded, 3),
        size_bytes=size,
        mean_mbps=_round(mean),
        video_mbps=_round(_mbps(video_bytes, video_seconds)),
        video_p95_mbps=_round(percentile(rates)),
        p95_windows=len(rates),
        codecs=sorted({p.codec for p in probes}),
        resolutions=sorted(resolutions),
        frame_rates=sorted({p.fps for p in probes if p.fps}),
        timing=timing,
        approximate="mtime" in timing,
        gb_per_day=gb_per_day(mean) if mean is not None else None,
        days=_days(reads, spans, clock),
        motion=motion,
    )


def file_result(read: _Read, utc: bool) -> FileResult:
    source = read.source
    probe = source.probe
    start, end = read.span
    duration = read.duration
    video_bytes = read.measured.video_bytes if read.measured and read.has_packets else None
    resolution = f"{probe.width}x{probe.height}" if probe.width and probe.height else None
    return FileResult(
        path=str(source.path),
        camera=source.camera,
        codec=probe.codec,
        resolution=resolution,
        fps=probe.fps,
        timing=source.timing,
        start=_iso(start, utc),
        end=_iso(end, utc),
        duration_s=round(duration, 3),
        size_bytes=source.size,
        video_bytes=video_bytes,
        mean_mbps=_round(_mbps(source.size, duration)),
        video_mbps=_round(_mbps(video_bytes, duration)) if video_bytes is not None else None,
        packets=read.measured.packets if read.measured else 0,
    )


# ---------------------------------------------------------------------------
# Output
# ---------------------------------------------------------------------------


def _show(value: float | None, digits: int = 2) -> str:
    return "-" if value is None else f"{value:.{digits}f}"


def _rate_text(value: float) -> str:
    return f"{value:.3f}".rstrip("0").rstrip(".")


def _hours(seconds: float) -> str:
    """``H:MM:SS``, with whole days in front (``2d 3:04:05``)."""
    whole = round(seconds)
    days, rest = divmod(whole, SECONDS_PER_DAY)
    hours, rest = divmod(rest, 3600)
    minutes, secs = divmod(rest, 60)
    clock = f"{hours:d}:{minutes:02d}:{secs:02d}"
    return f"{days}d {clock}" if days else clock


def _percent(value: float | None, digits: int = 1) -> str:
    return "-" if value is None else f"{value:.{digits}f}%"


Section = tuple[str, list[str], list[list[str]]]


def _camera_section(report: Report) -> Section:
    with_motion = any(c.motion is not None for c in report.cameras)
    headers = [
        "Camera",
        "Files",
        "Recorded",
        "Codec",
        "Resolution",
        "FPS",
        "Mean Mbit/s",
        "Video Mbit/s",
        "Video p95 Mbit/s",
        "GB/day continuous",
    ]
    if with_motion:
        headers += ["Motion share", "GB/day motion"]
    rows: list[list[str]] = []
    for c in report.cameras:
        name = c.camera + (" (approx. times)" if c.approximate else "")
        row = [
            name,
            str(c.files),
            _hours(c.recorded_s),
            ", ".join(c.codecs),
            ", ".join(c.resolutions) or "-",
            ", ".join(_rate_text(rate) for rate in c.frame_rates) or "-",
            _show(c.mean_mbps),
            _show(c.video_mbps),
            _show(c.video_p95_mbps),
            _show(c.gb_per_day),
        ]
        if with_motion:
            m = c.motion
            if m is None:
                row += ["-", "-"]
            elif m.source == "clips":
                row += ["clips", _show(m.gb_per_day)]
            else:
                share = None if m.share is None else m.share * 100
                row += [_percent(share), _show(m.gb_per_day)]
        rows.append(row)
    return "Recordings", headers, rows


def _day_section(report: Report) -> Section:
    rows: list[list[str]] = []
    for c in report.cameras:
        for d in c.days:
            coverage = "full" if d.full else _percent(d.coverage * 100)
            rows.append([c.camera, d.day, f"{d.gb:.3f}", _hours(d.recorded_s), coverage])
    headers = ["Camera", "Day", "GB", "Recorded", "Recorded share"]
    return f"Storage per calendar day ({report.days_in})", headers, rows


def _reference_section(report: Report) -> Section:
    headers = ["Reference Mbit/s", "GB/day"]
    headers += [f"{c.camera} measured" for c in report.cameras]
    rows: list[list[str]] = []
    for ref in report.references:
        row = [_show(ref.mbps), _show(ref.gb_per_day)]
        row += [_percent(ref.measured_percent.get(c.camera), 0) for c in report.cameras]
        rows.append(row)
    return "Compared with reference bitrates", headers, rows


def _file_section(files: list[FileResult]) -> Section:
    headers = [
        "File",
        "Camera",
        "Codec",
        "Resolution",
        "FPS",
        "Timing",
        "Start",
        "Duration s",
        "Bytes",
        "Mean Mbit/s",
        "Video Mbit/s",
    ]
    rows: list[list[str]] = []
    for f in files:
        row = [
            f.path,
            f.camera,
            f.codec,
            f.resolution or "-",
            _show(f.fps, 3),
            f.timing,
            f.start or "-",
            _show(f.duration_s, 3),
            str(f.size_bytes),
            _show(f.mean_mbps),
            _show(f.video_mbps),
        ]
        rows.append(row)
    return "Files", headers, rows


def sections(report: Report) -> list[Section]:
    """The report's tables: ``(title, headers, rows)``."""
    out = [_camera_section(report), _day_section(report)]
    if report.references:
        out.append(_reference_section(report))
    if report.files is not None:
        out.append(_file_section(report.files))
    return out


def notes(report: Report) -> list[str]:
    """What the figures mean, printed under the tables."""
    lines = [
        "Units: 1 GB = 1,000,000,000 bytes; GB/day continuous = mean Mbit/s x 10.8.",
        "Mean Mbit/s counts whole files (video, sound, container): what the disk takes.",
        f"Calendar days are in {report.days_in}; a day at least 95% recorded counts as full.",
    ]
    lines.append(
        f"Video p95: the 95th percentile of the video bitrate over {report.window_s:g}-second "
        "wall-clock windows lying wholly inside recorded time."
    )
    if any(c.approximate for c in report.cameras):
        lines.append(
            "Approx. times: files without recorder file names are placed by their modification "
            "time, so their days and motion share are approximate."
        )
    motions = [c.motion for c in report.cameras if c.motion is not None]
    if any(m.source == "index" for m in motions):
        kinds = ", ".join(report.event_types or [])
        lines.append(
            f"Motion share: recorded time within {kinds} events, from {report.pre_roll_s:g} s "
            f"before to {report.post_roll_s:g} s after each. GB/day motion assumes this share "
            "holds over a whole day."
        )
    if any(m.method in ("proportional", "mixed") for m in motions):
        lines.append("Motion bytes of files without packet times are split by time.")
    if any(m.source == "clips" for m in motions):
        lines.append(
            "Motion-only clips: GB/day motion is the clips' bytes over the calendar days from "
            "the first clip to the last."
        )
    if report.references:
        lines.append("Measured: each camera's mean Mbit/s as a percentage of the reference.")
    return lines


def _looks_numeric(cell: str) -> bool:
    return cell == "-" or (_NUMERIC_CELL.fullmatch(cell) is not None and cell[0].isdigit())


def render_table(report: Report) -> str:
    parts: list[str] = []
    for title, headers, rows in sections(report):
        widths = [len(header) for header in headers]
        for row in rows:
            widths = [max(width, len(cell)) for width, cell in zip(widths, row, strict=True)]
        heading = "  ".join(h.ljust(w) for h, w in zip(headers, widths, strict=True))
        parts.append(title)
        parts.append(heading.rstrip())
        parts.append("  ".join("-" * width for width in widths))
        for row in rows:
            cells = []
            for at, (cell, width) in enumerate(zip(row, widths, strict=True)):
                right = at > 0 and _looks_numeric(cell)
                cells.append(cell.rjust(width) if right else cell.ljust(width))
            parts.append("  ".join(cells).rstrip())
        parts.append("")
    parts.extend(notes(report))
    return "\n".join(parts) + "\n"


def render_markdown(report: Report) -> str:
    parts: list[str] = []
    for title, headers, rows in sections(report):
        parts.append(f"### {title}")
        parts.append("")
        parts.append("| " + " | ".join(headers) + " |")
        parts.append("|" + "|".join("---" for _ in headers) + "|")
        for row in rows:
            parts.append("| " + " | ".join(cell.replace("|", "\\|") for cell in row) + " |")
        parts.append("")
    parts.extend(f"- {line}" for line in notes(report))
    return "\n".join(parts) + "\n"


CSV_COLUMNS = [
    "camera",
    "path",
    "files",
    "first",
    "last",
    "recorded_s",
    "size_bytes",
    "codecs",
    "resolutions",
    "frame_rates",
    "timing",
    "mean_mbps",
    "video_mbps",
    "video_p95_mbps",
    "gb_per_day",
    "motion_share",
    "motion_gb_per_day",
]


def render_csv(report: Report) -> str:
    """One row per camera; with ``--per-file`` a ``level`` column and a row per file."""
    buffer = io.StringIO()
    columns = list(CSV_COLUMNS)
    if report.files is not None:
        columns.insert(0, "level")
    writer = csv.DictWriter(buffer, fieldnames=columns, lineterminator="\n")
    writer.writeheader()
    for c in report.cameras:
        row: dict[str, Any] = {
            "camera": c.camera,
            "files": c.files,
            "first": c.first,
            "last": c.last,
            "recorded_s": c.recorded_s,
            "size_bytes": c.size_bytes,
            "codecs": " ".join(c.codecs),
            "resolutions": " ".join(c.resolutions),
            "frame_rates": " ".join(f"{rate:g}" for rate in c.frame_rates),
            "timing": " ".join(c.timing),
            "mean_mbps": c.mean_mbps,
            "video_mbps": c.video_mbps,
            "video_p95_mbps": c.video_p95_mbps,
            "gb_per_day": c.gb_per_day,
            "motion_share": c.motion.share if c.motion else None,
            "motion_gb_per_day": c.motion.gb_per_day if c.motion else None,
        }
        if report.files is not None:
            row["level"] = "camera"
        writer.writerow(row)
    for f in report.files or []:
        row = {
            "level": "file",
            "camera": f.camera,
            "path": f.path,
            "files": 1,
            "first": f.start,
            "last": f.end,
            "recorded_s": f.duration_s,
            "size_bytes": f.size_bytes,
            "codecs": f.codec,
            "resolutions": f.resolution,
            "frame_rates": f"{f.fps:g}" if f.fps else None,
            "timing": f.timing,
            "mean_mbps": f.mean_mbps,
            "video_mbps": f.video_mbps,
        }
        writer.writerow(row)
    return buffer.getvalue()


def render_json(report: Report) -> str:
    return json.dumps(asdict(report), indent=2, ensure_ascii=False) + "\n"


RENDERERS: dict[str, Callable[[Report], str]] = {
    "table": render_table,
    "markdown": render_markdown,
    "csv": render_csv,
    "json": render_json,
}


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def parse_compare(text: str | None) -> list[float]:
    """``"2,4.5"`` as ``[2.0, 4.5]``; UsageError for anything else."""
    if not text:
        return []
    values: list[float] = []
    for part in text.split(","):
        value = _number(part.strip())
        if value is None or value <= 0:
            raise UsageError(f"--compare: {part.strip()!r} is not a bitrate in Mbit/s")
        values.append(value)
    return values


EPILOG = (
    "Units are decimal: 1 GB = 1e9 bytes, GB/day = Mbit/s x 10.8. Nothing is changed: "
    "recordings are only read and the index is opened read-only (for a WAL-mode index, "
    "SQLite may add its usual -wal and -shm files). On Windows a file being "
    "read cannot be deleted at that moment; the recorder's cleanup then deletes it on a "
    "later pass. Exit status: 0 report written, 1 nothing measured, 2 bad usage, "
    "3 ffprobe missing or not working, 4 index unreadable."
)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="measure_bitrate.py",
        description=(
            "Report the bitrate and storage per day of a camera's recordings (continuous, "
            "and the motion share) using ffprobe."
        ),
        epilog=EPILOG,
    )
    parser.add_argument("paths", nargs="+", metavar="PATH", help="recording files or folders")
    parser.add_argument(
        "--camera",
        help="treat every input as this camera (also its id in the index)",
    )
    parser.add_argument(
        "--index",
        help="the recorder's index (neurowatch.db), opened read-only",
    )
    parser.add_argument(
        "--event-types",
        default="motion",
        help="comma-separated event types that count as motion (default: motion)",
    )
    parser.add_argument(
        "--pre-roll",
        type=float,
        default=5.0,
        help="seconds kept before each event (default: 5)",
    )
    parser.add_argument(
        "--post-roll",
        type=float,
        default=15.0,
        help="seconds kept after each event (default: 15)",
    )
    parser.add_argument(
        "--motion-only",
        action="store_true",
        help="the inputs are already motion-only recordings (not with --index)",
    )
    parser.add_argument(
        "--window",
        type=float,
        default=1.0,
        help="the p95 window in seconds (default: 1)",
    )
    parser.add_argument(
        "--compare",
        metavar="MBPS[,MBPS...]",
        help="reference bitrates in Mbit/s to show beside the measured ones",
    )
    parser.add_argument(
        "--utc",
        action="store_true",
        help="calendar days in UTC (default: local time, like the day folders)",
    )
    parser.add_argument("--per-file", action="store_true", help="also list each file")
    parser.add_argument(
        "--no-packets",
        action="store_true",
        help="fast: only each file's duration and size (no p95; motion split by time)",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=min(4, os.cpu_count() or 1),
        help="ffprobe runs at once (default: up to 4)",
    )
    parser.add_argument(
        "--ffprobe",
        default=os.environ.get("FFPROBE") or "ffprobe",
        help="the ffprobe program (default: $FFPROBE, else ffprobe on the PATH)",
    )
    parser.add_argument(
        "--format",
        choices=["table", "markdown", "csv", "json"],
        default="table",
        help="the report's format (default: table)",
    )
    parser.add_argument("--output", help="write the report to this file instead of stdout")
    return parser


def _check_arguments(args: argparse.Namespace) -> None:
    if args.index and args.motion_only:
        raise UsageError("--index and --motion-only cannot be used together")
    if args.window <= 0:
        raise UsageError("--window must be above 0")
    if args.pre_roll < 0 or args.post_roll < 0:
        raise UsageError("--pre-roll and --post-roll cannot be negative")
    if args.jobs < 1:
        raise UsageError("--jobs must be at least 1")
    if args.index and not os.path.isfile(args.index):
        raise UsageError(f"{args.index}: no such file")


def run(args: argparse.Namespace, warn: Callable[[str], None]) -> Report | None:
    """Measure what ``args`` names; None when nothing could be measured."""
    _check_arguments(args)
    kinds = [kind.strip() for kind in args.event_types.split(",") if kind.strip()]
    if args.index and not kinds:
        raise UsageError("--event-types names no event type")
    references = parse_compare(args.compare)
    files, searched = find_files(args.paths)
    if not files:
        where = ", ".join(searched or args.paths)
        warn(f"No .mkv, .mp4 or .ts recordings were found in {where}.")
        return None
    check_ffprobe(args.ffprobe)

    def probe(path: Path) -> Source | str:
        try:
            stat = path.stat()
            found = probe_format(args.ffprobe, path)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            return f"{path}: not measured: {error}"
        return Source(
            path=path,
            camera=camera_of(path, args.camera),
            size=stat.st_size,
            mtime=stat.st_mtime,
            probe=found,
        )

    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        probed = list(pool.map(probe, files))
    sources: list[Source] = []
    for item in probed:
        if isinstance(item, str):
            warn(item)
        else:
            sources.append(item)
    if not sources:
        warn("No recording could be read.")
        return None
    place(sources)
    by_camera: dict[str, list[Source]] = {}
    for source in sources:
        by_camera.setdefault(source.camera, []).append(source)

    motion: dict[str, list[tuple[float, float]]] = {}
    event_counts: dict[str, int] = {}

    def load_events() -> None:
        """The motion windows around the files' current places."""
        first, last = time_range(sources)
        since = first - args.post_roll - 60
        until = last + args.pre_roll + 60
        events = read_events(args.index, sorted(by_camera), kinds, since, until)
        for camera in by_camera:
            found = events.get(camera, [])
            event_counts[camera] = len(found)
            motion[camera] = event_windows(found, args.pre_roll, args.post_roll)

    if args.index:
        load_events()

    def read(source: Source, quiet: bool = False) -> _Read:
        if args.no_packets:
            return _Read(source, None)
        windows = motion.get(source.camera)
        clock = DayClock(args.utc)
        try:
            measured = measure(args.ffprobe, source, args.window, clock, windows)
        except (OSError, subprocess.SubprocessError) as error:
            if not quiet:
                warn(f"{source.path}: packets not read ({error}); using its duration and size")
            return _Read(source, None)
        if not measured.packets and not quiet:
            warn(f"{source.path}: no video packets listed; using its duration and size")
        return _Read(source, measured)

    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        reads = list(pool.map(read, sources))

    # The packets give each file's real length (a container's duration can be
    # an end time instead): place the files again by it, and read again those
    # that moved, with the motion windows around their new places.
    if not args.no_packets:
        was = {id(s): (s.timing, s.offset) for s in sources}
        for done in reads:
            m = done.measured
            if m is not None and m.packets and m.first is not None and m.end is not None:
                done.source.first = m.first
                done.source.length = max(0.0, m.end - m.first)
                done.source.from_packets = True
        place(sources)
        moved: set[int] = set()
        for source in sources:
            timing, offset = was[id(source)]
            if source.timing == timing and abs(source.offset - offset) <= REREAD_SHIFT:
                source.offset = offset  # where its packets were counted
            else:
                moved.add(id(source))
        if moved:
            again_for: set[str] = set()
            if args.index:
                windows_were = dict(motion)
                load_events()
                again_for = {c for c in by_camera if motion.get(c) != windows_were.get(c)}
            redo = [
                done.source
                for done in reads
                if id(done.source) in moved or done.source.camera in again_for
            ]
            with ThreadPoolExecutor(max_workers=args.jobs) as pool:
                again = {id(r.source): r for r in pool.map(lambda s: read(s, True), redo)}
            reads = [again.get(id(done.source), done) for done in reads]

    for camera in by_camera:
        if args.index and not event_counts.get(camera):
            warn(f"{camera}: the index has no {', '.join(kinds)} events in this time")

    clock = DayClock(args.utc)
    cameras: list[CameraResult] = []
    for camera in sorted(by_camera):
        mine = [r for r in reads if r.source.camera == camera]
        mine = [r for r in mine if r.duration > 0] or mine
        windows = motion.get(camera) if args.index else None
        result = summarise_camera(
            camera,
            mine,
            args.window,
            clock,
            windows,
            event_counts.get(camera),
            args.motion_only,
        )
        cameras.append(result)
    if all(c.recorded_s <= 0 for c in cameras):
        warn("No recorded time could be measured.")
        return None

    refs: list[Reference] = []
    for mbps in references:
        percent: dict[str, float | None] = {}
        for c in cameras:
            share = None if c.mean_mbps is None else c.mean_mbps / mbps * 100
            percent[c.camera] = _round(share, 1)
        refs.append(Reference(mbps, gb_per_day(mbps), percent))
    reads.sort(key=lambda r: (r.source.camera, r.span[0], str(r.source.path)))
    return Report(
        format=REPORT_FORMAT,
        version=REPORT_VERSION,
        generated_at=_iso(datetime.now().timestamp(), args.utc) or "",
        days_in="UTC" if args.utc else "local time",
        window_s=args.window,
        pre_roll_s=args.pre_roll if args.index else None,
        post_roll_s=args.post_roll if args.index else None,
        event_types=kinds if args.index else None,
        cameras=cameras,
        references=refs,
        files=[file_result(r, args.utc) for r in reads] if args.per_file else None,
        warnings=[],
    )


def write_output(text: str, output: str | None) -> None:
    """``text`` to stdout, or to ``output`` through a ``.part`` file."""
    if not output:
        sys.stdout.write(text)
        return
    part = output + ".part"
    try:
        with open(part, "w", encoding="utf-8", newline="") as stream:
            stream.write(text)
        os.replace(part, output)
    except OSError:
        if os.path.exists(part):
            os.remove(part)
        raise


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    warnings: list[str] = []

    def warn(message: str) -> None:
        warnings.append(message)
        print(f"warning: {message}", file=sys.stderr)

    try:
        report = run(args, warn)
    except UsageError as error:
        print(f"error: {error}", file=sys.stderr)
        return EXIT_USAGE
    except FfprobeError as error:
        print(f"error: {error}", file=sys.stderr)
        return EXIT_FFPROBE
    except IndexReadError as error:
        print(f"error: {error}", file=sys.stderr)
        return EXIT_INDEX
    if report is None:
        return EXIT_NOTHING
    report.warnings = warnings
    try:
        write_output(RENDERERS[args.format](report), args.output)
    except OSError as error:
        print(f"error: {args.output}: {error}", file=sys.stderr)
        return EXIT_USAGE
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
