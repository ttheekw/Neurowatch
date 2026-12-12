"""Floor plans: the tab, its dialog and the window's live view from a marker.

The recorder is a small in-memory stand-in (``FakeRecorder``) that keeps
plans the way ``floor_plans.*`` does; the recorder's own checks are tested in
Rust (``crates/nw-backend/src/floor_plans.rs``).
"""

from __future__ import annotations

import base64
import copy
import uuid
from collections.abc import Iterator
from pathlib import Path
from typing import Any, ClassVar

import pytest
from PySide6.QtCore import QBuffer, QEvent, QIODevice, QPoint, QPointF, Qt
from PySide6.QtGui import QColor, QImage
from PySide6.QtTest import QTest
from PySide6.QtWidgets import QApplication

from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.camera import CameraConfig
from neurowatch.models.floor_plans import (
    MAX_IMAGE_BYTES,
    OLDER_RECORDER,
    FloorPlan,
    PlanMarker,
    check_image_file,
    check_name,
    marker_state,
    markers_params,
    plans_from_result,
)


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
    assert win._title_bar._tab_btns["floorplans"].text() == "Floor plans (2)"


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
