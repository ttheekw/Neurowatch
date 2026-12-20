"""Cloud Backup's status bar symbol and tray problems, from system.status."""

from __future__ import annotations

from neurowatch.models.backup_status import (
    GREEN,
    GREY,
    RED,
    backup_extra_lines,
    backup_notice,
    backup_problems,
    backup_summary,
)
from neurowatch.tray import read_status


def _system(
    state: str, failing: list[dict[str, str]] | None = None, cameras: int = 2
) -> dict[str, object]:
    return {
        "status": "running",
        "cameras": cameras,
        "backup": {"state": state, "cameras": cameras, "failing": failing or []},
    }


def test_the_symbol_is_green_while_backing_up_red_when_failing_and_hidden_without_a_plan() -> None:
    ok = backup_notice(backup_summary(_system("ok")))
    assert (ok.text, ok.color) == ("Backup", GREEN)
    assert ok.tooltip == "Cloud Backup: backing up 2 cameras to the cloud."
    failing = backup_notice(
        backup_summary(
            _system(
                "failing",
                [{"id": "c1", "name": "Gate", "why": "Not connected to the backup server."}],
            )
        )
    )
    assert (failing.text, failing.color) == ("Backup failing", RED)
    assert "Gate: Not connected to the backup server." in failing.tooltip
    two = backup_notice(
        backup_summary(
            _system(
                "failing",
                [
                    {"id": "c1", "name": "Gate", "why": "x"},
                    {"id": "c2", "name": "Yard", "why": "y"},
                ],
            )
        )
    )
    assert two.text == "Backup failing (2)"
    assert backup_notice(backup_summary(_system("starting"))).color == GREY
    assert backup_notice(backup_summary(_system("off"))).text == ""
    # An older recorder reports no backup: no symbol, never an error.
    for system in ({"status": "running"}, None, {"backup": "x"}, {"backup": {"state": "odd"}}):
        assert backup_notice(backup_summary(system)).text == ""


def test_the_indicator_follows_each_poll(qtbot) -> None:  # type: ignore[no-untyped-def]
    from neurowatch.widgets.backup_notice import BackupIndicator

    indicator = BackupIndicator()
    qtbot.addWidget(indicator)
    assert indicator.text() == "", "no symbol before the first poll"
    indicator.show()
    indicator.set_status(_system("ok"))
    assert (
        indicator.isVisible() and indicator.text() == "Backup" and GREEN in indicator.styleSheet()
    )
    assert indicator.mark() == "cloud"
    indicator.set_status(_system("failing", [{"id": "c1", "name": "Gate", "why": "x"}]))
    assert indicator.text() == "Backup failing" and RED in indicator.styleSheet()
    assert indicator.accessibleDescription().startswith("Cloud Backup is not backing up Gate")
    indicator.set_status(None)
    assert not indicator.isVisible()
    indicator.grab()  # the cloud mark paints


def test_the_tray_names_each_camera_whose_backup_fails() -> None:
    summary = backup_summary(
        _system("failing", [{"id": "c1", "name": "Gate", "why": "Not connected."}])
    )
    assert backup_problems(summary) == [
        ("Cloud Backup failing: Gate", "Cloud Backup failing on Gate: Not connected.")
    ]

    def request(method: str, **_: object) -> object:
        return {
            "system.status": _system(
                "failing", [{"id": "c1", "name": "Gate", "why": "Not connected."}]
            ),
            "camera.status_all": {"c1": "streaming", "c2": "streaming"},
            "recording.status_all": {},
            "stats.get_performance": {},
        }.get(method)

    status = read_status(request, endpoint="unix:/nonexistent")
    assert "Cloud Backup failing: Gate" in [problem.label for problem in status.problems]


def test_a_wall_tile_shows_its_cameras_backup_symbol_beside_the_name(qtbot) -> None:  # type: ignore[no-untyped-def]
    import numpy as np

    from neurowatch.models.backup_status import backup_tile_marks
    from neurowatch.models.camera import CameraConfig
    from neurowatch.widgets.video_wall import VideoWallWidget

    system = {
        "backup": {
            "state": "failing",
            "cameras": 2,
            "failing": [],
            "states": {
                "c1": {"state": "ok", "why": None},
                "c2": {"state": "failing", "why": "Not connected to the backup server."},
            },
        }
    }
    marks = backup_tile_marks(system)
    assert marks == {
        "c1": ("ok", "Cloud Backup: backing up to the cloud"),
        "c2": ("failing", "Cloud Backup failing: Not connected to the backup server."),
    }
    assert backup_tile_marks({"backup": {"state": "ok"}}) == {}, (
        "an older recorder: no tile symbols"
    )

    wall = VideoWallWidget()
    qtbot.addWidget(wall)
    wall.resize(640, 360)
    wall.set_grid(1, 2)
    wall.set_cameras(
        [
            CameraConfig(id="c1", name="Door", url="rtsp://x/1"),
            CameraConfig(id="c2", name="Gate", url="rtsp://x/2"),
        ]
    )
    wall.show()
    wall.set_backup(marks)
    door, gate = wall._cells[0], wall._cells[1]
    assert (door.backup, gate.backup) == ("ok", "failing")
    assert "Cloud Backup failing: Not connected" in gate.toolTip()
    frame = np.full((180, 320, 3), 40, dtype=np.uint8).tobytes()
    for cell, colour in ((door, "green"), (gate, "red")):
        cell.update_frame(frame, 320, 180, "rgb")
        image = cell.grab().toImage()
        box = cell.backup_marker_rect()
        assert not box.isNull()
        pixel = image.pixelColor(box.left() + 2, box.center().y())
        assert (
            (pixel.green() > pixel.red()) if colour == "green" else (pixel.red() > pixel.green())
        ), colour
    # Beside a plugin's marker, it comes after it.
    door.set_analytics("Analysed by Motion detection", True)
    door.grab()
    assert door.backup_marker_rect().left() > door.analytics_marker_rect().right()
    wall.set_backup({})
    assert door.backup is None and door.backup_marker_rect().isNull()


def _clipped(event_clips: int, cameras: int = 2, **extra: object) -> dict[str, object]:
    system = _system("ok", cameras=cameras)
    backup = system["backup"]
    assert isinstance(backup, dict)
    backup["event_clips"] = event_clips
    backup.update(extra)
    return system


def test_event_clips_are_said_in_the_symbol_and_its_tooltip() -> None:
    every = backup_notice(backup_summary(_clipped(2)))
    assert (every.text, every.color) == ("Backup: event clips", GREEN)
    assert every.tooltip == (
        "Cloud Backup: backing up 2 cameras to the cloud.\n"
        "Event clips on every camera: only footage around motion and detections is backed up."
    )
    some = backup_notice(backup_summary(_clipped(1, cameras=3)))
    assert some.text == "Backup", "some cameras still back up everything"
    assert some.tooltip.endswith(
        "\nEvent clips on 1 of 3 cameras: only footage around motion and detections is backed up."
    )
    # Failing stays failing; the mode is a line under the reasons.
    failing_system = _clipped(2)
    failing_backup = failing_system["backup"]
    assert isinstance(failing_backup, dict)
    failing_backup["state"] = "failing"
    failing_backup["failing"] = [{"id": "c1", "name": "Gate", "why": "x"}]
    failing = backup_notice(backup_summary(failing_system))
    assert (failing.text, failing.color) == ("Backup failing", RED)
    assert failing.tooltip.splitlines()[-1].startswith("Event clips on every camera")
    # No plan: no symbol, whatever else is said.
    off = _clipped(2)
    off_backup = off["backup"]
    assert isinstance(off_backup, dict)
    off_backup["state"] = "off"
    assert backup_notice(backup_summary(off)).text == ""


def test_a_trip_gets_a_line_with_its_name_and_end() -> None:
    import time

    now_ms = int(time.mktime((2026, 12, 20, 12, 0, 0, 0, 0, -1)) * 1000)
    later_today = int(time.mktime((2026, 12, 20, 18, 0, 0, 0, 0, -1)) * 1000)
    in_three_days = int(time.mktime((2026, 12, 23, 9, 30, 0, 0, 0, -1)) * 1000)
    in_a_month = int(time.mktime((2027, 1, 20, 9, 30, 0, 0, 0, -1)) * 1000)

    named = backup_summary(_clipped(0, trip={"name": " Holiday ", "ends_at_ms": later_today}))
    notice = backup_notice(named, now_ms)
    assert notice.text == "Backup", "continuous backup: the symbol's words stay"
    assert notice.tooltip == (
        "Cloud Backup: backing up 2 cameras to the cloud.\nTrip: Holiday, until 18:00."
    )
    assert backup_extra_lines(
        backup_summary(_clipped(0, trip={"name": "Holiday", "ends_at_ms": in_three_days})),
        now_ms,
    ) == [
        f"Trip: Holiday, until {time.strftime('%a', time.localtime(in_three_days / 1000))} 09:30."
    ]
    assert backup_extra_lines(
        backup_summary(_clipped(0, trip={"name": None, "ends_at_ms": in_a_month})), now_ms
    ) == ["Trip, until 2027-01-20 09:30."]
    assert backup_extra_lines(backup_summary(_clipped(0, trip={"name": "Away"})), now_ms) == [
        "Trip: Away."
    ]
    # Event clips and a trip: both lines, mode first.
    both = backup_extra_lines(
        backup_summary(_clipped(2, trip={"name": "Away", "ends_at_ms": None})), now_ms
    )
    assert [line.split(" ")[0] for line in both] == ["Event", "Trip:"]
    # Nothing usable: no line.
    for trip in (None, "x", {}, {"name": "  "}, {"ends_at_ms": "soon"}, {"ends_at_ms": True}):
        assert backup_summary(_clipped(0, trip=trip)).trip is None


def test_an_older_recorder_or_continuous_backup_shows_exactly_what_it_did() -> None:
    plain = backup_notice(backup_summary(_system("ok")))
    for extra in ({}, {"event_clips": 0}, {"event_clips": "2"}, {"event_clips": True}):
        system = _system("ok")
        backup = system["backup"]
        assert isinstance(backup, dict)
        backup.update(extra)
        summary = backup_summary(system)
        assert (summary.event_clips, summary.trip) == (0, None)
        assert backup_notice(summary) == plain
    assert plain == backup_notice(backup_summary(_system("ok")), 0)


def test_the_indicator_shows_event_clips(qtbot) -> None:  # type: ignore[no-untyped-def]
    from neurowatch.widgets.backup_notice import BackupIndicator

    indicator = BackupIndicator()
    qtbot.addWidget(indicator)
    indicator.show()
    indicator.set_status(_clipped(2, trip={"name": "Away"}))
    assert indicator.text() == "Backup: event clips"
    assert indicator.toolTip().endswith("\nTrip: Away.")
    indicator.set_status(_system("ok"))
    assert indicator.text() == "Backup"
    assert "Event clips" not in indicator.toolTip()
