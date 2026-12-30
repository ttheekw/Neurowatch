"""Floor plans: the tab, its dialog and the window's live view from a marker.

The recorder is a small in-memory stand-in (``FakeRecorder``) that keeps
plans the way ``floor_plans.*`` does; the recorder's own checks are tested in
Rust (``crates/nw-backend/src/floor_plans.rs``).
"""

from __future__ import annotations

import base64
import copy
import math
import uuid
from collections.abc import Iterator
from pathlib import Path
from typing import Any, ClassVar

import pytest
from PySide6.QtCore import QBuffer, QEvent, QIODevice, QPoint, QPointF, QRectF, Qt
from PySide6.QtGui import QColor, QImage, QMouseEvent, QPixmap, QWheelEvent
from PySide6.QtTest import QTest
from PySide6.QtWidgets import QApplication

from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.camera import CameraConfig
from neurowatch.models.floor_plans import (
    MAX_IMAGE_BYTES,
    OLDER_RECORDER,
    SIZE_NOT_KEPT,
    FloorPlan,
    PlanMarker,
    check_image_file,
    check_name,
    marker_state,
    markers_params,
    plans_from_result,
)
from neurowatch.theme import active_colors


def png_bytes(width: int = 400, height: int = 200) -> bytes:
    image = QImage(width, height, QImage.Format.Format_RGB32)
    image.fill(QColor("#dddddd"))
    buffer = QBuffer()
    buffer.open(QIODevice.OpenModeFlag.WriteOnly)
    image.save(buffer, "PNG")
    return bytes(buffer.data().data())


class FakeRecorder:
    """``floor_plans.*`` kept in memory, with the cameras it runs."""

    def __init__(self, cameras: tuple[str, ...] = ("gate", "hall", "yard")) -> None:
        self.cameras = set(cameras)
        self.plans: list[dict[str, Any]] = []
        self.images: dict[str, bytes] = {}
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.unsupported = False
        # False: a recorder from before plans had a camera size.
        self.keeps_sizes = True

    def __call__(self, method: str, params: dict[str, Any]) -> Any:
        self.calls.append((method, copy.deepcopy(params)))
        if self.unsupported:
            raise IpcError(-32601, "Method not found")
        if method == "floor_plans.list":
            return {
                "plans": [
                    {
                        **plan,
                        "markers": [m for m in plan["markers"] if m["camera_id"] in self.cameras],
                    }
                    for plan in copy.deepcopy(self.plans)
                ]
            }
        if method == "floor_plans.add":
            data = base64.b64decode(params["image_b64"])
            plan = {
                "id": str(uuid.uuid4()),
                "name": params["name"].strip(),
                "image": {"format": "png", "width": 400, "height": 200, "bytes": len(data)},
                "markers": [],
            }
            self.plans.append(plan)
            self.images[plan["id"]] = data
            return copy.deepcopy(plan)
        plan = next((p for p in self.plans if p["id"] == params.get("id")), None)
        if plan is None:
            raise IpcError(-32602, "there is no such floor plan")
        if method == "floor_plans.image":
            return {
                "id": plan["id"],
                "data_b64": base64.b64encode(self.images[plan["id"]]).decode(),
            }
        if method == "floor_plans.update":
            if "name" in params:
                plan["name"] = params["name"]
            if "markers" in params:
                for marker in params["markers"]:
                    if marker["camera_id"] not in self.cameras:
                        raise IpcError(-32602, f"There is no camera '{marker['camera_id']}'")
                plan["markers"] = copy.deepcopy(params["markers"])
            if "camera_size" in params and self.keeps_sizes:
                plan["camera_size"] = params["camera_size"]
            return copy.deepcopy(plan)
        if method == "floor_plans.remove":
            self.plans.remove(plan)
            del self.images[plan["id"]]
            return {}
        raise IpcError(-32601, "Method not found")

    def add(self, name: str, markers: list[dict[str, Any]] | None = None) -> str:
        plan = self("floor_plans.add", {"name": name, "image_b64": base64.b64encode(png_bytes())})
        if markers:
            self("floor_plans.update", {"id": plan["id"], "markers": markers})
        return plan["id"]


CAMERAS = [("gate", "Gate"), ("hall", "Hall"), ("yard", "Yard")]


def make_view(qtbot, recorder: FakeRecorder, *, admin: bool = True):
    from neurowatch.widgets.floor_plans_view import FloorPlansView

    view = FloorPlansView(rpc=recorder, is_admin=lambda: admin)
    qtbot.addWidget(view)
    view.resize(900, 600)
    view.show()
    view.set_cameras(CAMERAS)
    view.activate()
    qtbot.waitUntil(lambda: not view.busy())
    return view


def image_point(view, x: float, y: float) -> QPoint:
    rect = view.canvas().image_rect()
    return QPointF(rect.x() + x * rect.width(), rect.y() + y * rect.height()).toPoint()


# -- model -----------------------------------------------------------------


def test_plans_are_read_from_the_recorders_list_and_bad_entries_skipped() -> None:
    plans = plans_from_result(
        {
            "plans": [
                {
                    "id": "p1",
                    "name": "Ground",
                    "image": {"format": "png", "width": 10, "height": 20, "bytes": 30},
                    "markers": [
                        {"camera_id": "gate", "x": 0.5, "y": 2, "angle": 450},
                        {"camera_id": "", "x": 0, "y": 0},
                        {"x": 0.1, "y": 0.1},
                        "nonsense",
                    ],
                },
                {"name": "no id"},
                "nonsense",
            ]
        }
    )
    assert [p.name for p in plans] == ["Ground"]
    assert plans[0].markers == [PlanMarker("gate", 0.5, 1.0, 90)]
    assert plans[0].image_key == ("p1", 10, 20, 30)
    assert plans_from_result(None) == [] and plans_from_result({"plans": None}) == []


def test_only_cameras_this_app_knows_are_sent_back() -> None:
    markers = [PlanMarker("gate", 0.123456, 1.5, 370), PlanMarker("gone", 0.5, 0.5)]
    assert markers_params(markers, {"gate"}) == [
        {"camera_id": "gate", "x": 0.1235, "y": 1.0, "angle": 10}
    ]


def test_files_and_names_are_checked_before_sending() -> None:
    assert check_image_file(0) is not None
    assert check_image_file(MAX_IMAGE_BYTES) is None
    assert "5 MB" in (check_image_file(MAX_IMAGE_BYTES + 1) or "")
    assert check_name("  ") is not None
    assert check_name("x" * 81) is not None
    assert check_name(" Ground floor ") is None
    assert marker_state("streaming") == "online"
    assert marker_state("recording_ready") == "online"
    assert marker_state("reconnecting") == "starting"
    assert marker_state("failed") == "offline"
    assert marker_state(None) == "unknown"


# -- dialog ----------------------------------------------------------------


def test_adding_a_plan_sends_its_name_and_image(qtbot, tmp_path: Path) -> None:
    from neurowatch.dialogs.floor_plan_dialog import FloorPlanDialog

    path = tmp_path / "Ground floor.png"
    path.write_bytes(png_bytes())
    recorder = FakeRecorder()
    dialog = FloorPlanDialog(recorder)
    qtbot.addWidget(dialog)
    assert not dialog._save.isEnabled(), "a name and an image first"
    dialog.set_image_file(str(path))
    assert dialog._name.text() == "Ground floor"
    method, params = dialog.request()
    assert method == "floor_plans.add"
    assert params["name"] == "Ground floor"
    assert base64.b64decode(params["image_b64"]) == path.read_bytes()
    assert dialog._save.isEnabled()
    with qtbot.waitSignal(dialog.saved) as saved:
        dialog._submit()
    assert saved.args[0]["name"] == "Ground floor"
    assert len(recorder.plans) == 1


def test_a_large_or_missing_file_is_refused_before_sending(qtbot, tmp_path: Path) -> None:
    from neurowatch.dialogs.floor_plan_dialog import FloorPlanDialog

    big = tmp_path / "scan.png"
    with big.open("wb") as file:
        file.truncate(MAX_IMAGE_BYTES + 1)
    recorder = FakeRecorder()
    dialog = FloorPlanDialog(recorder)
    qtbot.addWidget(dialog)
    dialog.set_name("Scan")
    dialog.set_image_file(str(big))
    assert "5 MB" in dialog._error.text()
    assert not dialog._save.isEnabled()
    dialog.set_image_file(str(tmp_path / "missing.png"))
    assert "could not be read" in dialog._error.text()
    assert not dialog._save.isEnabled()
    assert recorder.calls == []


def test_a_refused_image_shows_the_recorders_reason(qtbot, tmp_path: Path) -> None:
    from neurowatch.dialogs.floor_plan_dialog import FloorPlanDialog

    def refuse(method: str, params: dict[str, Any]) -> Any:
        raise IpcError(-32602, "The image must be a PNG or JPEG file")

    path = tmp_path / "plan.jpg"
    path.write_bytes(b"GIF89a not really")
    dialog = FloorPlanDialog(refuse)
    qtbot.addWidget(dialog)
    dialog.set_image_file(str(path))
    dialog._submit()
    qtbot.waitUntil(lambda: dialog._worker is None)
    assert "PNG or JPEG" in dialog._error.text()
    assert dialog.result() == 0


def test_renaming_sends_only_the_name(qtbot) -> None:
    from neurowatch.dialogs.floor_plan_dialog import FloorPlanDialog

    plan = FloorPlan("p1", "Ground", 10, 10, 1)
    dialog = FloorPlanDialog(FakeRecorder(), plan=plan)
    qtbot.addWidget(dialog)
    dialog.set_name(" Lobby ")
    assert dialog.request() == ("floor_plans.update", {"id": "p1", "name": "Lobby"})


# -- the tab ---------------------------------------------------------------


def test_the_tab_shows_the_first_plan_with_its_cameras(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.25, "y": 0.5}])
    recorder.add("First floor")
    view = make_view(qtbot, recorder)
    assert [p.name for p in view.plans()] == ["Ground", "First floor"]
    assert view.canvas().has_image()
    assert [m.camera_id for m in view.canvas().visible_markers()] == ["gate"]
    unplaced = [view._unplaced.item(i).text() for i in range(view._unplaced.count())]
    assert unplaced == ["Hall", "Yard"]
    view._picker.setCurrentIndex(1)
    qtbot.waitUntil(lambda: not view.busy())
    assert view.current_plan().name == "First floor"
    assert view.canvas().visible_markers() == []


def test_placing_and_dragging_a_camera_saves_where_it_is(qtbot) -> None:
    recorder = FakeRecorder()
    plan_id = recorder.add("Ground")
    view = make_view(qtbot, recorder)
    view.set_placing(True)
    assert view._side.isVisible()
    assert view.choose_camera("hall")
    QTest.mouseClick(view.canvas(), Qt.MouseButton.LeftButton, pos=image_point(view, 0.25, 0.75))
    qtbot.waitUntil(lambda: not view.busy())
    stored = recorder.plans[0]["markers"]
    assert [m["camera_id"] for m in stored] == ["hall"]
    assert stored[0]["x"] == pytest.approx(0.25, abs=0.01)
    assert stored[0]["y"] == pytest.approx(0.75, abs=0.01)
    assert view.status_text() == "Saved"
    # Placed cameras leave the list of cameras to place.
    assert not view.choose_camera("hall")

    canvas = view.canvas()
    start = image_point(view, 0.25, 0.75)
    end = image_point(view, 0.6, 0.4)
    QTest.mousePress(canvas, Qt.MouseButton.LeftButton, pos=start)
    QTest.mouseMove(canvas, QPoint(start.x() + 10, start.y()))
    QTest.mouseMove(canvas, end)
    QTest.mouseRelease(canvas, Qt.MouseButton.LeftButton, pos=end)
    qtbot.waitUntil(lambda: not view.busy())
    stored = recorder.plans[0]["markers"]
    assert stored[0]["x"] == pytest.approx(0.6, abs=0.01)
    assert stored[0]["y"] == pytest.approx(0.4, abs=0.01)

    view.set_marker_angle("hall", 90)
    qtbot.waitUntil(lambda: not view.busy())
    assert recorder.plans[0]["markers"][0]["angle"] == 90
    view.remove_marker("hall")
    qtbot.waitUntil(lambda: not view.busy())
    assert recorder.plans[0]["markers"] == []
    assert recorder.calls[-1] == ("floor_plans.update", {"id": plan_id, "markers": []})


def test_clicking_the_plan_without_a_camera_chosen_places_nothing(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground")
    view = make_view(qtbot, recorder)
    view.set_placing(True)
    view._unplaced.setCurrentItem(None)
    QTest.mouseClick(view.canvas(), Qt.MouseButton.LeftButton, pos=image_point(view, 0.5, 0.5))
    assert "Choose a camera" in view.status_text()
    assert not any(method == "floor_plans.update" for method, _ in recorder.calls)


def test_clicking_a_camera_opens_it_and_a_drag_needs_placing_mode(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "yard", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    before = len(recorder.calls)
    with qtbot.waitSignal(view.camera_opened) as opened:
        QTest.mouseClick(view.canvas(), Qt.MouseButton.LeftButton, pos=image_point(view, 0.5, 0.5))
    assert opened.args == ["yard"]
    # Outside placing mode a press and move does not move the camera.
    start, end = image_point(view, 0.5, 0.5), image_point(view, 0.1, 0.1)
    QTest.mousePress(view.canvas(), Qt.MouseButton.LeftButton, pos=start)
    QTest.mouseMove(view.canvas(), end)
    QTest.mouseRelease(view.canvas(), Qt.MouseButton.LeftButton, pos=end)
    assert view.canvas().markers()[0].x == 0.5
    assert not any(method == "floor_plans.update" for method, _ in recorder.calls[before:])


def test_viewers_see_plans_but_no_controls_to_change_them(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder, admin=False)
    assert view.canvas().has_image()
    for button in (view._add, view._rename, view._remove, view._place):
        assert not button.isVisible()
    empty = make_view(qtbot, FakeRecorder(), admin=False)
    assert "An administrator" in empty.canvas()._message
    admin = make_view(qtbot, FakeRecorder())
    assert admin._add.isVisible() and not admin._place.isVisible()
    assert "Add plan" in admin.canvas()._message


def test_a_removed_camera_is_not_drawn_and_not_sent_back(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add(
        "Ground",
        [{"camera_id": "gate", "x": 0.2, "y": 0.2}, {"camera_id": "hall", "x": 0.4, "y": 0.4}],
    )
    view = make_view(qtbot, recorder)
    # The window's camera list no longer has "hall" (removed, maybe by
    # another app); the recorder has not been asked again yet.
    view.set_cameras([("gate", "Gate"), ("yard", "Yard")])
    assert [m.camera_id for m in view.canvas().visible_markers()] == ["gate"]
    recorder.cameras.discard("hall")
    view.set_placing(True)
    view.set_marker_angle("gate", 180)
    qtbot.waitUntil(lambda: not view.busy())
    assert recorder.plans[0]["markers"] == [{"camera_id": "gate", "x": 0.2, "y": 0.2, "angle": 180}]
    assert view.status_text() == "Saved"


def test_plans_come_back_in_a_new_window_and_removing_one_asks_first(qtbot, monkeypatch) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.3, "y": 0.6, "angle": 45}])
    first = make_view(qtbot, recorder)
    again = make_view(qtbot, recorder)
    assert again.plans() == first.plans()
    assert again.current_plan().markers == [PlanMarker("gate", 0.3, 0.6, 45)]

    answers = iter([False, True])
    monkeypatch.setattr(
        "neurowatch.widgets.floor_plans_view.confirm_action", lambda *a, **k: next(answers)
    )
    again._on_remove()
    assert len(recorder.plans) == 1
    again._on_remove()
    qtbot.waitUntil(lambda: not again.busy())
    assert recorder.plans == []
    assert again.plans() == []


def test_an_older_recorder_is_named_and_offers_nothing(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.unsupported = True
    view = make_view(qtbot, recorder)
    assert view.canvas()._message == OLDER_RECORDER
    assert not view._add.isVisible()


def test_states_events_and_recording_are_drawn_without_asking_the_recorder(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    calls = len(recorder.calls)
    view.set_camera_status("gate", "streaming")
    view.set_camera_recording("gate", "recording")
    view.set_event_cameras({"gate": ("Motion",)})
    assert view.canvas()._tooltip("gate").startswith("Gate: Online, recording")
    assert "gate" in view.canvas()._events
    view.canvas().grab()  # paints every layer
    assert len(recorder.calls) == calls


# -- the window ------------------------------------------------------------


class _FakeClient:
    _endpoint = "unix:/nonexistent/test-floor-plans.sock"
    calls: ClassVar[list[tuple[str, object]]] = []

    def __init__(self, endpoint: str | None = None) -> None:
        pass

    def is_online(self) -> bool:
        return True

    def call(self, method, params=None, **_kwargs):
        _FakeClient.calls.append((method, params))
        if method == "config.get":
            return {
                "version": 3,
                "site_name": "Test Site",
                "wall": {"rows": 2, "cols": 2, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
            }
        if method == "camera.list":
            return []
        if method == "floor_plans.list":
            return {"plans": []}
        if method in ("camera.status_all",):
            return {}
        return {"ok": True}


@pytest.fixture
def win(monkeypatch, qtbot) -> Iterator[Any]:
    from neurowatch.main import MainWindow

    _FakeClient.calls = []
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.dialogs.floor_plan_dialog.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    window = MainWindow()
    qtbot.addWidget(window)
    yield window
    window.close()
    window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def test_the_window_opens_a_camera_from_a_plan_live_on_its_own(win, qtbot) -> None:
    win._cameras = [CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x") for i in range(6)]
    win._refresh_all()
    assert set(win._floor_plans_view._names) == {f"cam-{i}" for i in range(6)}
    demands: list[set[str]] = []
    win._view_lease.set_cameras = lambda ids: demands.append(set(ids))
    win._title_bar.show_tab("floorplans")
    assert win._content_stack.currentWidget() is win._floor_plans_view
    assert demands and demands[-1] == set(), "the plan page decodes nothing"
    qtbot.waitUntil(lambda: not win._floor_plans_view.busy())

    win._floor_plans_view.camera_opened.emit("cam-4")
    assert win._content_stack.currentIndex() == 0
    assert win._wall._solo_camera_id == "cam-4"
    assert win._pre_solo_grid is not None
    # From another camera's solo view, the clicked camera replaces it.
    win._title_bar.show_tab("floorplans")
    win._floor_plans_view.camera_opened.emit("cam-1")
    assert win._wall._solo_camera_id == "cam-1"
    # Escape leaves the camera's own view for the wall, as after a double-click.
    QTest.keyClick(win, Qt.Key.Key_Escape)
    assert win._pre_solo_grid is None and win._wall._solo_camera_id is None
    # A camera the window does not know (removed meanwhile) opens nothing.
    win._title_bar.show_tab("floorplans")
    win._floor_plans_view.camera_opened.emit("gone")
    assert win._content_stack.currentWidget() is win._floor_plans_view


def test_removing_a_camera_takes_it_off_the_plans_shown(win) -> None:
    view = win._floor_plans_view
    view._plans = [
        FloorPlan(
            "p1",
            "Ground",
            10,
            10,
            1,
            [PlanMarker("cam-0", 0.1, 0.1), PlanMarker("cam-1", 0.2, 0.2)],
        )
    ]
    view._current = "p1"
    win._cameras = [CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x") for i in range(2)]
    win._refresh_all()
    view._show_current()
    assert [m.camera_id for m in view.canvas().visible_markers()] == ["cam-0", "cam-1"]
    win._cameras = win._cameras[:1]
    win._refresh_all()
    assert [m.camera_id for m in view.canvas().visible_markers()] == ["cam-0"]


def test_the_tab_is_named_floor_plans(win) -> None:
    from neurowatch.widgets.title_bar import tab_label

    assert tab_label("floorplans") == "Floor plans"
    assert win._title_bar._tab_btns["floorplans"].text() == "Floor plans"
    win._title_bar.set_tab_badge("floorplans", 2)
    assert win._title_bar._tab_btns["floorplans"].text() == "Floor plans"
    assert win._title_bar._tab_btns["floorplans"].badge_text() == "2"


def test_right_click_sets_the_direction_and_takes_a_camera_off(qtbot, monkeypatch) -> None:
    from PySide6.QtWidgets import QMenu

    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    picks = iter(["Right", "Take off this plan"])
    shown: list[list[str]] = []

    class ChoosingMenu(QMenu):
        """Picks the next answer instead of opening (a real menu would wait)."""

        def exec(self, *_args: object) -> None:  # type: ignore[override]
            wanted = next(picks)
            actions = list(self.actions())
            for action in self.actions():
                if action.menu() is not None:
                    actions += action.menu().actions()
            shown.append([a.text() for a in actions])
            next(a for a in actions if a.text() == wanted).trigger()

    monkeypatch.setattr(
        "neurowatch.widgets.floor_plans_view.themed_menu", lambda parent=None: ChoosingMenu(parent)
    )
    QTest.mouseClick(view.canvas(), Qt.MouseButton.RightButton, pos=image_point(view, 0.5, 0.5))
    assert recorder.calls[-1][0] != "floor_plans.update", "no menu outside placing mode"
    view.set_placing(True)
    QTest.mouseClick(view.canvas(), Qt.MouseButton.RightButton, pos=image_point(view, 0.5, 0.5))
    qtbot.waitUntil(lambda: not view.busy())
    assert "No direction" in shown[0] and "Up left" in shown[0]
    assert recorder.plans[0]["markers"][0]["angle"] == 90
    QTest.mouseClick(view.canvas(), Qt.MouseButton.RightButton, pos=image_point(view, 0.5, 0.5))
    qtbot.waitUntil(lambda: not view.busy())
    assert recorder.plans[0]["markers"] == []


def test_activating_a_camera_in_the_list_puts_it_in_the_middle(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground")
    view = make_view(qtbot, recorder)
    view.set_placing(True)
    assert view.choose_camera("yard")
    view._unplaced.itemActivated.emit(view._unplaced.currentItem())
    qtbot.waitUntil(lambda: not view.busy())
    assert recorder.plans[0]["markers"] == [{"camera_id": "yard", "x": 0.5, "y": 0.5}]


def test_changes_made_while_saving_are_sent_after_so_the_newest_is_kept(qtbot) -> None:
    import threading

    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    release = threading.Event()
    in_flight: list[int] = []

    def slow(method: str, params: dict[str, Any]) -> Any:
        if method == "floor_plans.update":
            in_flight.append(1)
            assert len(in_flight) == 1, "one save at a time"
            release.wait(5)
            try:
                return recorder(method, params)
            finally:
                in_flight.pop()
        return recorder(method, params)

    from neurowatch.widgets.floor_plans_view import FloorPlansView

    view = FloorPlansView(rpc=slow, is_admin=lambda: True)
    qtbot.addWidget(view)
    view.set_cameras(CAMERAS)
    view.activate()
    qtbot.waitUntil(lambda: not view.busy())
    view.set_marker_angle("gate", 90)
    view.set_marker_angle("gate", 180)
    view.set_marker_angle("gate", 270)
    release.set()
    qtbot.waitUntil(lambda: not view.busy() and view.status_text() == "Saved")
    updates = [p for m, p in recorder.calls if m == "floor_plans.update"]
    assert [u["markers"][0]["angle"] for u in updates[-2:]] == [90, 270]
    assert recorder.plans[0]["markers"][0]["angle"] == 270
    assert view.current_plan().markers[0].angle == 270


def test_a_large_image_is_kept_smaller_for_showing() -> None:
    from neurowatch.widgets.floor_plans_view import DISPLAY_MAX_SIDE, decode_image

    image = decode_image(png_bytes(DISPLAY_MAX_SIDE * 2, 64))
    assert (image.width(), image.height()) == (DISPLAY_MAX_SIDE, 32)
    assert decode_image(png_bytes(300, 200)).size().toTuple() == (300, 200)
    with pytest.raises(ValueError):
        decode_image(b"not an image")


def test_another_account_signing_in_reads_the_plans_again(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    lists = sum(1 for m, _ in recorder.calls if m == "floor_plans.list")
    view.set_cameras(list(reversed(CAMERAS)))  # the same cameras: nothing to read
    assert sum(1 for m, _ in recorder.calls if m == "floor_plans.list") == lists
    view.set_cameras([("hall", "Hall")])  # a user limited to one camera
    qtbot.waitUntil(lambda: not view.busy())
    assert sum(1 for m, _ in recorder.calls if m == "floor_plans.list") == lists + 1


# -- look ------------------------------------------------------------------


def test_the_legend_counts_the_cameras_on_the_plan_by_state(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add(
        "Ground",
        [{"camera_id": "gate", "x": 0.2, "y": 0.2}, {"camera_id": "hall", "x": 0.4, "y": 0.4}],
    )
    view = make_view(qtbot, recorder)
    assert view._legend.text() == "0 online, 2 not known yet"
    view.set_camera_status("gate", "streaming")
    view.set_camera_status("hall", "error")
    view.set_camera_status("yard", "streaming")  # not on this plan
    assert view._legend.text() == "1 online, 1 offline"


def test_the_page_says_why_there_is_no_plan_and_offers_what_helps(qtbot) -> None:
    recorder = FakeRecorder()
    view = make_view(qtbot, recorder)
    empty = view._empty
    assert view._pages.currentWidget() is empty
    assert empty._title.text() == "No floor plans yet"
    assert empty._button.isVisible()
    viewer = make_view(qtbot, FakeRecorder(), admin=False)
    assert not viewer._empty._button.isVisible()

    broken = {"on": True}

    def rpc(method: str, params: dict[str, Any]) -> Any:
        if broken["on"]:
            raise ConnectionError("recorder not reachable")
        return recorder(method, params)

    recorder.add("Ground")
    view._rpc = rpc
    view.reload()
    qtbot.waitUntil(lambda: not view.busy())
    assert empty._title.text() == "Floor plans could not be loaded"
    broken["on"] = False
    QTest.mouseClick(empty._button, Qt.MouseButton.LeftButton)  # Try again
    qtbot.waitUntil(lambda: not view.busy() and view.canvas().has_image())
    assert view._pages.currentIndex() == 0


def test_the_page_follows_a_theme_change(qtbot) -> None:
    from PySide6.QtWidgets import QApplication

    from neurowatch.theme import COLORS, LIGHT_COLORS, apply_app_theme

    app = QApplication.instance()
    assert isinstance(app, QApplication)
    recorder = FakeRecorder()
    recorder.add("Ground")
    sheet = app.styleSheet()
    try:
        apply_app_theme(app, "dark")
        view = make_view(qtbot, recorder)
        apply_app_theme(app, "light")
        assert view.canvas()._colors == LIGHT_COLORS
        assert LIGHT_COLORS.window in view.styleSheet()
        apply_app_theme(app, "dark")
        assert view.canvas()._colors == COLORS
    finally:
        apply_app_theme(app, "dark")
        app.setStyleSheet(sheet)


def test_every_symbol_is_drawn(qtbot) -> None:
    from neurowatch.widgets.plan_icons import NAMES, plan_pixmap

    for name in NAMES:
        image = plan_pixmap(name, "#ffffff", 24).toImage()
        assert any(
            image.pixelColor(x, y).alpha() > 0
            for x in range(image.width())
            for y in range(image.height())
        ), name


def test_the_dialog_previews_the_image_and_takes_a_dropped_file(qtbot, tmp_path: Path) -> None:
    from neurowatch.dialogs.floor_plan_dialog import FloorPlanDialog

    path = tmp_path / "ground.png"
    path.write_bytes(png_bytes())
    dialog = FloorPlanDialog(FakeRecorder())
    qtbot.addWidget(dialog)
    dialog.show()
    assert dialog._drop.prompt.isVisible()
    dialog._drop.chosen.emit(str(path))
    qtbot.waitUntil(lambda: not dialog._drop.prompt.isVisible())
    assert dialog._file_label.text() == "ground.png"
    assert dialog._save.isEnabled()


# -- zoom, camera size and direction -----------------------------------------


def wheel(canvas, at: QPointF, notches: float) -> None:
    QApplication.sendEvent(
        canvas,
        QWheelEvent(
            at,
            canvas.mapToGlobal(at),
            QPoint(),
            QPoint(0, round(120 * notches)),
            Qt.MouseButton.NoButton,
            Qt.KeyboardModifier.NoModifier,
            Qt.ScrollPhase.NoScrollPhase,
            False,
        ),
    )


def drag(canvas, start: QPointF, end: QPointF, keys=Qt.KeyboardModifier.NoModifier) -> None:
    """Press, move in steps and release, with ``keys`` held."""
    left, none = Qt.MouseButton.LeftButton, Qt.MouseButton.NoButton
    steps = [start + (end - start) * (i / 8) for i in range(1, 9)]
    events = [(QEvent.Type.MouseButtonPress, start, left, left)]
    events += [(QEvent.Type.MouseMove, at, none, left) for at in steps]
    events += [(QEvent.Type.MouseButtonRelease, end, left, none)]
    for kind, at, button, buttons in events:
        QApplication.sendEvent(
            canvas, QMouseEvent(kind, at, canvas.mapToGlobal(at), button, buttons, keys)
        )


def updates(recorder: FakeRecorder) -> list[dict[str, Any]]:
    return [params for method, params in recorder.calls if method == "floor_plans.update"]


def test_the_wheel_zooms_where_the_pointer_is_and_back_to_the_whole_plan(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground")
    canvas = make_view(qtbot, recorder).canvas()
    whole = canvas.image_rect()
    at = QPointF(image_point_of(canvas, 0.3, 0.6))
    before = canvas.fraction_at(at)
    wheel(canvas, at, 6)
    assert canvas.zoom() == pytest.approx(1.0015**720, rel=0.01)
    assert canvas.image_rect().width() == pytest.approx(whole.width() * canvas.zoom())
    assert canvas.fraction_at(at) == pytest.approx(before, abs=0.005)
    wheel(canvas, at, 100)
    assert canvas.zoom() == 8.0
    assert canvas.fraction_at(at) == pytest.approx(before, abs=0.005)
    wheel(canvas, QPointF(40, 40), -200)
    assert canvas.zoom() == 1.0 and canvas.image_rect() == whole


def image_point_of(canvas, x: float, y: float) -> QPointF:
    rect = canvas.image_rect()
    return QPointF(rect.x() + x * rect.width(), rect.y() + y * rect.height())


def test_the_zoom_buttons_stay_clear_of_the_whole_plan(qtbot) -> None:
    recorder = FakeRecorder()
    view = make_view(qtbot, recorder)
    canvas, buttons = view.canvas(), view.canvas()._buttons
    assert not buttons.isVisible(), "no plan, nothing to zoom"
    recorder.add("Ground")
    view.reload()
    qtbot.waitUntil(lambda: not view.busy())
    assert buttons.isVisible() and buttons.level.text() == "100%"
    for size in ((900, 600), (1400, 500), (700, 900)):
        view.resize(*size)
        assert not canvas.image_rect().intersects(QRectF(buttons.geometry())), size
        assert canvas.rect().contains(buttons.geometry()), size
    assert not buttons.farther.isEnabled() and not buttons.whole.isEnabled()
    buttons.closer.click()
    assert buttons.level.text() == "140%" and buttons.whole.isEnabled()
    for _ in range(12):
        buttons.closer.click()
    assert buttons.level.text() == "800%" and not buttons.closer.isEnabled()
    buttons.whole.click()
    assert canvas.zoom() == 1.0


def test_dragging_a_zoomed_plan_moves_it_and_never_past_its_edge(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "yard", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    canvas = view.canvas()
    opened: list[str] = []
    view.camera_opened.connect(opened.append)
    centre = QPointF(canvas.rect().center())
    drag(canvas, centre, centre + QPointF(150, 0))
    assert canvas.image_rect().center().x() == pytest.approx(canvas._area().center().x())

    canvas.zoom_by(4)
    start = canvas.image_rect()
    # Also when the drag starts on a camera: it is looked around, not opened.
    camera = canvas.point_of(canvas.markers()[0])
    drag(canvas, camera, camera + QPointF(-90, 40))
    assert canvas.image_rect().x() == pytest.approx(start.x() - 90, abs=1)
    assert canvas.image_rect().y() == pytest.approx(start.y() + 40, abs=1)
    assert opened == []
    for _ in range(20):
        drag(canvas, centre, centre + QPointF(250, 150))
    area = canvas._area()
    assert canvas.image_rect().left() == pytest.approx(area.left())
    assert canvas.image_rect().top() == pytest.approx(area.top())
    # Moved against the edge, the way back starts at once.
    drag(canvas, centre, centre - QPointF(30, 0))
    assert canvas.image_rect().left() == pytest.approx(area.left() - 30, abs=1)
    assert not updates(recorder)[1:]


def test_cameras_are_placed_moved_and_opened_where_they_are_on_a_zoomed_plan(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground")
    view = make_view(qtbot, recorder)
    canvas = view.canvas()
    view.set_placing(True)
    assert view.choose_camera("hall")
    wheel(canvas, image_point_of(canvas, 0.2, 0.7), 8)
    QTest.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=image_point(view, 0.2, 0.7))
    qtbot.waitUntil(lambda: not view.busy())
    stored = recorder.plans[0]["markers"][0]
    assert (stored["x"], stored["y"]) == pytest.approx((0.2, 0.7), abs=0.003)
    # Dragging the plan while a camera is chosen moves the plan, places none.
    assert view.choose_camera("gate")
    saves, left = len(updates(recorder)), canvas.image_rect().left()
    free = image_point_of(canvas, 0.22, 0.6)
    drag(canvas, free, free - QPointF(60, 0))
    assert canvas.image_rect().left() == pytest.approx(left - 60, abs=1)
    assert len(updates(recorder)) == saves
    drag(canvas, image_point_of(canvas, 0.2, 0.7), image_point_of(canvas, 0.24, 0.66))
    qtbot.waitUntil(lambda: not view.busy())
    stored = recorder.plans[0]["markers"][0]
    assert (stored["x"], stored["y"]) == pytest.approx((0.24, 0.66), abs=0.003)
    view.set_placing(False)
    with qtbot.waitSignal(view.camera_opened) as opened:
        QTest.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=image_point(view, 0.24, 0.66))
    assert opened.args == ["hall"]


def test_the_zoom_stays_while_the_plan_is_read_again_and_another_plan_shows_whole(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground")
    recorder.add("First floor")
    view = make_view(qtbot, recorder)
    canvas = view.canvas()
    wheel(canvas, image_point_of(canvas, 0.8, 0.2), 7)
    zoom, rect = canvas.zoom(), canvas.image_rect()
    view.activate()
    qtbot.waitUntil(lambda: not view.busy())
    assert canvas.zoom() == zoom and canvas.image_rect() == rect
    view._picker.setCurrentIndex(1)
    qtbot.waitUntil(lambda: not view.busy())
    assert canvas.zoom() == 1.0


def test_a_close_look_makes_no_huge_copy_of_the_image(qtbot) -> None:
    from neurowatch.widgets.floor_plans_view import FloorPlanCanvas

    canvas = FloorPlanCanvas()
    qtbot.addWidget(canvas)
    canvas.resize(1000, 700)
    pixmap = QPixmap(4096, 2048)
    pixmap.fill(QColor("#336699"))
    canvas.set_pixmap(pixmap)
    canvas.grab()
    for _ in range(8):
        canvas.zoom_by(1.4)
        shown = canvas.grab().toImage()
        assert shown.pixelColor(500, 350) == QColor("#336699")
    assert canvas.zoom() == 8.0
    kept = [p for p in (canvas._scaled, *canvas._halves) if p is not None]
    assert sum(p.width() * p.height() for p in kept) < 4096 * 2048


def test_each_plan_has_its_own_camera_size_kept_by_the_recorder(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Campus", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    recorder.add("Lobby", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    canvas = view.canvas()
    view.set_placing(True)
    assert (canvas.camera_size(), view._size_text.text()) == (100, "100%")
    before = len(updates(recorder))
    for value in (9, 8, 7, 6, 5):
        view._size.setValue(value)
    assert canvas.camera_size() == 50, "drawn at once"
    # Choosing another plan right away still saves it, once, for its own plan.
    view._picker.setCurrentIndex(1)
    assert (canvas.camera_size(), view._size.value()) == (100, 10)
    view._size.setValue(20)
    qtbot.waitUntil(lambda: len(updates(recorder)) == before + 2 and not view.busy())
    assert [u.get("camera_size") for u in updates(recorder)[before:]] == [50, 200]
    assert [p["camera_size"] for p in recorder.plans] == [50, 200]
    view._picker.setCurrentIndex(0)
    assert (canvas.camera_size(), view._size.value()) == (50, 5)
    view._picker.setCurrentIndex(1)
    assert canvas.camera_size() == 200

    # Another window, also of someone who may not change plans.
    again = make_view(qtbot, recorder, admin=False)
    assert again.canvas().camera_size() == 50
    again._picker.setCurrentIndex(1)
    assert again.canvas().camera_size() == 200
    assert not again._size.isVisible()


def test_size_and_cameras_changed_while_saving_are_both_kept(qtbot) -> None:
    import threading

    recorder = FakeRecorder()
    first = recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    second = recorder.add("First", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    release = threading.Event()

    def slow(method: str, params: dict[str, Any]) -> Any:
        if method == "floor_plans.update":
            release.wait(5)
        return recorder(method, params)

    from neurowatch.widgets.floor_plans_view import FloorPlansView

    view = FloorPlansView(rpc=slow, is_admin=lambda: True)
    qtbot.addWidget(view)
    view.set_cameras(CAMERAS)
    view.activate()
    qtbot.waitUntil(lambda: not view.busy())
    view.set_marker_angle("gate", 10)
    view.set_marker_angle("gate", 20)
    view._size.setValue(15)
    view._picker.setCurrentIndex(1)
    view.set_marker_angle("gate", 30)
    release.set()
    qtbot.waitUntil(lambda: not view.busy() and view.status_text() == "Saved")
    stored = {p["id"]: p for p in recorder.plans}
    assert stored[first]["markers"][0]["angle"] == 20 and stored[first]["camera_size"] == 150
    assert stored[second]["markers"][0]["angle"] == 30 and "camera_size" not in stored[second]


def test_an_older_recorder_that_cannot_keep_a_size_is_named(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.keeps_sizes = False
    recorder.add("Ground")
    view = make_view(qtbot, recorder)
    view._size.setValue(20)
    qtbot.waitUntil(lambda: view.status_text() == SIZE_NOT_KEPT)
    assert view.canvas().camera_size() == 100 and view._size.value() == 10


def test_an_older_recorder_keeping_the_size_it_had_is_not_called_saved(qtbot) -> None:
    """A size a newer recorder stored stays in the plan's file, so an older
    recorder's answer has that one, not the one just chosen."""
    recorder = FakeRecorder()
    recorder.keeps_sizes = False
    recorder.add("Ground")
    recorder.plans[0]["camera_size"] = 50
    view = make_view(qtbot, recorder)
    view._size.setValue(20)
    qtbot.waitUntil(lambda: view.status_text() == SIZE_NOT_KEPT)
    assert view.canvas().camera_size() == 50 and view._size.value() == 5


def test_the_camera_size_changes_what_is_drawn_and_what_a_click_hits(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    canvas = make_view(qtbot, recorder).canvas()
    centre = canvas.point_of(canvas.markers()[0])
    plan = QColor("#dddddd")

    def drawn(away: float) -> bool:
        at = (centre - QPointF(away, 0)).toPoint()
        return canvas.grab().toImage().pixelColor(at) != plan

    for size, inside, outside in ((50, 6, 12), (100, 12, 20), (300, 40, 52)):
        canvas.set_camera_size(size)
        assert drawn(inside) and not drawn(outside), size
        assert canvas.marker_at(centre - QPointF(inside, 0)) == "gate"
        assert canvas.marker_at(centre - QPointF(outside + 4, 0)) is None
    # The plan grows under the cameras; they do not.
    canvas.set_camera_size(100)
    canvas.zoom_by(5)
    centre = canvas.point_of(canvas.markers()[0])
    assert drawn(12) and not drawn(20)


def test_a_camera_shows_two_lines_around_the_way_it_faces(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5, "angle": 90}])
    canvas = make_view(qtbot, recorder).canvas()
    canvas.set_status("gate", "streaming")
    green = QColor(active_colors().success)

    def colour(angle: float, away: float) -> QColor:
        turn = math.radians(angle)
        at = canvas.point_of(canvas.markers()[0])
        at += QPointF(math.sin(turn), -math.cos(turn)) * away
        image = canvas.grab().toImage()
        return image.pixelColor(int(at.x()), int(at.y()))

    def near(a: QColor, b: QColor) -> bool:
        return all(
            abs(x - y) < 40
            for x, y in zip(a.getRgb()[:3], b.getRgb()[:3], strict=True)  # type: ignore[index]
        )

    for zoom in (1, 3):
        canvas.show_whole_plan()
        canvas.zoom_by(zoom)
        reach = 70 * zoom
        assert near(colour(60, reach), green) and near(colour(120, reach), green)
        assert not near(colour(90, reach), green), "tinted, not a line"
        assert colour(270, reach) == QColor("#dddddd") == colour(90, 84 * zoom)


def test_dragging_the_handle_turns_the_camera_and_saves_once(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    canvas = view.canvas()
    centre = canvas.point_of(canvas.markers()[0])
    QTest.mouseClick(canvas, Qt.MouseButton.RightButton, pos=centre.toPoint())
    assert canvas.handle() is None, "only while placing cameras"
    view.set_placing(True)
    assert canvas.handle() is None
    centre = canvas.point_of(canvas.markers()[0])  # the list beside it took room
    QTest.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=centre.toPoint())
    assert canvas.selected() == "gate"
    before = len(updates(recorder))
    spot = canvas.handle()[0]
    QTest.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=spot.toPoint())
    assert len(updates(recorder)) == before, "a click on the handle changes nothing"
    drag(canvas, spot, centre + QPointF(80, 60))
    qtbot.waitUntil(lambda: not view.busy())
    angle = round(math.degrees(math.atan2(80, -60)))
    sent = updates(recorder)[before:]
    assert [u["markers"] for u in sent] == [
        [{"camera_id": "gate", "x": 0.5, "y": 0.5, "angle": angle}]
    ]
    # The handle is where the camera faces now; Shift turns in steps of 15.
    away = canvas.handle()[0] - centre
    assert math.degrees(math.atan2(away.x(), -away.y())) == pytest.approx(angle, abs=0.5)
    shift = Qt.KeyboardModifier.ShiftModifier
    drag(canvas, canvas.handle()[0], centre + QPointF(-100, 8), shift)
    qtbot.waitUntil(lambda: not view.busy())
    assert recorder.plans[0]["markers"][0]["angle"] == 270
    view.set_placing(False)
    assert canvas.handle() is None


def test_a_status_message_never_widens_the_window_or_moves_the_plan(qtbot) -> None:
    """Regression (2026-12-20): "Saved" widened a window with little room to
    spare, so the plan moved under the pointer after every change."""

    def settle() -> None:
        # A new size hint reaches the window one parent at a time.
        for _ in range(10):
            QApplication.processEvents()

    recorder = FakeRecorder()
    recorder.add("Ground", [{"camera_id": "gate", "x": 0.5, "y": 0.5}])
    view = make_view(qtbot, recorder)
    view.set_placing(True)
    settle()
    view.resize(view.minimumSizeHint())
    settle()
    size, plan = view.size(), view.canvas().image_rect()
    for text in ("Saving…", "Saved", "Not saved: " + "the recorder's disk is full " * 8):
        view._set_status(text)
        settle()
        assert (view.size(), view.canvas().image_rect()) == (size, plan), text
        assert view.status_text() == text
    assert view._status.text() != text and view._status.toolTip() == text
    view.resize(4000, 700)
    settle()
    assert view._status.text() == text and view._status.toolTip() == ""


def test_a_camera_at_the_edge_can_be_turned(qtbot) -> None:
    from neurowatch.widgets.floor_plans_view import HANDLE_RADIUS

    recorder = FakeRecorder()
    recorder.add("Ground")
    view = make_view(qtbot, recorder)
    canvas = view.canvas()
    view.set_placing(True)
    inside = QRectF(canvas.rect()).adjusted(1, 1, -1, -1)
    for x, y in ((0, 0), (1, 0), (0, 1), (1, 1), (0.5, 0)):
        for angle in (None, 0, 45, 135, 180, 225, 315):
            canvas.set_markers([PlanMarker("gate", x, y, angle)])
            canvas.select("gate")
            # As close as the plan's corner gets to the window's.
            canvas.zoom_by(8, image_point_of(canvas, x, y))
            spot, offset = canvas.handle()
            around = QRectF(0, 0, HANDLE_RADIUS * 2, HANDLE_RADIUS * 2)
            around.moveCenter(spot)
            assert inside.intersected(around).width() > HANDLE_RADIUS, (x, y, angle)
            centre = canvas.point_of(canvas.markers()[0])
            turned: list[int] = []
            canvas.marker_turned.connect(lambda _id, a, got=turned: got.append(a))
            goal = math.radians((angle or 0) + offset + 20)
            drag(canvas, spot, centre + QPointF(math.sin(goal), -math.cos(goal)) * 60)
            assert turned[0] == pytest.approx(((angle or 0) + 20) % 360, abs=1)
            canvas.show_whole_plan()


def test_a_newly_placed_camera_can_be_turned_at_once(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground")
    view = make_view(qtbot, recorder)
    view.set_placing(True)
    assert view.choose_camera("hall")
    QTest.mouseClick(view.canvas(), Qt.MouseButton.LeftButton, pos=image_point(view, 0.4, 0.5))
    qtbot.waitUntil(lambda: not view.busy())
    assert view.canvas().selected() == "hall" and view.canvas().handle() is not None


def test_a_camera_outside_the_zoomed_part_leaves_no_name_at_the_edge(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.add("Ground")
    canvas = make_view(qtbot, recorder).canvas()
    canvas.zoom_by(8, image_point_of(canvas, 0.1, 0.5))
    empty = canvas.grab().toImage()
    canvas.set_markers([PlanMarker("gate", 0.9, 0.5), PlanMarker("hall", 0.6, 0.9)])
    assert canvas.grab().toImage() == empty


def test_many_cameras_changing_state_draw_each_icon_once(qtbot, monkeypatch) -> None:
    """64 cameras connecting at startup drew 64 x 64 icons and froze the window
    for over a second, with the page not even shown."""
    from neurowatch.widgets import floor_plans_view

    recorder = FakeRecorder()
    recorder.add("Ground")
    view = make_view(qtbot, recorder)
    view.set_cameras([(f"c{i}", f"Camera {i}") for i in range(64)])
    drawn: list[tuple[str, str]] = []
    real = floor_plans_view.plan_icon

    def counted(name: str, color: str, **kwargs: Any) -> Any:
        drawn.append((name, color))
        return real(name, color, **kwargs)

    monkeypatch.setattr(floor_plans_view, "plan_icon", counted)
    for status in ("connecting", "streaming", "error", "streaming"):
        for i in range(64):
            view.set_camera_status(f"c{i}", status)
    assert len(drawn) == len(set(drawn)) <= 4
    tips = {view._unplaced.item(row).toolTip() for row in range(view._unplaced.count())}
    assert len(tips) == view._unplaced.count() == 64
    view.set_camera_status("c3", "error")
    changed = [view._unplaced.item(row).toolTip() for row in range(64)]
    assert len(set(changed) - tips) == 1, "only that camera's row"
