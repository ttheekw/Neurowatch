"""The selected event's clip player: what it asks the recorder, where it
starts and stops, what it says, and the one-click download."""

from __future__ import annotations

from typing import Any

import pytest
from PySide6.QtCore import QObject, Signal

from neurowatch.models.camera import CameraConfig
from neurowatch.models.events import Event

T0 = 1_800_000_000_000


class _Frames(QObject):
    identified_frame_ready = Signal(str, bytes, int, int, str, object, object, object)

    def __init__(self, key: str) -> None:
        super().__init__()
        self.key = key
        self.running = False

    def start(self) -> None:
        self.running = True

    def stop(self) -> None:
        self.running = False

    def picture(self, at_ms: int) -> None:
        self.identified_frame_ready.emit(self.key, b"\0" * 12, 2, 2, "rgb", 1, at_ms * 1000, 0)


class _Recorder:
    """Answers the player's calls at once, as the recorder would."""

    def __init__(self, segments: list[dict[str, Any]]) -> None:
        self.segments = segments
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.jobs: list[dict[str, Any]] = []
        self.frames: list[_Frames] = []

    def run(self, calls, handler) -> None:  # type: ignore[no-untyped-def]
        results = []
        for method, params in calls:
            self.calls.append((method, params))
            if method == "playback.get_timeline":
                results.append(self.segments)
            elif method == "playback.open":
                results.append({"session_id": "s1", "shm_key": "pb_s1"})
            elif method == "export.start":
                results.append(
                    {"job_id": "j1", "state": "running", "progress": 0.25, **params, "path": ""}
                )
            elif method == "export.status":
                results.append(self.jobs.pop(0))
            else:
                results.append({"ok": True})
        if handler is not None:
            handler(results)

    def reader(self, key: str) -> _Frames:
        frames = _Frames(key)
        self.frames.append(frames)
        return frames

    def methods(self) -> list[str]:
        return [method for method, _ in self.calls]


def _player(qtbot, recorder: _Recorder, *, pre: int | None = 3, post: int | None = 40):  # type: ignore[no-untyped-def]
    from neurowatch.widgets.event_clip_player import EventClipPlayer

    player = EventClipPlayer(
        None, runner=recorder.run, frames=recorder.reader, clock=lambda: T0 + 600_000
    )
    qtbot.addWidget(player)
    camera = CameraConfig(id="gate", name="Gate")
    camera.recording.event_pre_sec = pre
    camera.recording.event_post_sec = post
    player.set_cameras([camera])
    return player


def _load(qtbot, player) -> None:  # type: ignore[no-untyped-def]
    player.show()
    qtbot.waitUntil(lambda: player.clip is not None or "No recordings" in player.status_text())


def test_selecting_an_event_plays_its_padded_clip_and_pauses_at_its_end(qtbot):
    recorder = _Recorder([{"start_ms": T0 - 600_000, "end_ms": T0 + 600_000}])
    player = _player(qtbot, recorder)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)

    # The camera's own padding: 3 s before, 40 s after.
    assert recorder.calls[0] == (
        "playback.get_timeline",
        {"camera_id": "gate", "start_ms": T0 - 3000, "end_ms": T0 + 45_000},
    )
    assert player.clip.bounds == (T0 - 3000, T0 + 45_000)
    assert recorder.calls[1] == (
        "playback.open",
        {"camera_id": "gate", "ts_ms": T0 - 3000, "playing": True},
    )
    assert player.playing and player.session_id == "s1"
    assert player.status_text() == ""
    assert "0:48" in player.length_text() and "3 s before · 40 s after" in player.length_text()

    shown = []
    player.video_shown.connect(shown.append)
    recorder.frames[0].picture(T0 + 10_000)
    assert shown == [True] and player.playing
    assert player.length_text().startswith("0:13 / 0:48")
    assert player._video._overlay_ts_ms == T0 + 10_000, "the recording's time, not the time now"
    # The picture past the clip's end: paused there.
    recorder.frames[0].picture(T0 + 45_200)
    assert not player.playing and player.ended
    assert recorder.calls[-1] == ("playback.set_playing", {"session_id": "s1", "playing": False})

    # Replay goes back to the clip's start.
    player.toggle()
    assert recorder.calls[-2:] == [
        ("playback.seek", {"session_id": "s1", "ts_ms": T0 - 3000}),
        ("playback.set_playing", {"session_id": "s1", "playing": True}),
    ]
    assert player.playing and not player.ended
    # A picture from before the seek, still on its way, does not end it again.
    recorder.frames[0].picture(T0 + 45_300)
    assert player.playing and not player.ended
    recorder.frames[0].picture(T0 - 2900)
    recorder.frames[0].picture(T0 + 45_100)
    assert player.ended
    player.stop()
    assert ("playback.close", {"session_id": "s1"}) in recorder.calls


def test_the_default_padding_is_used_without_settings(qtbot):
    recorder = _Recorder([{"start_ms": T0 - 600_000, "end_ms": None}])
    player = _player(qtbot, recorder, pre=None, post=None)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)
    assert player.clip.bounds == (T0 - 10_000, T0 + 20_000)
    assert "10 s before · 15 s after" in player.length_text()


def test_missing_footage_at_the_edges_is_said_and_the_clip_is_cut_to_it(qtbot):
    # Recording began 2 s after the padded start and stopped 30 s early.
    recorder = _Recorder([{"start_ms": T0 - 1000, "end_ms": T0 + 15_000}])
    player = _player(qtbot, recorder)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)
    assert player.clip.bounds == (T0 - 1000, T0 + 15_000)
    assert player.status_text() == (
        "Recording starts 2 s after the clip's start. Recording ends 30 s before the clip's end."
    )
    assert recorder.calls[1][1]["ts_ms"] == T0 - 1000


def test_no_footage_means_no_clip_and_nothing_is_opened(qtbot):
    recorder = _Recorder([{"start_ms": T0 + 600_000, "end_ms": T0 + 900_000}])
    player = _player(qtbot, recorder)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)
    assert player.clip is None
    assert "No recordings cover this event" in player.status_text()
    assert player.length_text().startswith("No footage")
    assert recorder.methods() == ["playback.get_timeline"]
    assert not player._play.isEnabled() and not player._download.isEnabled()


def test_the_same_event_again_keeps_playing_and_another_closes_the_session(qtbot):
    recorder = _Recorder([{"start_ms": T0 - 600_000, "end_ms": T0 + 600_000}])
    player = _player(qtbot, recorder)
    event = Event(1, "motion", "gate", T0, None)
    player.set_event(event)
    _load(qtbot, player)
    # A live update of the same (now ended) event: nothing restarts.
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    assert recorder.methods() == ["playback.get_timeline", "playback.open"]
    player.set_event(Event(2, "motion", "gate", T0 + 60_000, T0 + 61_000))
    assert ("playback.close", {"session_id": "s1"}) in recorder.calls
    assert player.session_id is None


@pytest.mark.parametrize(
    "event",
    [Event(1, "disk_low", None, T0, T0), Event(2, "storage_missing", "gate", T0, T0), None],
)
def test_events_without_a_cameras_footage_have_no_player(qtbot, event):
    recorder = _Recorder([])
    player = _player(qtbot, recorder)
    player.set_event(event)
    qtbot.wait(300)
    assert player.isHidden() and recorder.calls == []


def test_download_saves_the_same_range_in_the_exports_folder(qtbot):
    recorder = _Recorder([{"start_ms": T0 - 1000, "end_ms": T0 + 600_000}])
    player = _player(qtbot, recorder)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)
    player.download()
    start = next(params for method, params in recorder.calls if method == "export.start")
    # The clip as played, cut where the recording starts; no path: the
    # recorder names the file in its exports folder and never replaces one.
    assert start == {
        "camera_id": "gate",
        "start_ms": T0 - 1000,
        "end_ms": T0 + 45_000,
        "overwrite": False,
    }
    assert player.saved_text() == "Saving the clip… 25%"
    assert not player._download.isEnabled()
    recorder.jobs.append(
        {
            "job_id": "j1",
            "state": "done",
            "progress": 1.0,
            "path": "/exports/Gate_2027.mp4",
            "start_ms": T0 - 1000,
            "end_ms": T0 + 45_000,
            "duration_ms": 46_000,
            "signature": {"state": "unsigned", "reason": "no key"},
        }
    )
    player._poll()
    assert player.saved_text().startswith("Saved Gate_2027.mp4 (0:46)")
    assert player._show_folder.isVisibleTo(player)
    assert player._download.isEnabled()
    # Another event: the result stays until the next download.
    player.set_event(Event(2, "motion", "gate", T0 + 60_000, T0 + 61_000))
    assert player.saved_text().startswith("Saved Gate_2027.mp4")


def test_a_refused_download_says_why(qtbot):
    recorder = _Recorder([{"start_ms": T0 - 600_000, "end_ms": T0 + 600_000}])
    player = _player(qtbot, recorder)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)

    def refuse(calls, handler):  # type: ignore[no-untyped-def]
        handler(RuntimeError("This needs an operator"))

    player._run = refuse
    player.download()
    assert player.saved_text() == "The clip could not be saved: This needs an operator"
    assert player._download.isEnabled()


def test_hiding_the_player_closes_its_session(qtbot):
    recorder = _Recorder([{"start_ms": T0 - 600_000, "end_ms": T0 + 600_000}])
    player = _player(qtbot, recorder)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)
    player.hide()
    assert ("playback.close", {"session_id": "s1"}) in recorder.calls
    assert player.session_id is None and not player.playing
    # Play opens it again at the clip's start.
    player.show()
    player.toggle()
    assert recorder.calls[-1] == (
        "playback.open",
        {"camera_id": "gate", "ts_ms": T0 - 3000, "playing": True},
    )


def test_a_player_hidden_while_loading_opens_nothing_until_play(qtbot):
    recorder = _Recorder([{"start_ms": T0 - 600_000, "end_ms": T0 + 600_000}])
    player = _player(qtbot, recorder)
    player.show()
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    player.hide()
    qtbot.waitUntil(lambda: player.clip is not None)
    assert recorder.methods() == ["playback.get_timeline"]
    player.show()
    player.toggle()
    assert recorder.methods() == ["playback.get_timeline", "playback.open"]


def test_footage_that_runs_out_just_before_the_end_ends_the_clip(qtbot, monkeypatch):
    monkeypatch.setattr("neurowatch.widgets.event_clip_player.LAST_PICTURE_MS", 300)
    recorder = _Recorder([{"start_ms": T0 - 600_000, "end_ms": T0 + 45_000}])
    player = _player(qtbot, recorder)
    player.set_event(Event(1, "motion", "gate", T0, T0 + 5000))
    _load(qtbot, player)
    # A stall in the middle of the clip is not its end.
    recorder.frames[0].picture(T0 + 10_000)
    qtbot.wait(900)
    assert player.playing and not player.ended
    # The last picture comes 40 ms before the end, and no other follows.
    recorder.frames[0].picture(T0 + 44_960)
    qtbot.waitUntil(lambda: player.ended)
    assert not player.playing
    player.toggle()
    assert ("playback.seek", {"session_id": "s1", "ts_ms": T0 - 3000}) in recorder.calls


def test_event_rows_show_the_length_of_their_clip(qtbot):
    from neurowatch.widgets.event_list import EventListModel

    model = EventListModel()
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    # Lists that cannot play clips say nothing of them.
    assert model.clip_text(event, now_ms=T0 + 60_000) == ""
    model.set_padding({"gate": (3, 40)})
    assert model.clip_text(event, now_ms=T0 + 60_000) == "clip 0:48"
    assert model.clip_text(Event(2, "motion", "other", T0, T0 + 5000), now_ms=T0 + 60_000) == (
        "clip 0:30"
    )
    assert model.clip_text(Event(3, "disk_low", None, T0, T0), now_ms=T0 + 60_000) == ""


def test_the_events_tab_and_playback_list_play_the_selected_events_clip(qtbot, monkeypatch):
    from neurowatch.widgets.event_preview import EventPreview
    from neurowatch.widgets.events_view import EventsView
    from neurowatch.widgets.playback_events import PlaybackEventsPane

    camera = CameraConfig(id="gate", name="Gate")
    camera.recording.event_pre_sec = 5
    played: list[object] = []
    monkeypatch.setattr(
        "neurowatch.widgets.event_clip_player.EventClipPlayer.set_event",
        lambda self, event: played.append(event),
    )
    view = EventsView("unix:/tmp/no-requests.sock", [camera])
    qtbot.addWidget(view)
    pane = PlaybackEventsPane("unix:/tmp/no-requests.sock")
    qtbot.addWidget(pane)
    pane.set_cameras([camera])
    for preview in (view._preview, pane._preview):
        assert isinstance(preview, EventPreview) and preview.player is not None
        assert preview.player.padding_for("gate") == (5, 15)
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    pane.set_events([event], {"gate": "Gate"})
    pane._list.select_event(1)
    assert played[-1] == event
    assert pane._list.events_model.clip_text(event, now_ms=T0 + 60_000) == "clip 0:25"
    view._preview.set_event(event, "Gate")
    assert played[-1] == event
    assert view._list.events_model.clip_text(event, now_ms=T0 + 60_000) == "clip 0:25"
    view.shutdown()
    pane.stop()
