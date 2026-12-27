from __future__ import annotations

from types import SimpleNamespace

from PySide6.QtCore import QPoint, Qt
from PySide6.QtGui import QPixmap

from neurowatch.models.camera import CameraConfig
from neurowatch.widgets import motion_area_search, playback_view


def test_rectangle_uses_picture_coordinates_and_clamps_to_picture(qtbot):
    canvas = motion_area_search.AreaPicture()
    qtbot.addWidget(canvas)
    canvas.resize(400, 400)
    canvas.set_picture(QPixmap(320, 180), 16 / 9)
    qtbot.mousePress(canvas, Qt.MouseButton.LeftButton, pos=QPoint(100, 100))
    qtbot.mouseRelease(canvas, Qt.MouseButton.LeftButton, pos=QPoint(500, 350))
    area = canvas.selection()
    assert area is not None
    assert area["left"] == 0.25
    assert area["right"] == area["bottom"] == 1
    assert 0 < area["top"] < 0.1


def test_search_dialog_opens_from_playback_and_reviews_a_result(qtbot, monkeypatch):
    class Client:
        endpoint = "unix:/tmp/test.sock"

    camera = CameraConfig(id="cam", name="USB camera", url="v4l2:///dev/video0")
    view = playback_view.PlaybackView(Client(), [camera])
    qtbot.addWidget(view)
    moments = []
    monkeypatch.setattr(
        view, "show_moment", lambda camera, timestamp: moments.append((camera, timestamp))
    )
    view._search_area_btn.click()
    dialog = view._area_search
    assert dialog is not None
    assert dialog.camera.currentData() == "cam"
    assert not dialog.search.isEnabled()
    dialog._preview = False
    dialog._done(
        {
            "state": "complete",
            "hits": [{"start_ms": 1000, "end_ms": 1500}],
            "skipped_files": 0,
            "sampled_frames": 2,
        }
    )
    assert dialog.results.count() == 1
    dialog.review.click()
    assert moments == [("cam", 1000)]
    dialog.close()
    assert view._area_search is None


def test_worker_passes_range_area_and_cancels_the_same_job(monkeypatch):
    calls = []

    class Client:
        def __init__(self, endpoint):
            assert endpoint == "unix:/tmp/test.sock"

        def call(self, method, params):
            calls.append((method, params))
            if method.endswith("_start"):
                return {"job_id": "job"}
            return {"state": "cancelled", "progress": 10}

    monkeypatch.setattr(motion_area_search, "SyncIpcClient", Client)
    params = {
        "camera_id": "cam",
        "start_ms": 1000,
        "end_ms": 2000,
        "area": {"left": 0.2, "top": 0.3, "right": 0.5, "bottom": 0.7},
    }
    worker = motion_area_search.SearchWorker("unix:/tmp/test.sock", params)
    monkeypatch.setattr(worker, "isInterruptionRequested", lambda: True)
    results = []
    worker.done.connect(results.append)
    worker.run()
    assert calls == [
        ("playback.motion_search_start", params),
        ("playback.motion_search_cancel", {"camera_id": "cam", "job_id": "job"}),
        ("playback.motion_search_status", {"camera_id": "cam", "job_id": "job"}),
    ]
    assert results == [{"state": "cancelled", "progress": 10}]


def test_a_privacy_mask_change_discards_the_drawing_dialog(qtbot):
    class Client:
        endpoint = "unix:/tmp/test.sock"

    camera = CameraConfig(id="cam", name="Gate", url="rtsp://camera/stream")
    view = playback_view.PlaybackView(Client(), [camera])
    qtbot.addWidget(view)
    view._search_area_btn.click()
    assert view._area_search is not None
    camera.privacy_masks = [{"shape": "rect", "points": [[0, 0], [0.5, 0.5]]}]
    view.refresh_camera_list([camera])
    assert view._area_search is None


def test_dialog_loads_a_recorded_still_and_searches_the_drawn_range(qtbot, monkeypatch):
    import base64

    calls = []
    picture = base64.b64encode(b"P5\n4 3\n255\n" + bytes([64] * 12)).decode()
    start_ms = 1_750_000_020_000  # minute-aligned
    end_ms = start_ms + 60_000

    class Client:
        def __init__(self, endpoint):
            assert endpoint == "unix:/tmp/test.sock"

        def call(self, method, params):
            if method.endswith("_start"):
                calls.append(params)
                return {"job_id": "search" if "area" in params else "preview"}
            if params["job_id"] == "preview":
                return {
                    "state": "complete",
                    "progress": 100,
                    "picture_b64": picture,
                    "picture_at_ms": start_ms,
                    "aspect": 4 / 3,
                }
            return {
                "state": "complete",
                "progress": 100,
                "sampled_frames": 12,
                "hits": [{"start_ms": start_ms + 500, "end_ms": start_ms + 1000}],
            }

    monkeypatch.setattr(motion_area_search, "SyncIpcClient", Client)
    dialog = motion_area_search.MotionAreaSearch(
        "unix:/tmp/test.sock",
        [CameraConfig(id="cam", name="Gate", url="rtsp://camera/stream")],
        "cam",
        start_ms,
        end_ms,
    )
    qtbot.addWidget(dialog)
    dialog.show()
    dialog.load_picture.click()
    qtbot.waitUntil(lambda: not dialog.canvas.picture.isNull())
    rect = dialog.canvas.picture_rect()
    first = QPoint(round(rect.left() + rect.width() / 4), round(rect.top() + rect.height() / 4))
    last = QPoint(round(rect.left() + rect.width() / 2), round(rect.top() + rect.height() / 2))
    qtbot.mousePress(dialog.canvas, Qt.MouseButton.LeftButton, pos=first)
    qtbot.mouseRelease(dialog.canvas, Qt.MouseButton.LeftButton, pos=last)
    assert dialog.search.isEnabled()
    selected = dialog.canvas.selection()
    dialog.search.click()
    qtbot.waitUntil(lambda: dialog.results.count() == 1)
    assert calls == [
        {"camera_id": "cam", "start_ms": start_ms, "end_ms": end_ms},
        {"camera_id": "cam", "start_ms": start_ms, "end_ms": end_ms, "area": selected},
    ]
    assert dialog.progress.value() == 100
    assert dialog.results.currentItem().data(Qt.ItemDataRole.UserRole) == start_ms + 500
    dialog.close()


def _dialog(qtbot) -> motion_area_search.MotionAreaSearch:
    dialog = motion_area_search.MotionAreaSearch(
        "unix:/tmp/test.sock",
        [CameraConfig(id="cam", name="Gate", url="rtsp://camera/stream")],
        "cam",
        1_750_000_020_000,
        1_750_003_620_000,
    )
    qtbot.addWidget(dialog)
    return dialog


def test_it_opens_at_its_own_size_where_windows_cannot_be_placed(qtbot, monkeypatch):
    """On Wayland a plain resize() changed the window over the screen, not the card."""
    from neurowatch.widgets import window_chrome

    monkeypatch.setattr(window_chrome, "positions_windows", lambda: False)
    dialog = _dialog(qtbot)
    dialog.show()
    overlay = window_chrome.card_overlay(dialog)
    assert overlay is not None
    assert overlay._shell.size() == motion_area_search._OPENING_SIZE


def test_progress_and_cancel_show_only_while_it_works(qtbot):
    dialog = _dialog(qtbot)
    dialog.show()
    assert not dialog.progress.isVisible() and not dialog.cancel.isVisible()
    assert not dialog.progress.isTextVisible(), "a thin bar cuts the text off"
    before = dialog.canvas.geometry()
    dialog._worker = SimpleNamespace(isInterruptionRequested=lambda: False)
    dialog._update_controls()
    assert dialog.progress.isVisible() and dialog.cancel.isVisible()
    assert dialog.canvas.geometry() == before, "nothing moves"
    dialog._worker = None
    dialog._done({"state": "complete", "hits": [], "sampled_frames": 9})
    assert not dialog.progress.isVisible()
    assert dialog.status.text() == "No changes found in this area."


def test_results_name_the_day_only_over_several_days(qtbot):
    dialog = _dialog(qtbot)
    hit = {"start_ms": 1_750_000_081_250, "end_ms": 1_750_000_083_000}
    found = {"state": "complete", "hits": [hit], "sampled_frames": 9}
    dialog._done(found)
    item = dialog.results.item(0)
    assert item.text().count(":") == 4 and "." not in item.text() and "-" not in item.text()
    assert ".250" in item.toolTip()
    dialog.end.setDateTime(dialog.end.dateTime().addDays(1))
    dialog._done(found)
    assert "-" in dialog.results.item(0).text()
