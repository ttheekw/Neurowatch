"""The selected event's clip fills the details pane at 16:9 (it was a strip
about 90 pixels tall once its video replaced the saved picture)."""

from __future__ import annotations

import pytest

from neurowatch.models.camera import CameraConfig
from neurowatch.models.events import Event

T0 = 1_800_000_000_000


def _play(player) -> None:  # type: ignore[no-untyped-def]
    player._screen.show()
    player.video_shown.emit(True)


@pytest.mark.parametrize("size", [(820, 700), (1280, 720), (1600, 900), (1920, 1040)])
def test_the_events_page_shows_a_large_clip_with_its_buttons_in_view(qtbot, monkeypatch, size):
    from neurowatch.widgets.events_view import EventsView

    monkeypatch.setattr(
        "neurowatch.widgets.event_clip_player.EventClipPlayer.set_event", lambda self, event: None
    )
    view = EventsView("unix:/tmp/no-requests.sock", [CameraConfig(id="gate", name="Gate")])
    qtbot.addWidget(view)
    view.resize(*size)
    view.show()
    preview = view._preview
    preview.set_event(Event(1, "motion", "gate", T0, T0 + 5000), "Gate")
    qtbot.wait(50)
    picture = preview._picture.height()
    player = preview.player
    player.show()
    _play(player)
    qtbot.wait(50)
    video = player._video
    assert video.height() >= 180
    assert video.height() >= picture * 0.85, "about as large as the picture it replaces"
    assert video.width() / video.height() == pytest.approx(16 / 9, abs=0.03)
    assert video.width() >= player.width() * 0.8 or video.height() >= preview.height() * 0.55
    bottom = preview._play.mapTo(preview, preview._play.rect().bottomLeft()).y()
    assert bottom <= preview.height(), "the buttons under it are not pushed out"
    view.shutdown()


def test_the_playback_list_shows_the_clip_across_its_width(qtbot, monkeypatch):
    from neurowatch.widgets.playback_events import PlaybackEventsPane

    monkeypatch.setattr(
        "neurowatch.widgets.event_clip_player.EventClipPlayer.set_event", lambda self, event: None
    )
    pane = PlaybackEventsPane("unix:/tmp/no-requests.sock")
    qtbot.addWidget(pane)
    pane.set_cameras([CameraConfig(id="gate", name="Gate")])
    pane.set_events([Event(1, "motion", "gate", T0, T0 + 5000)], {"gate": "Gate"})
    pane.resize(340, 700)
    pane.show()
    pane._list.select_event(1)
    player = pane._preview.player
    player.show()
    _play(player)
    qtbot.wait(50)
    assert player._video.width() >= player.width() - 2
    assert player._video.height() == pytest.approx(player.width() * 9 / 16, abs=3)
    pane.stop()
