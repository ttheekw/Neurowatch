"""Privacy masks: the camera setting, its checks, and drawing them."""

from PySide6.QtCore import QPoint, QPointF, Qt

from neurowatch.models.camera import CameraConfig
from neurowatch.models.privacy import (
    MAX_MASKS,
    corners,
    mask_problem,
    masks_problem,
    rect_mask,
    valid_masks,
)

RECT = {"shape": "rect", "points": [[0.5, 0.0], [1.0, 0.5]]}
TRIANGLE = {"name": "Footpath", "shape": "polygon", "points": [[0.0, 0.5], [0.5, 0.5], [0.25, 1.0]]}


def _camera(**extra):
    return CameraConfig.from_dict(
        {"id": "cam", "name": "Yard", "url": "rtsp://example.invalid/1", **extra}
    )


def test_masks_are_sent_only_once_edited():
    camera = _camera(privacy_masks=[RECT, TRIANGLE])
    assert camera.privacy_masks == [RECT, TRIANGLE]
    # A copy of the camera never undoes masks it did not touch.
    assert "privacy_masks" not in camera.to_dict()
    assert "privacy_masks_edited" not in camera.to_dict()
    assert _camera().privacy_masks == []
    camera.privacy_masks = []
    camera.privacy_masks_edited = True
    assert camera.to_dict()["privacy_masks"] == [], "clearing them is sent"


def test_masks_are_checked_as_the_recorder_checks_them():
    assert mask_problem(RECT) is None and mask_problem(TRIANGLE) is None
    assert "inside the picture" in mask_problem({"shape": "rect", "points": [[0, 0], [1.2, 1]]})
    assert "a width and a height" in mask_problem({"shape": "rect", "points": [[0.2, 0], [0.2, 1]]})
    assert "three points" in mask_problem({"shape": "polygon", "points": [[0, 0], [1, 1]]})
    assert "cover an area" in mask_problem(
        {"shape": "polygon", "points": [[0, 0], [0.5, 0.5], [1, 1]]}
    )
    assert "rectangle or a polygon" in mask_problem({"shape": "circle", "points": []})
    assert masks_problem([RECT] * MAX_MASKS) is None
    assert "at most 32" in masks_problem([RECT] * (MAX_MASKS + 1))
    assert masks_problem([RECT, {"shape": "rect", "points": [[0, 0]]}]).startswith(
        "privacy mask 2:"
    )


def test_a_dragged_rectangle_is_stored_corner_to_corner_and_a_click_is_not_one():
    assert rect_mask((0.8, 0.6), (0.2, 0.1)) == {
        "shape": "rect",
        "points": [[0.2, 0.1], [0.8, 0.6]],
    }
    assert rect_mask((0.5, 0.5), (0.501, 0.9)) is None
    assert rect_mask((-1, -1), (2, 0.5))["points"] == [[0.0, 0.0], [1.0, 0.5]]
    assert corners(RECT) == [(0.5, 0.0), (1.0, 0.0), (1.0, 0.5), (0.5, 0.5)]
    assert valid_masks("nonsense") == []
    assert valid_masks([RECT, {"shape": "blob"}, 3]) == [RECT]


def _at(canvas, x, y):
    rect = canvas.image_rect()
    return QPoint(round(rect.left() + x * rect.width()), round(rect.top() + y * rect.height()))


def test_drawing_a_rectangle_and_a_polygon_then_removing_and_clearing(qtbot):
    from neurowatch.widgets.privacy_mask_editor import POLYGON, PrivacyMaskEditor

    editor = PrivacyMaskEditor([], camera_id=None)
    qtbot.addWidget(editor)
    editor.resize(900, 500)
    editor.show()
    canvas = editor.canvas
    # Rectangle: drag.
    qtbot.mousePress(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, 0.1, 0.1))
    qtbot.mouseMove(canvas, _at(canvas, 0.4, 0.5))
    qtbot.mouseRelease(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, 0.4, 0.5))
    masks = editor.masks()
    assert len(masks) == 1 and masks[0]["shape"] == "rect"
    (x0, y0), (x1, y1) = masks[0]["points"]
    assert all(abs(a - b) < 0.01 for a, b in [(x0, 0.1), (y0, 0.1), (x1, 0.4), (y1, 0.5)])
    # Polygon: click corners, then the first one again.
    editor.mode.set_value(POLYGON)
    assert editor.finish_button.isVisible() and not editor.finish_button.isEnabled()
    for x, y in [(0.6, 0.2), (0.9, 0.2), (0.9, 0.8)]:
        qtbot.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, x, y))
    assert editor.drawing() and editor.finish_button.isEnabled()
    qtbot.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, 0.6, 0.2))
    assert not editor.drawing()
    assert [m["shape"] for m in editor.masks()] == ["rect", "polygon"]
    assert len(editor.masks()[1]["points"]) == 3
    assert editor.picker.count() == 2 and "Polygon, 3 corners" in editor.picker.item(1).text()
    # Right-click drops the last corner; Escape drops the polygon.
    qtbot.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, 0.2, 0.7))
    qtbot.mouseClick(canvas, Qt.MouseButton.RightButton, pos=_at(canvas, 0.5, 0.5))
    assert not canvas.pending
    qtbot.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, 0.2, 0.7))
    qtbot.keyClick(canvas, Qt.Key.Key_Escape)
    assert not canvas.pending and len(editor.masks()) == 2
    # Remove the selected (the polygon), then clear the rest.
    editor.remove_button.click()
    assert [m["shape"] for m in editor.masks()] == ["rect"]
    assert editor.edited()
    editor.clear_button.click()
    assert editor.masks() == [] and not editor.clear_button.isEnabled()
    assert not editor.edited(), "back to what it was given"


def test_masks_are_not_editable_without_the_administrator_role(qtbot):
    from neurowatch.widgets.privacy_mask_editor import PrivacyMaskEditor

    editor = PrivacyMaskEditor([RECT], camera_id="cam", editable=False)
    qtbot.addWidget(editor)
    editor.resize(900, 500)
    editor.show()
    qtbot.mousePress(editor.canvas, Qt.MouseButton.LeftButton, pos=_at(editor.canvas, 0.1, 0.6))
    qtbot.mouseRelease(editor.canvas, Qt.MouseButton.LeftButton, pos=_at(editor.canvas, 0.4, 0.9))
    assert editor.masks() == [RECT]
    assert not editor.remove_button.isEnabled() and not editor.clear_button.isEnabled()
    assert not editor.canvas.isEnabled()
    assert not editor.tip.isVisible(), "the tip is for those who may draw masks"


def test_the_editor_recommends_the_cameras_own_masking_first(qtbot):
    from neurowatch.widgets.privacy_mask_editor import PrivacyMaskEditor

    editor = PrivacyMaskEditor([], camera_id="cam")
    qtbot.addWidget(editor)
    editor.resize(900, 500)
    editor.show()
    assert editor.tip.isVisible()
    text = editor.tip.text()
    assert "camera has its own privacy masking" in text
    assert "decode and re-encode" in text
    # Below the picture, so the drawing area keeps its space.
    assert editor.tip.geometry().top() >= editor.canvas.geometry().bottom()
    assert editor.canvas.height() > 300


def test_the_camera_dialog_saves_masks_only_when_changed(qtbot, monkeypatch):
    import neurowatch.dialogs.camera_dialog as module

    monkeypatch.setattr(module.PrivacyMaskEditor, "load_snapshot", lambda self: None)
    dialog = module.AddEditCameraDialog(camera=_camera(privacy_masks=[RECT]))
    qtbot.addWidget(dialog)
    tabs = [dialog._tabs.tabText(i) for i in range(dialog._tabs.count())]
    assert tabs[-3:] == ["Privacy", "Plugins && Events", "Decoding"]
    dialog._tabs.setCurrentIndex(tabs.index("Privacy"))
    assert dialog._test_panel.isHidden(), "no connection test beside a settings page"
    untouched = dialog.get_config()
    assert untouched.privacy_masks == [RECT] and "privacy_masks" not in untouched.to_dict()
    dialog._privacy.canvas.add_mask(TRIANGLE)
    edited = dialog.get_config().to_dict()
    assert edited["privacy_masks"] == [RECT, TRIANGLE]


def test_an_unfinished_polygon_or_a_bad_mask_keeps_the_dialog_open(qtbot, monkeypatch):
    import neurowatch.dialogs.camera_dialog as module

    monkeypatch.setattr(module.PrivacyMaskEditor, "load_snapshot", lambda self: None)
    dialog = module.AddEditCameraDialog(camera=_camera())
    qtbot.addWidget(dialog)
    dialog._privacy.canvas.pending = [[0.1, 0.1], [0.2, 0.1]]
    dialog._on_accept()
    assert dialog.result() != dialog.DialogCode.Accepted
    assert dialog._tabs.currentWidget() is dialog._privacy_scroll
    assert "Finish the polygon" in dialog._privacy_status.text()
    dialog._privacy.canvas.cancel_drawing()
    dialog._privacy.canvas.add_mask({"shape": "polygon", "points": [[0, 0], [0.5, 0.5], [1, 1]]})
    dialog._on_accept()
    assert dialog.result() != dialog.DialogCode.Accepted
    assert "cover an area" in dialog._privacy_status.text()


def test_the_dialog_locks_masks_for_a_user_who_is_not_an_administrator(qtbot, monkeypatch):
    import neurowatch.dialogs.camera_dialog as module

    monkeypatch.setattr(module, "may", lambda role: role != "admin")
    monkeypatch.setattr(module.PrivacyMaskEditor, "load_snapshot", lambda self: None)
    dialog = module.AddEditCameraDialog(camera=_camera(privacy_masks=[RECT]))
    qtbot.addWidget(dialog)
    assert not dialog._privacy.canvas.isEnabled()
    assert not dialog._privacy.clear_button.isEnabled()


def test_the_canvas_keeps_the_pictures_aspect_and_maps_points_into_it(qtbot):
    from PySide6.QtGui import QPixmap

    from neurowatch.widgets.privacy_mask_editor import PrivacyMaskCanvas

    canvas = PrivacyMaskCanvas()
    qtbot.addWidget(canvas)
    canvas.resize(800, 300)
    blank = canvas.image_rect()
    assert abs(blank.width() / blank.height() - 16 / 9) < 0.01, "16:9 without a picture"
    picture = QPixmap(400, 300)
    picture.fill(Qt.GlobalColor.white)
    canvas.set_snapshot(picture)
    rect = canvas.image_rect()
    assert abs(rect.width() / rect.height() - 4 / 3) < 0.01, "the picture's own shape"
    assert canvas.image_point(QPointF(rect.left(), rect.top())) == [0.0, 0.0]
    assert canvas.image_point(QPointF(rect.right() + 50, rect.bottom())) == [1.0, 1.0]


def test_a_polygon_that_crosses_itself_may_be_saved():
    # A symmetric bow tie: its halves cancel out in a signed area, but the
    # recorder masks both.
    bow_tie = {"shape": "polygon", "points": [[0, 0], [1, 1], [1, 0], [0, 1]]}
    assert mask_problem(bow_tie) is None
    assert "cover an area" in mask_problem({"shape": "polygon", "points": [[0.2, 0.2]] * 4})


def test_the_camera_picture_is_found_between_the_snapshots_black_bars():
    from neurowatch.models.privacy import picture_area

    assert picture_area(640, 360, 4 / 3) == (80, 0, 480, 360)
    assert picture_area(640, 360, 16 / 9) == (0, 0, 640, 360)
    assert picture_area(640, 360, 2.0) == (0, 20, 640, 320)
    for unknown in (None, 0, -1.0, float("nan"), True, "4:3"):
        assert picture_area(640, 360, unknown) == (0, 0, 640, 360)


def test_masks_are_drawn_on_a_4_3_camera_picture_not_on_its_bars(qtbot):
    """A 4:3 camera's snapshot is 16:9 with black bars left and right. A mask
    dragged to the right edge of the picture reaches the right edge of the
    camera's picture (x = 1), not three quarters of the way across."""
    import base64

    from PySide6.QtCore import QBuffer, QByteArray, QIODevice
    from PySide6.QtGui import QColor, QPainter, QPixmap

    from neurowatch.widgets.privacy_mask_editor import PrivacyMaskEditor

    snapshot = QPixmap(640, 360)
    snapshot.fill(QColor("black"))
    painter = QPainter(snapshot)
    painter.fillRect(80, 0, 480, 360, QColor("white"))
    painter.end()
    data = QByteArray()
    buffer = QBuffer(data)
    buffer.open(QIODevice.OpenModeFlag.WriteOnly)
    snapshot.save(buffer, "JPG")
    reply = {"jpeg_b64": base64.b64encode(bytes(data.data())).decode(), "aspect": 4 / 3}

    editor = PrivacyMaskEditor([], camera_id=None)
    qtbot.addWidget(editor)
    editor.resize(900, 500)
    editor.show()
    editor._snapshots._done(reply)
    canvas = editor.canvas
    rect = canvas.image_rect()
    assert abs(rect.width() / rect.height() - 4 / 3) < 0.01
    qtbot.mousePress(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, 0.75, 0.25))
    qtbot.mouseMove(canvas, _at(canvas, 1.0, 0.75))
    qtbot.mouseRelease(canvas, Qt.MouseButton.LeftButton, pos=_at(canvas, 1.0, 0.75))
    (x0, _), (x1, _) = editor.masks()[0]["points"]
    assert abs(x0 - 0.75) < 0.01 and abs(x1 - 1.0) < 0.001
