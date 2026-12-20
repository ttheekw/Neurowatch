"""Getting started: the first-run checklist over the live wall.

Each step is judged from what the recorder reports (the camera list,
``recording.status_all``, the status bar's free-space reading of the
recording folder, ``cloud.status``, the plugins analysing cameras); the card
shows by itself only for a new setup, only to admins, and never resizes the
wall.
"""

from __future__ import annotations

import json
from collections import namedtuple
from collections.abc import Iterator
from typing import Any, ClassVar

import pytest
from PySide6.QtCore import QEvent, QRect
from PySide6.QtWidgets import QApplication

from neurowatch.ipc import auth
from neurowatch.main import MainWindow
from neurowatch.models import first_run
from neurowatch.models.first_run import (
    LOW_SPACE_BYTES,
    Inputs,
    Saved,
    activate_for_new_setup,
    load_saved,
    progress_text,
    required_done,
    save_saved,
    steps,
)
from neurowatch.widgets import first_run_checklist, status_bar_widget
from neurowatch.widgets.first_run_checklist import FirstRunChecklist

GB = 1024**3
_Usage = namedtuple("_Usage", "total used free")


def _inputs(**changes: Any) -> Inputs:
    values: dict[str, Any] = {
        "camera_count": 0,
        "recording_states": {},
        "free_bytes": None,
        "cloud_linked": None,
        "plugin_cameras": 0,
    }
    values.update(changes)
    return Inputs(**values)


def _step(rows: tuple[first_run.Step, ...], key: str) -> first_run.Step:
    return next(step for step in rows if step.key == key)


# ----------------------------------------------------------------------
# The steps, from plain inputs
# ----------------------------------------------------------------------


def test_a_camera_step_is_done_once_the_recorder_has_a_camera() -> None:
    assert not _step(steps(_inputs()), "camera").done
    done = _step(steps(_inputs(camera_count=2)), "camera")
    assert done.done and done.detail == "2 cameras added"


@pytest.mark.parametrize(
    ("states", "cameras", "done", "detail", "problem"),
    [
        ({}, 0, False, "Add a camera first.", False),
        ({"a": "idle"}, 1, False, "Not recording now.", False),
        ({"a": "starting"}, 1, False, "Starting: waiting for video to reach the disk.", False),
        ({"a": "failed"}, 1, False, "Recording failed: no video is reaching the disk.", True),
        ({"a": "failed", "b": "starting"}, 2, False, "Starting: waiting", False),
        ({"a": "recording", "b": "failed"}, 2, True, "Recording 1 camera", False),
        ({"a": "recording", "b": "recording"}, 2, True, "Recording 2 cameras", False),
    ],
)
def test_recording_is_done_only_when_video_reaches_a_file(
    states: dict[str, str], cameras: int, done: bool, detail: str, problem: bool
) -> None:
    """Only ``recording`` (a segment file open, no recording failure) counts:
    a connected camera, a starting or failed recording is not recording."""
    step = _step(steps(_inputs(camera_count=cameras, recording_states=states)), "recording")
    assert step.done is done
    assert step.detail.startswith(detail)
    assert step.problem is problem


@pytest.mark.parametrize(
    ("free", "done", "detail", "problem"),
    [
        (None, False, "Free space not known yet.", False),
        (LOW_SPACE_BYTES - 1, False, "Only 9 GB free. Choose a larger drive.", True),
        (3 * GB, False, "Only 3 GB free. Choose a larger drive.", True),
        (LOW_SPACE_BYTES, True, "10 GB free", False),
        (412 * GB, True, "412 GB free", False),
    ],
)
def test_the_drive_step_needs_a_reading_with_enough_free_space(
    free: int | None, done: bool, detail: str, problem: bool
) -> None:
    step = _step(steps(_inputs(free_bytes=free)), "storage")
    assert (step.done, step.detail, step.problem) == (done, detail, problem)


def test_optional_steps_follow_the_cloud_link_and_the_plugins() -> None:
    rows = steps(_inputs(cloud_linked=None, plugin_cameras=0))
    assert not _step(rows, "cloud").done and not _step(rows, "plugin").done
    assert not _step(rows, "cloud").required and not _step(rows, "plugin").required
    rows = steps(_inputs(cloud_linked=True, plugin_cameras=3))
    assert _step(rows, "cloud").done and _step(rows, "cloud").detail.startswith("Linked")
    assert _step(rows, "plugin").detail == "Analysing 3 cameras"


def test_only_the_required_steps_finish_the_checklist() -> None:
    ready = _inputs(camera_count=1, recording_states={"a": "recording"}, free_bytes=50 * GB)
    assert required_done(steps(ready))
    assert progress_text(steps(ready)) == "3 of 3 done"
    assert not required_done(steps(_inputs(camera_count=1, free_bytes=50 * GB)))
    assert progress_text(steps(_inputs(camera_count=1))) == "1 of 3 done"


def test_many_cameras_are_counted_without_trouble() -> None:
    states = {f"cam-{i}": "recording" if i % 2 else "idle" for i in range(500)}
    step = _step(steps(_inputs(camera_count=500, recording_states=states)), "recording")
    assert step.done and step.detail == "Recording 250 cameras"


def test_only_a_new_setup_switches_the_checklist_on() -> None:
    assert activate_for_new_setup(Saved.NEW, 0) is Saved.ACTIVE
    assert activate_for_new_setup(Saved.NEW, 1) is Saved.NEW
    for saved in (Saved.ACTIVE, Saved.DISMISSED, Saved.COMPLETED):
        assert activate_for_new_setup(saved, 0) is saved


def test_the_choice_is_kept_in_the_state_folder(tmp_path, monkeypatch) -> None:
    monkeypatch.setenv("XDG_STATE_HOME", str(tmp_path))
    assert load_saved() is Saved.NEW
    save_saved(Saved.DISMISSED)
    path = tmp_path / "neurowatch" / "first-run.json"
    assert json.loads(path.read_text()) == {"checklist": "dismissed"}
    assert load_saved() is Saved.DISMISSED
    for junk in ("{not json", '{"checklist": 3}', '{"checklist": "maybe"}', "[]"):
        path.write_text(junk)
        assert load_saved() is Saved.NEW


# ----------------------------------------------------------------------
# The card in the real main window
# ----------------------------------------------------------------------


class _FakeClient:
    _endpoint = "unix:/nonexistent/test-first-run.sock"
    cameras: ClassVar[list[dict]] = []

    def __init__(self, endpoint: str | None = None) -> None:
        pass

    def is_online(self) -> bool:
        return True

    def call(self, method, params=None):
        if method == "config.get":
            return {
                "version": 4,
                "site_name": "Test Site",
                "wall": {"rows": 3, "cols": 3, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark"},
                "recording": {"storage_path": "/nonexistent/recordings"},
            }
        if method == "camera.list":
            return list(_FakeClient.cameras)
        if method in ("camera.status_all", "recording.status_all"):
            return {}
        return {"ok": True}


class _Disk:
    free = 200 * GB


@pytest.fixture
def state(tmp_path, monkeypatch):
    """A state folder of the test's own (where the choice is kept)."""
    monkeypatch.setenv("XDG_STATE_HOME", str(tmp_path))
    return tmp_path / "neurowatch" / "first-run.json"


@pytest.fixture
def make_window(monkeypatch, qtbot, state) -> Iterator[Any]:
    _FakeClient.cameras = []
    _Disk.free = 200 * GB
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    monkeypatch.setattr(
        status_bar_widget.shutil, "disk_usage", lambda _path: _Usage(0, 0, _Disk.free)
    )
    linked: dict[str, object] = {"status": {"phase": "unlinked"}}
    monkeypatch.setattr(FirstRunChecklist, "_default_cloud_reader", lambda _self: linked["status"])
    windows: list[MainWindow] = []

    def make(cameras: int = 0) -> MainWindow:
        _FakeClient.cameras = [
            {"id": f"cam-{i}", "name": f"Cam {i}", "url": "rtsp://x"} for i in range(cameras)
        ]
        window = MainWindow()
        qtbot.addWidget(window)
        # The tests hand the card its polls; the window's own poll would race.
        window._poll_worker.requestInterruption()
        window._poll_worker.wait()
        window.resize(1280, 720)
        window.show()
        qtbot.waitExposed(window)
        qtbot.waitUntil(lambda: window._status_bar.disk_free() is not None)
        window.cloud = linked  # type: ignore[attr-defined]
        windows.append(window)
        return window

    yield make
    auth.set_session(None)
    for window in windows:
        window.close()
        window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def _card(win: MainWindow) -> FirstRunChecklist:
    card = win._first_run
    assert isinstance(card, FirstRunChecklist)
    return card


def _poll(win: MainWindow, recording: dict[str, str] | None = None) -> None:
    states = recording if recording is not None else {c.id: "idle" for c in win._cameras}
    _card(win).on_poll({}, {}, states, True)


def _shown(win: MainWindow) -> bool:
    return _card(win).isVisibleTo(win)


def _menu_texts(win: MainWindow) -> list[str]:
    menu = win._title_bar._build_file_menu()
    texts = [action.text() for action in menu.actions()]
    menu.deleteLater()
    return texts


def _trigger_menu(win: MainWindow, text: str) -> None:
    menu = win._title_bar._build_file_menu()
    next(action for action in menu.actions() if action.text() == text).trigger()
    menu.deleteLater()


def test_a_new_setup_shows_the_checklist_after_the_first_poll(make_window, state) -> None:
    win = make_window(cameras=0)
    assert not _shown(win)  # nothing known before the recorder answers
    _poll(win)
    assert _shown(win)
    assert json.loads(state.read_text()) == {"checklist": "active"}
    card = _card(win)
    assert not card.row_done("camera") and not card.row_done("recording")
    assert card.row_done("storage")  # 200 GB free in the fake drive
    assert card.row_button("camera").property("next") is True


def test_a_recorder_that_already_has_cameras_never_shows_it_by_itself(make_window, state) -> None:
    win = make_window(cameras=2)
    _poll(win, {"cam-0": "idle", "cam-1": "idle"})
    assert not _shown(win)
    assert not state.exists()
    # The camera list the window could not load still counts from the poll.
    assert _card(win).steps()[0].done


def test_a_poll_without_the_recorder_decides_nothing(make_window, state) -> None:
    win = make_window(cameras=0)
    _card(win).on_poll({}, {}, {}, False)
    assert not _shown(win) and not state.exists()


def test_the_steps_follow_the_recorders_reports(make_window, qtbot) -> None:
    win = make_window(cameras=0)
    _poll(win)
    card = _card(win)
    _FakeClient.cameras = [{"id": "cam-0", "name": "Cam 0", "url": "rtsp://x"}]
    win._load_from_backend()
    _poll(win, {"cam-0": "starting"})
    assert card.row_done("camera") and not card.row_done("recording")
    assert "waiting for video" in card.steps()[1].detail
    _poll(win, {"cam-0": "failed"})
    assert not card.row_done("recording") and card.steps()[1].problem
    # Little free space: the drive step is not done, and says so.
    _Disk.free = 2 * GB
    qtbot.waitUntil(lambda: win._status_bar.disk_free() == 2 * GB)
    _poll(win, {"cam-0": "failed"})
    assert not card.row_done("storage")
    assert card.steps()[2].detail == "Only 2 GB free. Choose a larger drive."
    # Plugins: a camera some plugin analyses.
    win._analytics_cameras = {"cam-0": [object()]}
    _poll(win, {"cam-0": "failed"})
    assert card.row_done("plugin")
    # Cloud: read when the card appears; linked after the Cloud button.
    assert not card.row_done("cloud")
    win.cloud["status"] = {"phase": "linked"}
    card._read_cloud()  # what the Cloud button does after Settings closes
    qtbot.waitUntil(lambda: card.row_done("cloud"))
    # A read that fails keeps what was known.
    win.cloud["status"] = None
    card._read_cloud()
    qtbot.wait(100)
    assert card.row_done("cloud")


def test_each_button_opens_its_place(make_window, monkeypatch) -> None:
    calls: list[object] = []
    monkeypatch.setattr(MainWindow, "_on_add_camera", lambda self: calls.append("add"))
    monkeypatch.setattr(
        MainWindow, "_open_settings", lambda self, tab=None: calls.append(("settings", tab))
    )
    win = make_window(cameras=0)
    monkeypatch.setattr(win._title_bar, "select_tab", lambda key: calls.append(("tab", key)))
    _poll(win)
    card = _card(win)
    for key in ("camera", "recording", "storage", "cloud", "plugin"):
        card.row_button(key).click()
    assert calls == [
        "add",
        ("settings", "recording"),
        ("settings", "recording"),
        ("settings", "cloud"),
        ("tab", "plugins"),
    ]
    assert [card.row_button(k).text() for k in ("camera", "recording", "storage")] == [
        "Add Camera…",
        "Recording Settings…",
        "Storage Settings…",
    ]
    assert card.row_button("camera").accessibleName() == "Add Camera: Add a camera"


def test_closing_it_is_remembered_and_the_menu_brings_it_back(make_window, state) -> None:
    win = make_window(cameras=0)
    _poll(win)
    assert _shown(win)
    _card(win)._close.click()
    assert not _shown(win)
    assert json.loads(state.read_text()) == {"checklist": "dismissed"}
    # The next start keeps it closed.
    second = make_window(cameras=0)
    _poll(second)
    assert not _shown(second)
    # ≡ → Getting Started shows it again (on the Live tab).
    second._title_bar.select_tab("events")
    _trigger_menu(second, "Getting Started")
    assert second._content_stack.currentIndex() == 0
    assert _shown(second)


def test_it_goes_away_by_itself_once_the_required_steps_are_done(make_window, state) -> None:
    win = make_window(cameras=0)
    _poll(win)
    assert _shown(win)
    _FakeClient.cameras = [{"id": "cam-0", "name": "Cam 0", "url": "rtsp://x"}]
    win._load_from_backend()
    _poll(win, {"cam-0": "starting"})
    assert _shown(win)  # connected is not recording
    _poll(win, {"cam-0": "recording"})
    assert not _shown(win)
    assert json.loads(state.read_text()) == {"checklist": "completed"}
    # Opened from the menu it stays, and says it is all done.
    _trigger_menu(win, "Getting Started")
    _poll(win, {"cam-0": "recording"})
    assert _shown(win)
    assert _card(win).footer_text() == "All required steps are done."


@pytest.mark.parametrize("role", ["viewer", "operator"])
def test_only_admins_see_the_checklist_and_its_menu_entry(make_window, role) -> None:
    win = make_window(cameras=0)
    auth.set_session("token", {"username": "someone", "role": role, "cameras": []})
    _poll(win)
    assert not _shown(win)
    assert "Getting Started" not in _menu_texts(win)
    _card(win).reopen()
    assert not _shown(win)
    auth.set_session("token", {"username": "boss", "role": "admin", "cameras": []})
    assert "Getting Started" in _menu_texts(win)
    _poll(win)
    assert _shown(win)
    # A switch to a viewer hides it at once (the window is activated again).
    auth.set_session("token", {"username": "someone", "role": "viewer", "cameras": []})
    QApplication.sendEvent(win, QEvent(QEvent.Type.WindowActivate))
    assert not _shown(win)


def test_a_viewer_without_cameras_does_not_make_an_existing_install_look_new(
    make_window, state
) -> None:
    # The recorder lists a viewer only their own cameras: none here.
    win = make_window(cameras=0)
    auth.set_session("token", {"username": "someone", "role": "viewer", "cameras": []})
    _poll(win)
    assert not state.exists() and _card(win).saved is Saved.NEW


def test_at_the_smallest_window_it_fits_on_the_wall_without_resizing_it(make_window) -> None:
    win = make_window(cameras=0)
    assert (win.width(), win.height()) == (1280, 720)
    before = QRect(win._wall.geometry())
    _poll(win)
    assert _shown(win)
    card = _card(win)
    QApplication.processEvents()
    assert win._wall.geometry() == before
    host = win._wall.parentWidget()
    assert card.parentWidget() is host
    assert win._wall.geometry().contains(card.geometry())
    # Collapsed, only its header is left.
    expanded = card.height()
    card._collapse.click()
    assert card.collapsed and card.height() < expanded
    assert win._wall.geometry().contains(card.geometry())


def test_it_stays_out_of_compact_view_and_other_tabs(make_window) -> None:
    win = make_window(cameras=0)
    _poll(win)
    assert _shown(win)
    win._set_compact(True)
    QApplication.processEvents()
    assert not _shown(win)
    win._set_compact(False)
    QApplication.processEvents()
    assert _shown(win)
    win._title_bar.select_tab("events")
    assert not _card(win).isVisible()
    win._title_bar.select_tab("live")
    assert _card(win).isVisible()


def test_the_menu_opens_it_in_fullscreen_too(make_window) -> None:
    """Fullscreen keeps the title bar and its ≡ menu, so Getting Started must
    show the card there: it did nothing before."""
    win = make_window(cameras=2)
    _poll(win)
    win.showFullScreen()
    QApplication.processEvents()
    assert win._title_bar.isVisible()
    _trigger_menu(win, "Getting Started")
    QApplication.processEvents()
    assert _shown(win)
    assert win._wall.geometry().contains(_card(win).geometry())
    _poll(win)
    assert _shown(win)  # the next poll leaves it
    # Compact view has nothing over the wall; neither has its fullscreen.
    win._set_compact(True)
    _poll(win)
    assert not _shown(win)
    win._set_compact(False)
    _poll(win)
    assert _shown(win)
    _card(win)._close.click()
    assert not _shown(win)


def test_fullscreen_shows_no_checklist_nobody_asked_for_there(make_window) -> None:
    win = make_window(cameras=2)
    _poll(win)
    _trigger_menu(win, "Getting Started")
    assert _shown(win)
    win.showFullScreen()
    QApplication.processEvents()
    _poll(win)
    assert not _shown(win)  # opened in the window: fullscreen is for the cameras
    win.showNormal()
    QApplication.processEvents()
    _poll(win)
    assert _shown(win)
    # Asked for in fullscreen, it counts for that fullscreen only.
    win.showFullScreen()
    QApplication.processEvents()
    _trigger_menu(win, "Getting Started")
    assert _shown(win)
    win.showNormal()
    QApplication.processEvents()
    _poll(win)
    assert _shown(win)
    win.showFullScreen()
    QApplication.processEvents()
    _poll(win)
    assert not _shown(win)


def test_installing_it_reads_nothing_from_the_recorder(monkeypatch, qtbot) -> None:
    """The card is made hidden, asks the recorder nothing while it is
    built, and adds one admin entry to the ≡ menu."""
    reads: list[object] = []
    monkeypatch.setattr(FirstRunChecklist, "_read_cloud", lambda self: reads.append("cloud"))
    added: list[tuple[str, str | None]] = []
    from PySide6.QtWidgets import QWidget

    from neurowatch.utils.threads import Worker

    host = QWidget()
    qtbot.addWidget(host)
    anchor = QWidget(host)

    class _Signal:
        def connect(self, _slot: object) -> None:
            pass

    hooks = first_run_checklist.ChecklistHooks(
        cameras=list,
        free_bytes=lambda: None,
        plugin_cameras=dict,
        panels_shown=lambda: True,
        actions={},
    )
    card = first_run_checklist.install(
        host,
        anchor=anchor,
        poll_done=_Signal(),  # type: ignore[arg-type]
        hooks=hooks,
        add_menu_action=lambda text, _cb, role: added.append((text, role)),
        add_shutdown_callback=lambda _cb: None,
    )
    assert card.isHidden() and reads == []
    assert added == [("Getting Started", "admin")]
    assert issubclass(first_run_checklist._CloudRead, Worker)


def test_a_checklist_that_fails_to_set_up_never_stops_the_window(make_window, monkeypatch) -> None:
    def broken(*_args: object, **_kwargs: object) -> None:
        raise RuntimeError("broken checklist")

    monkeypatch.setattr(first_run_checklist, "install", broken)
    win = make_window(cameras=0)
    assert win._first_run is None
    assert win.isVisible() and "Getting Started" not in _menu_texts(win)
