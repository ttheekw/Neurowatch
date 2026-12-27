"""Synthetic snapshots verify the combined camera flow without opening video."""

import pytest
from PySide6.QtWidgets import QLabel

from neurowatch.widgets.camera_diagnostics import PAGE_SIZE, CameraDiagnostics


def _texts(widget) -> str:
    return "\n".join(getattr(label, "full", "") or label.text()
                     for label in widget.findChildren(QLabel))


def _opened(view: CameraDiagnostics, *ids: str) -> None:
    """Open the Details of these cameras (all of the page without any)."""
    for camera_id in ids or tuple(view.cards):
        view.cards[camera_id].details_button.setChecked(True)


def test_groups_health_and_streams_with_semantic_connection_colors(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    health = [{"camera_id": "a", "state": "streaming", "decoder_fps": 25,
               "renderer_fps": None, "decoder_drops": 2, "renderer_drops": 0,
               "end_to_end_latency_ms": 41}]
    streams = [
        {"camera_id": "a", "stream": "main", "state": "streaming", "consumers": 3,
         "roles": {"recording": 1, "desktop": 1, "browser": 1}, "video_bps": 2_000_000,
         "audio_bps": 64_000, "fps": 25, "buffer_bytes": 1024, "buffer_units": 5,
         "queue_drops": 0},
        {"camera_id": "a", "stream": "sub", "state": "idle", "consumers": 0, "roles": {}},
        {"camera_id": "a", "stream": "other_3", "state": "disconnected",
         "consumers": 0, "roles": {}},
    ]
    view.update_snapshot(health, streams, {"a": "<Gate>", "b": "Yard"}, decoder="VA-API")
    assert set(view.cards) == {"a", "b"}
    card = view.cards["a"]
    assert not card.stream_rows, "the streams are made when Details open"
    _opened(view)
    # An unused stream is grey "Not in use": a lost camera shows Retrying.
    assert [row.property("tone") for row in card.stream_rows] == ["green", "yellow", "unknown"]
    text = _texts(card)
    for value in ("<Gate>", "Recording", "Video wall", "Web", "25.0", "41", "2 Mbps",
                  "Waiting to disconnect", "Not in use", "Frame buffer",
                  "1.0 KiB · 5 frames · 0 drops", "Decoder · video wall", "VA-API · 25.0 fps"):
        assert value in text, value
    assert view.cards["b"].property("tone") == "unknown"
    # Refreshes keep the camera widget; missing telemetry never means disconnected.
    view.update_snapshot(health, None, {"a": "Gate"})
    assert view.cards["a"] is card
    assert card.property("tone") == "green", "connected, whatever else is not told"
    assert not card.stream_rows
    assert "not reported" in _texts(card).lower()
    assert "b" not in view.cards


def test_health_only_and_connection_only_cameras_keep_missing_values_unknown(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    view.update_snapshot([{"camera_id": "health", "state": "error"}], [
        {"camera_id": "stream", "stream": "main+sub", "state": "unavailable"},
    ], {})
    assert set(view.cards) == {"health", "stream"}
    _opened(view)
    assert view.cards["stream"].property("tone") == "unknown"
    text = _texts(view.cards["stream"])
    assert "Health not reported" in text
    assert "Main / Sub (shared)" in text
    assert "Consumers not reported" in text
    assert "Frame buffer" not in text, "no buffer is claimed without telemetry"
    assert "No consumers" not in text


def test_compact_cards_keep_wires_visible_under_the_main_window_theme(qtbot):
    from PySide6.QtWidgets import QVBoxLayout, QWidget

    shell = QWidget()
    shell.setStyleSheet("QWidget { background-color:#12121c; color:#c8c8dc; }")
    layout = QVBoxLayout(shell)
    view = CameraDiagnostics(shell)
    layout.addWidget(view)
    qtbot.addWidget(shell)
    health = [{"camera_id": "a", "state": "streaming", "decoder_fps": 25}]
    row = {"camera_id": "a", "state": "streaming", "roles": {"plugin": 1},
           "consumers": 1, "fps": 25, "video_bps": 2000000, "buffer_bytes": 1024}
    streams = [dict(row, stream="main"), dict(row, stream="sub")]
    view.update_snapshot(health, streams, {"a": "Gate"}, plugin_consumers=[
        {"camera_id": "a", "stream": "main", "name": "Motion fixture",
         "pictures": "compressed", "codec": "h264"},
    ])
    shell.resize(920, 700)
    shell.show()
    qtbot.waitUntil(lambda: view.cards["a"].width() > 400)
    card = view.cards["a"]
    assert card.height() <= 50, "one line until something is wrong"
    assert not card.details_button.isChecked()
    card.details_button.click()
    qtbot.waitUntil(lambda: card.height() > 150)
    # Two streams, each stream → buffer → (decoder → plugin | plugin): 9 boxes.
    assert card.height() <= 380, card.height()
    assert ("plugin", "Motion fixture", "") in card.stream_rows[0].boxes()
    assert len(card.rails) == 2
    for rail in card.rails:
        pixel = rail.grab().toImage().pixelColor(rail.width() // 2, 8)
        assert pixel.green() > pixel.red() * 1.3, "green wire must be painted above the theme"
    connector = card.stream_rows[0].rows[1].guides
    image = connector.grab().toImage()
    assert any(image.pixelColor(x, 11).green() > 150 for x in range(image.width())), (
        "tree connectors are painted in their own widgets"
    )
    assert all(row.cache_label.isVisible() for row in card.stream_rows)
    view.update_snapshot(health, streams, {"a": "Renamed"})
    assert card.details_button.isChecked(), "expanded details survive telemetry refreshes"


def test_wide_desktop_keeps_unattributed_plugins_and_reflows(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    row = {"camera_id": "a", "stream": "main", "state": "streaming", "consumers": 3,
           "roles": {"plugin": 3}}
    view.update_snapshot([], [row], {"a": "A", "b": "B"}, plugin_consumers=[
        {"camera_id": "a", "stream": "sub", "name": "Wrong stream"},
        {"camera_id": "a", "stream": "main", "name": "Motion fixture"},
        {"camera_id": "a", "stream": "main", "name": "Motion fixture"},
    ])
    view.resize(1200, 700)
    view.show()
    qtbot.waitUntil(lambda: view.cards["b"].x() > view.cards["a"].x())
    _opened(view, "a")
    boxes = view.cards["a"].stream_rows[0].boxes()
    assert [title for kind, title, _ in boxes if kind == "plugin"] == [
        "Motion fixture", "Motion fixture", "Plugin"], "one box per binding, then the rest"
    assert "Wrong stream" not in _texts(view.cards["a"])
    view.resize(650, 700)
    qtbot.waitUntil(lambda: view.cards["b"].y() > view.cards["a"].y())


def test_health_readout_distinguishes_idle_unreported_and_measured_values():
    from neurowatch.widgets.camera_diagnostics import camera_health_readout

    health = {"decoder_fps": 0, "renderer_fps": None, "decoder_drops": 0,
              "renderer_drops": 0, "end_to_end_latency_ms": 0}
    idle = camera_health_readout(health, [{"roles": {"recording": 1}}], True)
    assert idle.decode == "Idle (no desktop view)"
    assert idle.render == "Not reported"
    assert idle.render_drops == "Not reported"
    assert idle.latency == "Not measured"
    assert idle.decode_drops == "0"
    assert camera_health_readout(health, [{"roles": {"desktop": 1}}], True).decode == "0.0 fps"
    measured = camera_health_readout(dict(health, decoder_fps=25, renderer_fps=20,
                                         end_to_end_latency_ms=0), [], True)
    assert measured.decode == "25.0 fps"
    assert measured.render == "20.0 fps"
    assert measured.render_drops == "0"
    assert measured.latency == "0 ms"
    assert camera_health_readout(None, [], False).decode == "Not reported"


def test_desktop_fits_three_columns_and_reflows_without_empty_column_gaps(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "A", "b": "B", "c": "C", "d": "D"})
    view.resize(1200, 600)
    view.show()
    qtbot.waitUntil(lambda: view.cards["c"].x() > view.cards["b"].x())
    assert view.cards["a"].y() == view.cards["c"].y()
    assert view.cards["d"].y() > view.cards["a"].y()
    view.resize(760, 600)
    qtbot.waitUntil(lambda: view.cards["c"].y() > view.cards["a"].y())
    view.resize(500, 600)
    qtbot.waitUntil(lambda: view.cards["b"].y() > view.cards["a"].y())
    assert view.cards["a"].width() > 470


def test_decoding_shows_as_boxes_direct_or_shared_with_the_video_wall(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    row = {"camera_id": "a", "state": "streaming", "consumers": 4, "codec": "h265",
           "roles": {"plugin": 2, "recording": 1, "desktop": 1}, "buffer_bytes": 2048,
           "buffer_units": 12, "queue_drops": 1}
    consumers = [
        {"camera_id": "a", "stream": "main", "name": "Vehicle counting", "codec": "h265",
         "pictures": "compressed", "decoder": "VA-API (Intel, AMD) · yolo"},
        {"camera_id": "a", "stream": "main", "name": "Motion", "codec": "h265",
         "pictures": "shared", "decoder": "Video wall pictures (no decoding here)"},
    ]
    view.update_snapshot([{"camera_id": "a", "state": "streaming", "decoder_fps": 24.5}],
                         [dict(row, stream="main")], {"a": "Gate"}, decoder="VA-API",
                         plugin_consumers=consumers)
    _opened(view)
    stream = view.cards["a"].stream_rows[0]
    assert [(r.row.depth, r.row.node.kind, r.row.node.title) for r in stream.rows] == [
        (0, "stream", "Main · Connected"),
        (1, "buffer", "Frame buffer"),
        (2, "consumer", "Recording"),
        (2, "decoder", "H.265 decoder · video wall"),
        (3, "consumer", "Video wall"),
        (3, "plugin", "Motion"),
        (2, "decoder", "H.265 decoder · in Vehicle counting"),
        (3, "plugin", "Vehicle counting"),
    ]
    rows = {r.row.node.title: r for r in stream.rows}
    assert rows["Main · Connected"].box.chip.text() == "H.265"
    assert rows["Frame buffer"].box.detail.full == "2.0 KiB · 12 frames · 1 drops"
    assert rows["H.265 decoder · video wall"].box.detail.full == "VA-API · 24.5 fps"
    assert rows["H.265 decoder · video wall"].box.chip is None, "the codec once, on the stream"
    assert rows["Motion"].row.node.dashed, "shared pictures: a dashed connector"
    assert "no second decoder" in rows["Motion"].accessibleName()
    decoder = rows["H.265 decoder · in Vehicle counting"]
    assert decoder.box.chip is None
    assert decoder.box.detail.full == "VA-API (Intel, AMD) · yolo"
    assert not rows["Vehicle counting"].row.node.dashed

    # Motion goes back to its own decoder: the same widgets follow, no rebuild.
    first = stream.rows[0]
    consumers[1] = dict(consumers[1], pictures="compressed", decoder="CPU (software)")
    view.update_snapshot([], [dict(row, stream="main")], {"a": "Gate"}, decoder="VA-API",
                         plugin_consumers=consumers)
    assert stream.rows[0] is first
    titles = [r.row.node.title for r in stream.rows]
    assert "H.265 decoder · in Motion" in titles
    assert all(not r.row.node.dashed for r in stream.rows)


def _health(camera_id: str, status: str, findings=(), **stream) -> dict:
    row = {"stream": "main", "state": "streaming", "gop_samples": 20, "observed_s": 120,
           "keyframe_interval_s": {"latest": 2.0, "average": 2.0, "min": 2.0, "max": 2.0},
           "audio_codec": "AAC", "disconnects": 0}
    row.update(stream)
    return {"camera_id": camera_id, "status": status, "findings": list(findings),
            "streams": [row]}


_KEYFRAME = {"code": "long_keyframe_interval", "severity": "warning", "stream": "main",
             "summary": "Keyframe every 8.0 s: the picture comes back slowly.",
             "advice": "Set the I-frame / keyframe interval to 1 to 2 seconds."}
_H265 = {"code": "h265_compatibility_note", "severity": "info", "stream": "main",
         "summary": "Main stream is H.265.", "advice": "Use H.264 for the widest compatibility."}


def test_the_stream_health_badge_says_each_verdict(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    statuses = {"a": "healthy", "b": "advisory", "c": "warning", "d": "unknown"}
    view.update_snapshot([], [], {key: key.upper() for key in statuses}, stream_health=[
        _health(key, status) for key, status in statuses.items()])
    badges = {key: view.cards[key].health_badge for key in statuses}
    assert {key: badge.text() for key, badge in badges.items()} == {
        "a": "Working well", "b": "Could be better", "c": "Needs a look", "d": "Checking…"}
    assert all(not badge.isHidden() for badge in badges.values())
    assert "#6ee7b7" in badges["a"].styleSheet(), "green"
    assert "#fcd34d" in badges["c"].styleSheet(), "yellow: red is for a lost camera"
    assert badges["a"].accessibleName() == "Camera health: Working well"
    _opened(view, "a")
    metrics = view.cards["a"].stream_health
    assert metrics.text() == "Keyframe 2.0 s · Audio AAC · 0 reconnects"
    assert not metrics.isHidden()


def test_an_older_backend_shows_no_health_check(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_health("a", "warning")])
    card = view.cards["a"]
    _opened(view)
    assert card.health_badge.text() == "Needs a look"
    view.update_snapshot([{"camera_id": "a", "state": "streaming"}], [], {"a": "Gate"})
    assert card.health_badge.text() == "Connected"
    assert card.stream_health.text() == "" and card.advice.text() == ""
    assert card.stream_health.isHidden() and card.advice.isHidden()
    # Another camera's check never lands on this one.
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_health("b", "warning")])
    assert card.health_badge.text() == "No information yet"


def test_details_show_the_advice_and_notes(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[
        _health("a", "warning", [_KEYFRAME, _H265])])
    card = view.cards["a"]
    said = _texts(card)
    assert "Full pictures come too rarely" in said and "Keyframe" not in said, "plain words"
    card.details_button.click()
    text = card.advice.text()
    assert "→ Set the I-frame / keyframe interval to 1 to 2 seconds." in text
    assert "• Main stream is H.265. → Use H.264" in text
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[
        _health("a", "warning", [_KEYFRAME, _H265])])
    assert "Set the I-frame" in card.advice.text(), "Details stay open on refresh"
    card.details_button.click()
    assert card.details_box.isHidden()


@pytest.mark.parametrize("payload", [
    "junk", {"camera_id": "a"}, [None, 1, "x"], [{"camera_id": "a", "status": None,
                                                  "findings": "x", "streams": {"a": 1}}],
    [{"camera_id": "a", "status": "warning", "findings": [{"severity": "warning",
                                                          "summary": 5}]}],
])
def test_a_malformed_health_check_raises_nothing(qtbot, payload):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=payload)
    card = view.cards["a"]
    _opened(view)
    assert card.advice.text() == ""
    assert card.health_badge.text() in ("Checking…", "Needs a look", "No information yet")


def test_a_plugin_sharing_another_streams_wall_and_older_recorders(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    base = {"camera_id": "a", "state": "streaming"}
    view.update_snapshot([], [
        dict(base, stream="main", consumers=1, roles={"desktop": 1}),
        dict(base, stream="sub", consumers=1, roles={"plugin": 1}),
    ], {"a": "Gate"}, plugin_consumers=[
        {"camera_id": "a", "stream": "sub", "name": "Motion", "pictures": "shared"},
    ])
    _opened(view)
    motion = next(r for r in view.cards["a"].stream_rows[1].rows if r.row.node.title == "Motion")
    assert motion.row.node.dashed
    assert motion.box.detail.full == "Uses the video wall's decoded pictures (Main)"
    # An older recorder says neither the codec nor how the plugin gets video.
    view.update_snapshot([], [dict(base, stream="main", consumers=1, roles={"plugin": 1})],
                         {"a": "Gate"}, plugin_consumers=[
                             {"camera_id": "a", "stream": "main", "name": "Motion"}])
    stream = view.cards["a"].stream_rows[0]
    assert stream.rows[0].box.chip is None
    assert [r.row.node.kind for r in stream.rows] == ["stream", "buffer", "plugin"]


def _many(count: int, **states: str) -> tuple[list, list, dict, list]:
    ids = [f"c{i}" for i in range(1, count + 1)]
    return (
        [{"camera_id": c, "state": states.get(c, "streaming")} for c in ids],
        [],
        {c: f"Camera {c[1:]}" for c in ids},
        [_health(c, "warning" if c == "c100" else "healthy",
                 [_KEYFRAME] if c == "c100" else []) for c in ids],
    )


def _show(view: CameraDiagnostics, reading) -> None:
    health, streams, names, checks = reading
    view.update_snapshot(health, streams, names, stream_health=checks)


def test_256_cameras_are_a_page_at_a_time_the_troubled_ones_first(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    view.show()
    _show(view, _many(256, c200="offline"))
    qtbot.waitUntil(lambda: not view._waiting)
    assert view._order[:4] == ["c200", "c100", "c1", "c2"], "Camera 2 comes before Camera 10"
    assert len(view.cards) == PAGE_SIZE, "only the cameras shown have widgets"
    assert view.pager.label.text() == "1–24 of 256 cameras"
    assert "Not connected" in _texts(view.cards["c200"])
    # Many cameras: a card says what is wrong, its Details what to do.
    assert view.cards["c100"].hint.text() == "What to do: see Details"
    assert view.cards["c100"].problems[0].fix.isHidden()
    view.cards["c100"].details_button.click()
    assert not view.cards["c100"].problems[0].fix.isHidden()
    view.pager.next.click()
    qtbot.waitUntil(lambda: not view._waiting)
    assert len(view.cards) == PAGE_SIZE and "c100" not in view.cards
    assert view.pager.label.text() == "25–48 of 256 cameras"


def test_cameras_are_found_by_name_and_by_how_they_are_doing(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    _show(view, _many(3))
    assert view.tools.isHidden(), "nothing to search in a few cameras"
    _show(view, _many(256, c200="offline"))
    assert not view.tools.isHidden()
    assert view.filters["attention"].text() == "Needs attention (2)"
    view.filters["attention"].click()
    assert set(view.cards) == {"c100", "c200"}
    view.choose("all")
    view.search.setText("CAMERA 20")
    qtbot.waitUntil(lambda: view.pager.label.text() == "1–13 of 13 cameras")
    view.search.setText("nowhere")
    qtbot.waitUntil(lambda: not view.cards)
    assert view.empty.text() == "No camera matches." and not view.empty.isHidden()
    # Down to a few cameras: no filter is left on that cannot be seen.
    _show(view, _many(3))
    assert set(view.cards) == {"c1", "c2", "c3"}


def test_cards_stay_where_they_are_while_details_are_read(qtbot):
    view = CameraDiagnostics()
    qtbot.addWidget(view)
    _show(view, _many(6))
    _opened(view, "c3")
    _show(view, _many(6, c5="offline"))
    assert view._order[0] == "c1"
    assert view.cards["c5"].health_badge.text() == "Not connected"
    view.cards["c3"].details_button.click()
    _show(view, _many(6, c5="offline"))
    assert view._order[0] == "c5"
