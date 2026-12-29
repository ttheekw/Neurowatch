"""The Smart page: smart streams listed, added, changed and removed, apart from
the other combined streams. The recorder is the Restreaming tests' stand-in."""

from __future__ import annotations

from collections.abc import Callable, Iterator
from typing import Any

import pytest
from PySide6.QtGui import QGuiApplication
from test_restream_page import FakeRecorder, _stream
from test_wall_layouts_window import layouts_file, make_win, messages, win  # noqa: F401

from neurowatch.dialogs.combined_stream_dialog import CombinedStreamDialog
from neurowatch.widgets import restream_page, smart_page
from neurowatch.widgets.smart_page import SmartPage


@pytest.fixture
def recorder() -> FakeRecorder:
    return FakeRecorder()


@pytest.fixture
def open_page(qtbot, recorder) -> Iterator[Callable[..., SmartPage]]:
    pages: list[SmartPage] = []

    def make(*, admin: bool = True) -> SmartPage:
        page = SmartPage(rpc=recorder, can_edit=lambda: admin)
        page._timer.setInterval(600_000)
        qtbot.addWidget(page)
        page.resize(900, 700)
        page.show()
        pages.append(page)
        assert recorder.calls == [], "nothing is read until it opens"
        page.activate()
        qtbot.waitUntil(lambda: not page.busy())
        return page

    yield make
    for page in pages:
        page.shutdown()
    qtbot.waitUntil(lambda: not restream_page._LIVE_WORKERS, timeout=6000)


def _dialogs(monkeypatch: pytest.MonkeyPatch, act: Callable[[CombinedStreamDialog], None]) -> None:
    monkeypatch.setattr(smart_page, "run_dialog", act)


def test_only_smart_streams_are_listed_with_their_address(recorder, open_page) -> None:
    page = open_page()
    assert [row.name for row in page.rows] == ["Shop"]
    row = page.rows[0]
    assert row.url.endswith("/views/shop")
    row.copy_button.click()
    assert QGuiApplication.clipboard().text() == row.url
    # Restreaming is off: said, with the way there.
    assert page.off_part.isVisible()
    asked: list[bool] = []
    page.open_restreaming.connect(lambda: asked.append(True))
    page.restreaming_button.click()
    assert asked == [True]


def test_a_smart_stream_is_added_with_what_an_enlarged_camera_shows(
    qtbot, recorder, open_page, monkeypatch
) -> None:
    recorder.streams = []
    page = open_page()
    assert page.empty_label.isVisible() and not page.off_part.isVisible()

    def add(dialog: CombinedStreamDialog) -> None:
        assert dialog.windowTitle() == "Add SMARTV"
        dialog.show()
        assert not dialog.kind.isVisible(), "there is nothing to choose"
        assert dialog.enlarged.value() == "main" and dialog.enlarged_part.isVisible()
        dialog.enlarged.set_value("sub")
        assert dialog.show_names.value() is True, "names are shown unless hidden"
        dialog.show_names.set_value(False)
        stream = dialog.stream()
        assert (stream.kind, stream.name) == ("smart", "SMARTV")
        page._rpc("restream.add_stream", {"stream": stream.to_json()}, 1.0)
        dialog.saved.emit(recorder._get())
        dialog.close()

    _dialogs(monkeypatch, add)
    page.add_button.click()
    assert [row.name for row in page.rows] == ["SMARTV"]
    assert recorder.streams[0]["enlarged"] == "sub"
    assert recorder.streams[0]["show_names"] is False
    shown: list[Any] = []
    _dialogs(
        monkeypatch,
        lambda dialog: shown.append((dialog.enlarged.value(), dialog.show_names.value())),
    )
    page.rows[0].edit_button.click()
    assert shown == [("sub", False)]


def test_removing_asks_first_and_leaves_the_others(qtbot, recorder, open_page, monkeypatch) -> None:
    page = open_page()
    monkeypatch.setattr(smart_page, "confirm_action", lambda *_a, **_k: True)
    page.rows[0].remove_button.click()
    qtbot.waitUntil(lambda: not page.rows)
    assert [stream["name"] for stream in recorder.streams] == ["Yard Motion"]


def test_a_viewer_can_copy_but_not_change(recorder, open_page) -> None:
    page = open_page(admin=False)
    assert not page.add_button.isVisible()
    assert not page.rows[0].edit_button.isVisible() and page.rows[0].copy_button.isEnabled()


def test_a_stream_added_elsewhere_and_an_unreachable_recorder(qtbot, recorder, open_page) -> None:
    page = open_page()
    recorder.streams.append(_stream("s3", "Gate", "smart"))
    page._poll()
    qtbot.waitUntil(lambda: [row.name for row in page.rows] == ["Shop", "Gate"])
    qtbot.waitUntil(lambda: not page.busy())
    recorder.fail["restream.status"] = OSError("away")
    page._poll()
    qtbot.waitUntil(lambda: page.error_label.isVisible())
    assert len(page.rows) == 2, "what was read stays"


def test_many_smart_streams_are_paged(recorder, open_page) -> None:
    recorder.streams = [_stream(f"s{i}", f"View {i:02}", "smart") for i in range(20)]
    page = open_page()
    assert len(page.rows) == 8 and page.pager.isVisible()
    page.pager.next.click()
    assert page.rows[0].name == "View 08"


def test_the_smart_tab_opens_its_page_and_leaves_it(win, monkeypatch) -> None:  # noqa: F811
    monkeypatch.setattr(win._smart_page, "_run", lambda *args: None)
    win._title_bar.show_tab("smart")
    assert win._content_stack.currentWidget() is win._smart_page and win._toolbar.isHidden()
    stops: list[bool] = []
    monkeypatch.setattr(win._smart_page, "stop", lambda: stops.append(True))
    win._title_bar.show_tab("live")
    assert stops == [True] and win._content_stack.currentIndex() == 0
