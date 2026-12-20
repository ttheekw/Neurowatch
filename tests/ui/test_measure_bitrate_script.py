"""The recording bitrate report (``scripts/measure_bitrate.py``): its arithmetic,
where it places files in time, how it reads the index (read-only), its formats and
exit status. Most tests stand in for ffprobe; those that make real clips with
FFmpeg are skipped where it is not installed."""

from __future__ import annotations

import csv
import functools
import importlib.util
import io
import json
import os
import shutil
import sqlite3
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from typing import Any

import pytest

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location(
    "measure_bitrate", ROOT / "scripts" / "measure_bitrate.py"
)
assert _spec is not None and _spec.loader is not None
mb = importlib.util.module_from_spec(_spec)
# Its dataclasses look the module up while it loads.
sys.modules[_spec.name] = mb
_spec.loader.exec_module(mb)

DAY = "2026-12-14"
#: A run that started at 12:00:00.500 local time, half a second into a second.
RUN_MS = int(datetime(2026, 12, 14, 12, 0, 0).timestamp() * 1000) + 500
MIDNIGHT_MS = int(datetime(2026, 12, 14).timestamp() * 1000)

Packet = tuple[float, float | None, int]

V12_EVENTS = (
    "CREATE TABLE events (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, end_ts INTEGER, "
    "last_ts INTEGER, camera_id TEXT, event_type TEXT NOT NULL, "
    "source TEXT NOT NULL DEFAULT 'system', detail TEXT)"
)
V12_INSERT = "INSERT INTO events (ts, end_ts, last_ts, camera_id, event_type) VALUES (?,?,?,?,?)"
V2_EVENTS = (
    "CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, "
    "camera_id TEXT NOT NULL, event_type TEXT NOT NULL, thumbnail TEXT, "
    "metadata TEXT DEFAULT '{}')"
)
V2_INSERT = "INSERT INTO events (ts, camera_id, event_type) VALUES (?, ?, ?)"

#: Milliseconds: an event still going on (no end yet), a closed one, another
#: kind, another camera and one long after.
INDEX_ROWS = [
    (10_000, None, 12_000, "cam", "motion"),
    (20_000, 21_000, 21_000, "cam", "motion"),
    (20_000, 21_000, 21_000, "cam", "disk_low"),
    (20_000, 21_000, 21_000, "other", "motion"),
    (900_000, 901_000, 901_000, "cam", "motion"),
]


def frames(start: float, seconds: float, size: int = 1000, key: int = 5000) -> list[Packet]:
    """Packets at 10 fps from ``start``; every tenth (a keyframe a second) has ``key`` bytes."""
    count = round(seconds * 10)
    return [(start + i / 10, 0.1, key if i % 10 == 0 else size) for i in range(count)]


def probe(start: float, duration: float, codec: str = "h264") -> Any:
    return mb.Probe(codec, 1920, 1080, 10.0, start, duration, None)


@pytest.fixture
def media(monkeypatch: pytest.MonkeyPatch) -> dict[str, tuple[Any, list[Packet]]]:
    """Stands in for ffprobe: file name -> (probe, packets). Other files are unreadable."""
    known: dict[str, tuple[Any, list[Packet]]] = {}

    def probe_format(_ffprobe: str, path: Path) -> Any:
        if path.name not in known:
            raise ValueError("Invalid data found when processing input")
        return known[path.name][0]

    def read_packets(_ffprobe: str, path: Path) -> list[Packet]:
        return known[path.name][1]

    monkeypatch.setattr(mb, "check_ffprobe", lambda _ffprobe: None)
    monkeypatch.setattr(mb, "probe_format", probe_format)
    monkeypatch.setattr(mb, "read_packets", read_packets)
    return known


def add(
    known: dict[str, tuple[Any, list[Packet]]],
    path: Path,
    found: Any,
    packets: list[Packet],
    size: int | None = None,
) -> Path:
    """A file of ``size`` bytes (default: its video plus a quarter for sound and container)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    video = sum(amount for _, _, amount in packets)
    path.write_bytes(bytes(size if size is not None else video * 5 // 4))
    known[path.name] = (found, packets)
    return path


def run_of_three(
    known: dict[str, tuple[Any, list[Packet]]],
    root: Path,
    restarts: bool,
) -> None:
    """Three 2-second recorder files of one run of ``cam_a``."""
    for fragment in range(3):
        start = 0.0 if restarts else 2.0 * fragment
        name = f"cam_a_{RUN_MS}_0_{fragment:05d}.mkv"
        add(known, root / "cam_a" / DAY / name, probe(start, 2.0), frames(start, 2.0))


def report(capsys: pytest.CaptureFixture[str], *args: str) -> dict[str, Any]:
    assert mb.main([*args, "--format", "json"]) == 0
    data: dict[str, Any] = json.loads(capsys.readouterr().out)
    return data


def make_index(path: Path, rows: list[tuple[Any, ...]], old: bool = False) -> Path:
    connection = sqlite3.connect(path)
    connection.execute(V2_EVENTS if old else V12_EVENTS)
    connection.executemany(V2_INSERT if old else V12_INSERT, rows)
    connection.commit()
    connection.close()
    return path


# ---------------------------------------------------------------------------
# Arithmetic and names
# ---------------------------------------------------------------------------


def test_recorder_file_names_are_split_from_the_right():
    name = "front_door_1797300000500_3_00012.mkv"
    assert mb.parse_recorder_name(name) == ("front_door", 1797300000500, 3, 12)
    assert mb.parse_recorder_name("cam_1797300000500_0_0.MP4") == ("cam", 1797300000500, 0, 0)
    assert mb.parse_recorder_name("cam_1797300000500_0_1.ts") == ("cam", 1797300000500, 0, 1)
    others = [
        "cam_20261214.mkv",
        "garbage.mkv",
        "cam_0_0_0.mkv",
        "a_b_c_d.mkv",
        "_1_2_3.mkv",
        "cam_1797300000500_0_1.txt",
    ]
    for other in others:
        assert mb.parse_recorder_name(other) is None, other


def test_files_are_grouped_by_camera(tmp_path: Path):
    dated = Path("rec") / "front_door" / DAY / "renamed_1797300000500_0_0.mkv"
    assert mb.camera_of(dated) == "front_door"
    assert mb.camera_of(Path("dump") / "back_yard_1797300000500_0_1.mkv") == "back_yard"
    assert mb.camera_of(Path("clips") / "Front door 10-55.mp4") == "clips"
    assert mb.camera_of(dated, "gate") == "gate"
    names = [
        f"a/{DAY}/a_1797300000500_0_0.mkv",
        f"a/{DAY}/a_1797300000500_0_1.MKV",
        f"b/{DAY}/b_1797300000500_0_0.mkv",
        f"b/{DAY}/b_1797300000500_0_1.mkv.part",
        "b/notes.txt",
        "b/.neurowatch-storage",
    ]
    for name in names:
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_bytes(b"x")
    found, searched = mb.find_files([str(tmp_path)])
    assert [path.relative_to(tmp_path).as_posix() for path in found] == names[:3]
    assert searched == [str(tmp_path)]
    assert {mb.camera_of(path) for path in found} == {"a", "b"}
    # A file is used as given, and only once.
    one = str(tmp_path / names[0])
    assert mb.find_files([one, one]) == ([Path(one)], [])
    with pytest.raises(mb.UsageError):
        mb.find_files([str(tmp_path / "missing")])


def test_the_p95_is_the_nearest_rank():
    assert mb.percentile([float(value) for value in range(1, 21)]) == 19.0
    assert mb.percentile([float(value) for value in range(1, 101)]) == 95.0
    assert mb.percentile([3.0, 1.0, 2.0], 0.5) == 2.0
    assert mb.percentile([7.0]) == 7.0
    assert mb.percentile([]) is None


def test_event_windows_take_the_rolls_and_merge():
    events = [(10.0, 12.0), (14.0, 15.0), (40.0, 40.0)]
    assert mb.event_windows(events, 0, 0) == [(10.0, 12.0), (14.0, 15.0)]
    assert mb.event_windows(events, 5, 1) == [(5.0, 16.0), (35.0, 41.0)]
    # An end before the start counts as the start.
    assert mb.event_windows([(10.0, 9.0)], 1, 1) == [(9.0, 11.0)]
    # Files that overlap (a failover switch) count once.
    recorded = mb.merge_spans([(0.0, 6.0), (5.8, 12.0), (20.0, 30.0)])
    assert recorded == [(0.0, 12.0), (20.0, 30.0)]
    assert mb.total_length(recorded) == 22.0
    assert mb.overlap(recorded, [(5.0, 16.0)]) == 7.0
    assert mb.overlap(recorded, [(12.0, 20.0)]) == 0.0
    assert mb.merge_spans([(0.0, 1.0), (1.01, 2.0)], 0.05) == [(0.0, 2.0)]


def test_units_are_decimal_as_in_the_sizing_page():
    assert mb.gb_per_day(2.0) == 21.6
    assert mb.gb_per_day(2.2) == pytest.approx(23.76)
    # Half a gigabyte in 12 recorded hours is a gigabyte a day.
    assert mb.bytes_per_day_gb(0.5e9, 12 * 3600) == pytest.approx(1.0)
    assert mb.bytes_per_day_gb(1.0, 0) is None


# ---------------------------------------------------------------------------
# Placing files in time, and their figures
# ---------------------------------------------------------------------------


def _source(name: str, start: float, duration: float, mtime: float = 0.0) -> Any:
    return mb.Source(Path(name), "cam_a", 1000, mtime, probe(start, duration))


def test_files_are_placed_on_the_runs_timeline():
    run_start = RUN_MS / 1000
    expected = [run_start + 2.0 * k for k in range(3)]
    # Listed out of order: the fragment number orders a run.
    run = [_source(f"cam_a_{RUN_MS}_0_{k}.mkv", 2.0 * k, 2.0) for k in (2, 0, 1)]
    mb.place(run)
    assert [s.timing for s in run] == ["run"] * 3
    starts = sorted(s.offset + s.probe.start_time for s in run)
    assert starts == pytest.approx(expected)
    # Timestamps that start again in each file: laid end to end.
    copy = [_source(f"cam_a_{RUN_MS}_0_{k}.mkv", 0.0, 2.0) for k in range(3)]
    mb.place(copy)
    assert [s.timing for s in copy] == ["run", "chained", "chained"]
    assert [s.offset + s.probe.start_time for s in copy] == pytest.approx(expected)
    # Any other file ends at its modification time.
    other = _source("Front door.mp4", 1.0, 4.0, mtime=1000.0)
    mb.place([other])
    assert other.timing == "mtime"
    assert other.offset + 1.0 + 4.0 == 1000.0


def test_a_container_duration_that_is_an_end_time():
    """FFmpeg's segment muxer with continuing timestamps stores each file's end
    on the run's timeline as its Matroska duration; the recorder stores the
    file's length. Without packets, the run's files tell the two apart."""
    run_start = RUN_MS / 1000
    expected = [run_start + 2.0 * k for k in range(6)]
    end_times = [_source(f"cam_a_{RUN_MS}_0_{k}.mkv", 2.0 * k, 2.0 * k + 1.999) for k in range(6)]
    lengths = [_source(f"cam_a_{RUN_MS}_0_{k}.mkv", 2.0 * k, 2.0) for k in range(6)]
    for run in (end_times, lengths):
        mb.place(run)
        assert [s.timing for s in run] == ["run"] * 6
        assert [s.span[0] for s in run] == pytest.approx(expected)
        assert [s.length for s in run] == pytest.approx([2.0] * 6, abs=0.002)
    # A lone file of such a run: about as long as the run's files before it.
    lone = _source(f"cam_a_{RUN_MS}_0_4.mkv", 8.0, 9.999)
    mb.place([lone])
    assert lone.length == pytest.approx(1.999)
    kept = _source(f"cam_a_{RUN_MS}_0_4.mkv", 8.0, 2.5)
    mb.place([kept])
    assert kept.length == 2.5


#: One event 7 to 9 seconds into a 12-second run of ``cam_s``: with a second
#: before and 3 after, the run's last half.
SEGMENT_MOTION = [(RUN_MS + 7000, RUN_MS + 9000, RUN_MS + 9000, "cam_s", "motion")]
SEGMENT_ROLLS = ["--pre-roll", "1", "--post-roll", "3"]
SEGMENT_STARTS = [f"12:00:{2 * k:02d}" for k in range(6)]


def test_lengths_come_from_the_packets(tmp_path: Path, media, capsys):
    """Containers claiming 20 seconds for 2-second files misplace the run
    until the packets give the real lengths: the files are then placed again
    and their packets counted again at their new places."""
    for k in range(6):
        name = f"cam_s_{RUN_MS}_0_{k}.mkv"
        start = 2.0 * k
        add(media, tmp_path / "rec" / "cam_s" / DAY / name, probe(start, 20.0), frames(start, 2.0))
    index = make_index(tmp_path / "neurowatch.db", SEGMENT_MOTION)
    folder = str(tmp_path / "rec")
    data = report(capsys, folder, "--per-file", "--index", str(index), *SEGMENT_ROLLS)
    (camera,) = data["cameras"]
    assert camera["timing"] == ["run"]
    assert [f["timing"] for f in data["files"]] == ["run"] * 6
    assert [f["start"][11:19] for f in data["files"]] == SEGMENT_STARTS
    assert [f["duration_s"] for f in data["files"]] == pytest.approx([2.0] * 6)
    assert camera["recorded_s"] == pytest.approx(12.0)
    motion = camera["motion"]
    assert motion["method"] == "packets"
    assert motion["share"] == pytest.approx(0.5, abs=1e-3)
    # The last three files, 35,000 bytes each (one keyframe at the edge either way).
    assert motion["bytes"] == pytest.approx(105_000, abs=6_500)
    assert data["warnings"] == []


@pytest.mark.parametrize("restarts", [False, True])
def test_a_run_is_measured_in_wall_clock_windows(tmp_path: Path, media, capsys, restarts: bool):
    run_of_three(media, tmp_path, restarts)
    data = report(capsys, str(tmp_path), "--per-file")
    (camera,) = data["cameras"]
    assert camera["camera"] == "cam_a"
    assert camera["files"] == 3
    assert camera["timing"] == (["chained", "run"] if restarts else ["run"])
    assert camera["approximate"] is False
    assert camera["recorded_s"] == pytest.approx(6.0)
    # 28,000 video bytes and 35,000 file bytes every 2 seconds.
    assert camera["video_mbps"] == pytest.approx(0.112)
    assert camera["mean_mbps"] == pytest.approx(0.14)
    assert camera["gb_per_day"] == pytest.approx(0.14 * 10.8)
    # The run starts half a second into a second: of its 1-second windows,
    # the first and the last are only half recorded and are left out.
    assert camera["p95_windows"] == 5
    assert camera["video_p95_mbps"] == pytest.approx(0.112)
    assert camera["codecs"] == ["h264"]
    assert camera["resolutions"] == ["1920x1080"]
    assert camera["frame_rates"] == [10.0]
    (day,) = camera["days"]
    assert day["day"] == DAY
    assert day["bytes"] == 3 * 35_000
    assert day["recorded_s"] == pytest.approx(6.0)
    assert day["full"] is False
    assert camera["motion"] is None
    files = data["files"]
    timing = ["run", "chained", "chained"] if restarts else ["run", "run", "run"]
    assert [f["timing"] for f in files] == timing
    assert [f["video_bytes"] for f in files] == [28_000] * 3
    assert [f["duration_s"] for f in files] == pytest.approx([2.0] * 3)
    assert data["warnings"] == []


def test_bytes_are_counted_on_the_day_they_were_recorded(tmp_path: Path, media, capsys):
    before_midnight = MIDNIGHT_MS + 86_400_000 - 2000
    name = f"cam_n_{before_midnight}_0_00000.mkv"
    add(media, tmp_path / "cam_n" / DAY / name, probe(0.0, 4.0), frames(0.0, 4.0, key=1000))
    (camera,) = report(capsys, str(tmp_path))["cameras"]
    days = camera["days"]
    assert [d["day"] for d in days] == [DAY, "2026-12-15"]
    assert [d["bytes"] for d in days] == [25_000, 25_000]
    assert [d["recorded_s"] for d in days] == pytest.approx([2.0, 2.0])
    assert [d["full"] for d in days] == [False, False]


def test_a_whole_day_recorded_counts_as_full(tmp_path: Path, media, capsys):
    name = f"cam_d_{MIDNIGHT_MS}_0_00000.mkv"
    add(media, tmp_path / "cam_d" / DAY / name, probe(0.0, 86_400.0), [], size=21_600_000)
    (camera,) = report(capsys, str(tmp_path), "--no-packets")["cameras"]
    (day,) = camera["days"]
    assert day["day"] == DAY
    assert day["coverage"] == 1.0
    assert day["full"] is True
    assert day["bytes"] == 21_600_000
    assert camera["mean_mbps"] == pytest.approx(0.002)
    assert camera["video_mbps"] is None
    assert camera["video_p95_mbps"] is None


# ---------------------------------------------------------------------------
# The index and the motion share
# ---------------------------------------------------------------------------


def _still_then_busy(media, root: Path) -> Path:
    """6 seconds of ``cam_m``: 3 still (small pictures), then 3 busy."""
    packets = frames(0.0, 3.0, size=100, key=500) + frames(3.0, 3.0, size=5000, key=20_000)
    name = f"cam_m_{RUN_MS}_0_00000.mkv"
    return add(media, root / "cam_m" / DAY / name, probe(0.0, 6.0), packets)


MOTION_ROWS = [
    (RUN_MS + 3000, RUN_MS + 6000, RUN_MS + 6000, "cam_m", "motion"),
    (RUN_MS, RUN_MS + 3000, RUN_MS + 3000, "cam_m", "disk_low"),
    (RUN_MS, RUN_MS + 6000, RUN_MS + 6000, "other", "motion"),
]


def test_the_motion_share_and_its_bytes(tmp_path: Path, media, capsys):
    clip = _still_then_busy(media, tmp_path / "rec")
    index = make_index(tmp_path / "neurowatch.db", MOTION_ROWS)
    folder = str(tmp_path / "rec")
    rolls = ["--pre-roll", "0", "--post-roll", "0"]
    (camera,) = report(capsys, folder, "--index", str(index), *rolls)["cameras"]
    motion = camera["motion"]
    assert motion["source"] == "index"
    assert motion["events"] == 1
    assert motion["method"] == "packets"
    assert motion["share"] == pytest.approx(0.5)
    assert motion["seconds"] == pytest.approx(3.0)
    # The busy half holds nearly all the bytes.
    size = clip.stat().st_size
    assert 0.8 * size < motion["bytes"] <= size
    expected = motion["bytes"] / 6.0 * 86_400 / 1e9
    assert motion["gb_per_day"] == pytest.approx(expected, rel=1e-3)
    # A second before each event widens the share; after the recording ends, nothing.
    rolls = ["--pre-roll", "1", "--post-roll", "10"]
    (camera,) = report(capsys, folder, "--index", str(index), *rolls)["cameras"]
    assert camera["motion"]["share"] == pytest.approx(4 / 6, abs=1e-3)
    (camera,) = report(capsys, folder, "--index", str(index))["cameras"]
    assert camera["motion"]["share"] == pytest.approx(1.0)


def test_events_still_going_on_and_old_indexes(tmp_path: Path):
    index = make_index(tmp_path / "v12.db", INDEX_ROWS)
    events = mb.read_events(str(index), ["cam"], ["motion"], 0, 100)
    assert events == {"cam": [(10.0, 12.0), (20.0, 21.0)]}
    both = mb.read_events(str(index), ["cam", "other"], ["motion", "disk_low"], 0, 100)
    assert len(both["cam"]) == 3
    assert both["other"] == [(20.0, 21.0)]
    old = make_index(tmp_path / "v2.db", [(10_000, "cam", "motion")], old=True)
    assert mb.read_events(str(old), ["cam"], ["motion"], 0, 100) == {"cam": [(10.0, 10.0)]}


def test_reading_the_index_changes_nothing(tmp_path: Path):
    index = make_index(tmp_path / "neurowatch.db", INDEX_ROWS)
    before = (index.read_bytes(), index.stat().st_mtime_ns)
    mb.read_events(str(index), ["cam"], ["motion"], 0, 100)
    assert (index.read_bytes(), index.stat().st_mtime_ns) == before
    # No journal or other file left beside it.
    assert [path.name for path in tmp_path.iterdir()] == ["neurowatch.db"]


def test_the_index_is_read_while_the_recorder_writes(tmp_path: Path):
    index = make_index(tmp_path / "neurowatch.db", INDEX_ROWS)
    writer = sqlite3.connect(index, isolation_level=None)
    writer.execute("PRAGMA journal_mode=WAL")
    writer.execute("BEGIN IMMEDIATE")
    writer.execute(V12_INSERT, (30_000, 31_000, 31_000, "cam", "motion"))
    try:
        events = mb.read_events(str(index), ["cam"], ["motion"], 0, 100)
    finally:
        writer.execute("ROLLBACK")
        writer.close()
    assert events == {"cam": [(10.0, 12.0), (20.0, 21.0)]}


def test_a_wal_index_is_read_with_what_was_committed(tmp_path: Path):
    """Events committed to the WAL and not yet in the database file are read,
    and the database file is not changed. (SQLite may add its -wal and -shm
    files beside a WAL-mode index; here the writer already has them.)"""
    index = make_index(tmp_path / "neurowatch.db", INDEX_ROWS)
    writer = sqlite3.connect(index, isolation_level=None)
    try:
        writer.execute("PRAGMA journal_mode=WAL")
        writer.execute("PRAGMA wal_autocheckpoint=0")
        writer.execute(V12_INSERT, (30_000, 31_000, 31_000, "cam", "motion"))
        before = index.read_bytes()
        events = mb.read_events(str(index), ["cam"], ["motion"], 0, 100)
        assert index.read_bytes() == before
    finally:
        writer.close()
    assert events == {"cam": [(10.0, 12.0), (20.0, 21.0), (30.0, 31.0)]}


def test_the_scripts_connection_cannot_write(tmp_path: Path):
    index = make_index(tmp_path / "neurowatch.db", INDEX_ROWS)
    connection = mb.open_index(str(index))
    try:
        with pytest.raises(sqlite3.OperationalError):
            connection.execute(V12_INSERT, (1, 2, 2, "cam", "motion"))
    finally:
        connection.close()
    events = mb.read_events(str(index), ["cam"], ["motion"], 0, 10)
    assert events == {"cam": [(10.0, 12.0)]}


def test_a_file_that_is_no_index(tmp_path: Path):
    text = tmp_path / "notes.db"
    text.write_text("not a database\n" * 100)
    with pytest.raises(mb.IndexReadError):
        mb.read_events(str(text), ["cam"], ["motion"], 0, 100)
    empty = sqlite3.connect(tmp_path / "empty.db")
    empty.execute("CREATE TABLE other (x INTEGER)")
    empty.commit()
    empty.close()
    with pytest.raises(mb.IndexReadError):
        mb.read_events(str(tmp_path / "empty.db"), ["cam"], ["motion"], 0, 100)


def test_motion_only_clips_over_two_days(tmp_path: Path, media, capsys):
    noon = datetime(2026, 12, 14, 12).timestamp()
    for day, name in enumerate(("Front door 1.mp4", "Front door 2.mp4")):
        clip = add(media, tmp_path / "clips" / name, probe(0.0, 10.0), frames(0.0, 10.0))
        os.utime(clip, (noon + day * 86_400, noon + day * 86_400))
    (camera,) = report(capsys, str(tmp_path / "clips"), "--motion-only")["cameras"]
    assert camera["camera"] == "clips"
    assert camera["timing"] == ["mtime"]
    assert camera["approximate"] is True
    assert [d["day"] for d in camera["days"]] == [DAY, "2026-12-15"]
    motion = camera["motion"]
    assert motion["source"] == "clips"
    assert motion["bytes"] == camera["size_bytes"] == 2 * 175_000
    assert motion["gb_per_day"] == pytest.approx(175_000 / 1e9)
    assert camera["mean_mbps"] == pytest.approx(0.14)


def test_files_without_packets_are_split_by_time(tmp_path: Path, media, capsys):
    name = f"cam_m_{RUN_MS}_0_00000.mkv"
    add(media, tmp_path / "cam_m" / DAY / name, probe(0.0, 6.0), [], size=60_000)
    index = make_index(tmp_path / "neurowatch.db", MOTION_ROWS)
    args = ["--index", str(index), "--pre-roll", "0", "--post-roll", "0"]
    assert mb.main([str(tmp_path / "cam_m"), *args, "--format", "json"]) == 0
    captured = capsys.readouterr()
    assert "no video packets listed" in captured.err
    (camera,) = json.loads(captured.out)["cameras"]
    assert camera["recorded_s"] == pytest.approx(6.0)
    assert camera["mean_mbps"] == pytest.approx(0.08)
    assert camera["video_mbps"] is None
    assert camera["video_p95_mbps"] is None
    assert camera["motion"]["method"] == "proportional"
    assert camera["motion"]["share"] == pytest.approx(0.5)
    assert camera["motion"]["bytes"] == 30_000
    # The fast mode measures the same way, without the warning.
    (fast,) = report(capsys, str(tmp_path / "cam_m"), *args, "--no-packets")["cameras"]
    assert fast["motion"] == camera["motion"]


# ---------------------------------------------------------------------------
# Output and exit status
# ---------------------------------------------------------------------------


def test_the_report_in_each_format(tmp_path: Path, media, capsys):
    run_of_three(media, tmp_path, restarts=False)
    folder = str(tmp_path / "cam_a")

    assert mb.main([folder]) == 0
    table = capsys.readouterr().out
    assert table.startswith("Recordings\nCamera")
    assert "GB/day continuous" in table
    assert "Storage per calendar day (local time)" in table
    assert "Units: 1 GB = 1,000,000,000 bytes" in table

    assert mb.main([folder, "--format", "markdown"]) == 0
    markdown = capsys.readouterr().out
    assert "### Recordings" in markdown
    row = "| cam_a | 3 | 0:00:06 | h264 | 1920x1080 | 10 | 0.14 | 0.11 | 0.11 | 1.51 |"
    assert row in markdown

    assert mb.main([folder, "--format", "csv"]) == 0
    rows = list(csv.DictReader(io.StringIO(capsys.readouterr().out)))
    assert len(rows) == 1
    assert rows[0]["camera"] == "cam_a"
    assert rows[0]["files"] == "3"
    assert float(rows[0]["gb_per_day"]) == pytest.approx(1.512)
    assert mb.main([folder, "--format", "csv", "--per-file"]) == 0
    rows = list(csv.DictReader(io.StringIO(capsys.readouterr().out)))
    assert [row["level"] for row in rows] == ["camera", "file", "file", "file"]
    assert rows[1]["path"].endswith(f"cam_a_{RUN_MS}_0_00000.mkv")

    data = report(capsys, folder, "--compare", "2,4")
    assert data["format"] == "neurowatch-bitrate-report"
    assert data["version"] == 1
    assert data["files"] is None
    assert data["references"] == [
        {"mbps": 2.0, "gb_per_day": 21.6, "measured_percent": {"cam_a": 7.0}},
        {"mbps": 4.0, "gb_per_day": 43.2, "measured_percent": {"cam_a": 3.5}},
    ]
    assert mb.main([folder, "--compare", "2,4"]) == 0
    assert "Compared with reference bitrates" in capsys.readouterr().out

    output = tmp_path / "report.json"
    assert mb.main([folder, "--format", "json", "--output", str(output)]) == 0
    assert capsys.readouterr().out == ""
    assert json.loads(output.read_text())["cameras"][0]["camera"] == "cam_a"
    assert not output.with_name("report.json.part").exists()


def test_the_exit_status(tmp_path: Path, media, capsys):
    empty = tmp_path / "empty"
    empty.mkdir()
    assert mb.main([str(empty)]) == 1
    assert "No .mkv, .mp4 or .ts recordings were found" in capsys.readouterr().err

    broken = tmp_path / "rec" / "cam_b" / DAY / f"cam_b_{RUN_MS}_0_00000.mkv"
    broken.parent.mkdir(parents=True)
    broken.write_bytes(b"not a recording")
    assert mb.main([str(broken)]) == 1
    assert "not measured: Invalid data" in capsys.readouterr().err

    run_of_three(media, tmp_path / "rec", restarts=False)
    data = report(capsys, str(tmp_path / "rec"))
    assert [c["camera"] for c in data["cameras"]] == ["cam_a"]
    assert len(data["warnings"]) == 1
    assert "cam_b" in data["warnings"][0]

    folder = str(tmp_path / "rec" / "cam_a")
    text = tmp_path / "notes.txt"
    text.write_text("not a database\n")
    assert mb.main([folder, "--compare", "x"]) == 2
    assert mb.main([folder, "--compare", "0"]) == 2
    assert mb.main([folder, "--index", str(text), "--motion-only"]) == 2
    assert mb.main([str(tmp_path / "missing")]) == 2
    assert mb.main([folder, "--index", str(tmp_path / "missing.db")]) == 2
    assert mb.main([folder, "--window", "0"]) == 2
    assert mb.main([folder, "--index", str(text)]) == 4
    assert "cannot be" in capsys.readouterr().err


def test_a_missing_ffprobe(tmp_path: Path, capsys):
    clip = tmp_path / "cam" / f"cam_{RUN_MS}_0_0.mkv"
    clip.parent.mkdir()
    clip.write_bytes(b"x")
    assert mb.main([str(clip), "--ffprobe", str(tmp_path / "no-ffprobe")]) == 3
    assert "ffprobe could not be run" in capsys.readouterr().err


def test_the_command_line_help():
    script = ROOT / "scripts" / "measure_bitrate.py"
    done = subprocess.run(
        [sys.executable, str(script), "--help"],
        capture_output=True,
        text=True,
        check=False,
    )
    assert done.returncode == 0
    assert "--motion-only" in done.stdout
    # argparse wraps the text to the terminal's width.
    assert "Exit status: 0 report written" in " ".join(done.stdout.split())


# ---------------------------------------------------------------------------
# Real recordings, made with FFmpeg
# ---------------------------------------------------------------------------

FFMPEG = shutil.which("ffmpeg")
FFPROBE = shutil.which("ffprobe")
needs_ffmpeg = pytest.mark.skipif(
    not (FFMPEG and FFPROBE), reason="ffmpeg or ffprobe is not installed"
)
TESTSRC = "testsrc2=size=320x240:rate=10:duration={}"
STILL = "color=c=gray:size=320x240:rate=10:duration={}"


@functools.cache
def _encoders() -> list[str]:
    if not FFMPEG:
        return []
    done = subprocess.run(
        [FFMPEG, "-hide_banner", "-encoders"],
        capture_output=True,
        text=True,
        check=False,
    )
    return done.stdout.split()


def encoder(*names: str) -> str:
    """The first of ``names`` this FFmpeg can encode with; skips the test if none."""
    for name in names:
        if name in _encoders():
            return name
    pytest.skip(f"FFmpeg has none of {', '.join(names)}")


def ffmpeg(*args: str) -> None:
    command = [str(FFMPEG), "-hide_banner", "-loglevel", "error", "-y", *args]
    subprocess.run(command, check=True, capture_output=True)


def video_options(codec: str) -> list[str]:
    """A keyframe a second at 10 fps, no B-frames."""
    options = ["-c:v", codec, "-g", "10", "-bf", "0", "-pix_fmt", "yuv420p"]
    if codec == "mpeg4":
        options += ["-q:v", "4"]
    if codec == "libx265":
        options += ["-x265-params", "log-level=error"]
    return options


ANY_ENCODER = ("libx264", "libopenh264", "libx265", "mpeg4")


@needs_ffmpeg
@pytest.mark.parametrize("reset", ["0", "1"])
def test_segments_are_placed_on_the_runs_timeline(tmp_path: Path, capsys, reset: str):
    """Six FFmpeg segments of a 12-second run. With continuing timestamps
    (``-reset_timestamps 0``) FFmpeg stores each file's end on the run's
    timeline as its Matroska duration (2, 4, ... 12 s), unlike the recorder;
    the files must still sit 2 seconds apart, read with or without packets."""
    codec = encoder("libx265", *ANY_ENCODER)
    folder = tmp_path / "rec" / "cam_s" / DAY
    folder.mkdir(parents=True)
    ffmpeg(
        "-f",
        "lavfi",
        "-i",
        TESTSRC.format(12),
        *video_options(codec),
        "-f",
        "segment",
        "-segment_time",
        "2",
        "-reset_timestamps",
        reset,
        "-segment_format",
        "matroska",
        str(folder / f"cam_s_{RUN_MS}_0_%d.mkv"),
    )
    assert len(list(folder.glob("*.mkv"))) == 6
    index = make_index(tmp_path / "neurowatch.db", SEGMENT_MOTION)
    timing = ["run"] * 6 if reset == "0" else ["run"] + ["chained"] * 5
    for fast in ([], ["--no-packets"]):
        args = [str(tmp_path / "rec"), "--per-file", "--index", str(index), *SEGMENT_ROLLS]
        data = report(capsys, *args, *fast)
        (camera,) = data["cameras"]
        assert camera["timing"] == sorted(set(timing)), fast
        files = data["files"]
        assert [f["timing"] for f in files] == timing, fast
        # The run starts at 12:00:00.5: its files 0, 2, ... 10 seconds later.
        assert [f["start"][11:19] for f in files] == SEGMENT_STARTS, fast
        assert [f["duration_s"] for f in files] == pytest.approx([2.0] * 6, abs=0.15)
        assert camera["recorded_s"] == pytest.approx(12.0, abs=0.25)
        motion = camera["motion"]
        assert motion["events"] == 1
        assert motion["share"] == pytest.approx(0.5, abs=0.03), fast


@needs_ffmpeg
@pytest.mark.parametrize(
    ("encoders", "codec_name"),
    [(("libx264", "libopenh264"), "h264"), (("libx265",), "hevc")],
)
def test_the_figures_of_a_real_file(tmp_path: Path, capsys, encoders, codec_name: str):
    codec = encoder(*encoders)
    clip = tmp_path / "cam_f" / DAY / f"cam_f_{RUN_MS}_0_00000.mkv"
    clip.parent.mkdir(parents=True)
    ffmpeg("-f", "lavfi", "-i", TESTSRC.format(3), *video_options(codec), str(clip))
    data = report(capsys, str(clip), "--per-file")
    (found,) = data["files"]
    assert found["codec"] == codec_name
    assert found["resolution"] == "320x240"
    assert found["fps"] == 10.0
    assert found["timing"] == "run"
    assert found["duration_s"] == pytest.approx(3.0, abs=0.1)
    assert found["size_bytes"] == clip.stat().st_size
    assert 0 < found["video_bytes"] <= found["size_bytes"]
    expected = found["size_bytes"] * 8 / found["duration_s"] / 1e6
    assert found["mean_mbps"] == pytest.approx(expected, abs=0.001)
    (camera,) = data["cameras"]
    assert camera["camera"] == "cam_f"
    assert camera["codecs"] == [codec_name]
    assert camera["p95_windows"] >= 1


@needs_ffmpeg
def test_the_motion_share_of_a_real_clip(tmp_path: Path, capsys):
    codec = encoder(*ANY_ENCODER)
    clip = tmp_path / "rec" / "cam_m" / DAY / f"cam_m_{RUN_MS}_0_00000.mkv"
    clip.parent.mkdir(parents=True)
    ffmpeg(
        "-f",
        "lavfi",
        "-i",
        STILL.format(3),
        "-f",
        "lavfi",
        "-i",
        TESTSRC.format(3),
        "-filter_complex",
        "[0:v][1:v]concat=n=2:v=1:a=0[v]",
        "-map",
        "[v]",
        *video_options(codec),
        str(clip),
    )
    index = make_index(tmp_path / "neurowatch.db", MOTION_ROWS)
    rolls = ["--pre-roll", "0", "--post-roll", "0"]
    data = report(capsys, str(tmp_path / "rec"), "--index", str(index), *rolls)
    (camera,) = data["cameras"]
    assert camera["recorded_s"] == pytest.approx(6.0, abs=0.2)
    motion = camera["motion"]
    assert motion["events"] == 1
    assert motion["share"] == pytest.approx(0.5, abs=0.05)
    assert motion["bytes"] > 0.8 * camera["size_bytes"]


@needs_ffmpeg
def test_an_unreadable_file_beside_a_good_one(tmp_path: Path, capsys):
    folder = tmp_path / "cam_x" / DAY
    folder.mkdir(parents=True)
    (folder / f"cam_x_{RUN_MS}_0_00000.mkv").write_bytes(b"\x1a\x45\xdf\xa3" + bytes(64))
    assert mb.main([str(tmp_path)]) == 1
    assert "not measured" in capsys.readouterr().err
    codec = encoder(*ANY_ENCODER)
    good = folder / f"cam_x_{RUN_MS}_0_00001.mkv"
    ffmpeg("-f", "lavfi", "-i", TESTSRC.format(2), *video_options(codec), str(good))
    data = report(capsys, str(tmp_path))
    assert data["cameras"][0]["files"] == 1
    assert any("not measured" in warning for warning in data["warnings"])
