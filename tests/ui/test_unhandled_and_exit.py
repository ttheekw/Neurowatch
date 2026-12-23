"""Errors that once went unseen: a recorded drawing's tile, a reader left
running at exit, and errors in Qt slots missing from the log."""

from __future__ import annotations

import time

from neurowatch.models.analytics import Drawing
from neurowatch.models.drawing_history import DrawingWindow

def test_a_tile_shows_recorded_drawings_until_playback_takes_them_off(qtbot) -> None:
    from neurowatch.widgets.cell_widget import CellWidget

    record = {
        "id": 1,
        "camera_id": "c1",
        "plugin": "p",
        "layer": "l",
        "time_us": 1_000_000,
        "ttl_ms": 500,
        "on_wall": True,
        "items": [{"type": "box", "rect": [0.1, 0.1, 0.2, 0.2], "label": "Car"}],
    }
    window = DrawingWindow(("c1",), 0, 9000, {"c1": [record]})
    cell = CellWidget()
    qtbot.addWidget(cell)
    cell.set_drawings(window.at("c1", 1100))
    assert cell.drawings
    assert not cell._drawings_expiry.isActive(), "nothing to wait for"
    cell.set_drawings(window.at("c1", 1600))
    assert not cell.drawings

    # Beside a live drawing, only the live one runs out by the clock.
    live = Drawing("c1", "p", "live", ({"type": "box"},), time.monotonic() + 0.05)
    recorded = window.at("c1", 1100)
    cell.set_drawings([*recorded, live])
    qtbot.waitUntil(lambda: cell.drawings == recorded, timeout=1000)
