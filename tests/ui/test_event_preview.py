from __future__ import annotations

import base64
from datetime import UTC


def _jpeg(width: int, height: int) -> bytes:
    from PySide6.QtCore import QBuffer, QByteArray, QIODevice
    from PySide6.QtGui import QImage

    picture = QImage(width, height, QImage.Format.Format_RGB32)
    picture.fill(0xFF224466)
    data = QByteArray()
    buffer = QBuffer(data)
    buffer.open(QIODevice.OpenModeFlag.WriteOnly)
    assert picture.save(buffer, "JPEG")
    return bytes(data)


class _FakeWorkers:
    """Image workers that never run: the test answers for the recorder."""

    def __init__(self, monkeypatch):
        from PySide6.QtCore import QObject, Signal

        from neurowatch.widgets import event_list

        made = self.made = []

        class Worker(QObject):
            done = Signal(object, int, object)
            finished = Signal()

            def __init__(self, endpoint, event_id, generation):
                super().__init__()
                self.endpoint, self.event_id, self.generation = endpoint, event_id, generation
                made.append(self)

            def start(self):
                pass

            def isRunning(self):  # noqa: N802 - fake Qt interface
                return False

        monkeypatch.setattr(event_list, "_ImageWorker", Worker)

    def answer(self, result):
        worker = self.made[-1]
        worker.done.emit(worker.event_id, worker.generation, result)
        worker.finished.emit()


def test_event_metadata_is_bounded_and_invalid_values_do_not_hide_history():
    from neurowatch.models.events import Event, metadata_lines

    raw = {
        "id": 7,
        "kind": "motion",
        "start_ms": 1000,
        "end_ms": 2000,
        "score": 0.125,
        "zones": ["gate", "removed"],
        "bbox": [0.1, 0.2, 0.3, 0.4],
        "thumbnail": "7.jpg",
    }
    event = Event.from_dict(raw)
    assert event is not None and event.has_image
    assert metadata_lines(event, {"gate": "Front gate"}) == [
        "Peak motion score: 12.5%",
        "Zones: Front gate, removed",
        "Changed area: x 10%, y 20%, width 30%, height 40% (analysis image)",
    ]
    for bad in [True, float("nan"), -1, 2, "unknown"]:
        invalid = Event.from_dict({**raw, "score": bad, "bbox": [0.8, 0, 0.5, 1]})
        assert invalid is not None and invalid.score is None and invalid.bbox is None
    bounded = Event.from_dict({**raw, "zones": ["gate"] * 100 + [42]})
    assert bounded is not None and bounded.zones == ("gate",)
    unknown = Event.from_dict({"id": 9, "kind": "intrusion"})
    assert unknown is not None and metadata_lines(unknown, {}) == [] and not unknown.has_image


def test_selected_preview_shows_metadata_as_plain_text(qtbot, monkeypatch):
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EventImageLoader
    from neurowatch.widgets.event_preview import EventPreview

    workers = _FakeWorkers(monkeypatch)
    preview = EventPreview(EventImageLoader("unix:/tmp/selected.sock"))
    qtbot.addWidget(preview)
    preview.show()
    preview.set_zone_names({"gate": "<Front gate>"})
    event = Event.from_dict(
        {
            "id": 1,
            "kind": "motion",
            "camera_id": "c",
            "score": 0.25,
            "zones": ["gate"],
            "thumbnail": "1.jpg",
            "start_ms": 1000,
            "end_ms": 4000,
            "source": "builtin",
        }
    )
    preview.set_event(event, "Gate")
    text = preview.details_text()
    assert "Motion · Gate" in text
    assert "Motion score: 25%" in text
    assert "Zones: <Front gate>" in text
    assert "Source: NeuroWatch motion detection" in text
    assert [w.event_id for w in workers.made] == [1]
    assert workers.made[0].endpoint == "unix:/tmp/selected.sock"


def test_plugin_events_name_their_plugin(qtbot, monkeypatch):
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EventImageLoader
    from neurowatch.widgets.event_preview import EventPreview

    _FakeWorkers(monkeypatch)
    preview = EventPreview(EventImageLoader(None))
    qtbot.addWidget(preview)
    preview.show()
    event = Event.from_dict(
        {
            "id": 2,
            "kind": "motion",
            "camera_id": "c",
            "start_ms": 1000,
            "end_ms": 4000,
            "source": "plugin",
            "topic": "nw.motion",
        }
    )
    preview.set_event(event, "Gate")
    assert "Source: Analytics plugin (nw.motion)" in preview.details_text()


def test_events_without_saved_pictures_ask_nothing(qtbot, monkeypatch):
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EventImageLoader
    from neurowatch.widgets.event_preview import EventPreview

    workers = _FakeWorkers(monkeypatch)
    preview = EventPreview(EventImageLoader(None))
    qtbot.addWidget(preview)
    preview.show()
    preview.set_event(Event(1, "camera_offline", "cam", 1000, None), "Gate")
    assert workers.made == []
    assert "No picture" in preview.picture_message
    assert "Ongoing for" in preview.details_text()


def test_saved_image_validation_rejects_wrong_type_size_and_invalid_base64():
    from neurowatch.models.event_images import decode_saved_image

    assert decode_saved_image({"available": False}) is None
    good = {
        "available": True,
        "mime": "image/jpeg",
        "jpeg_b64": base64.b64encode(b"\xff\xd8\xff\xd9").decode(),
    }
    assert decode_saved_image(good) == b"\xff\xd8\xff\xd9"
    for bad in [
        {**good, "mime": "text/html"},
        {**good, "jpeg_b64": "!invalid!"},
        {**good, "jpeg_b64": "A" * 180000},
    ]:
        try:
            decode_saved_image(bad)
        except ValueError:
            pass
        else:
            raise AssertionError("Malformed image must be refused")


def test_image_worker_keeps_endpoint_and_does_not_request_video(
    monkeypatch, _no_event_image_network
):
    from neurowatch.widgets import event_list

    seen = []

    class Client:
        def __init__(self, endpoint):
            self.endpoint = endpoint

        def call(self, method, params):
            seen.append((self.endpoint, method, params))
            return {"available": False}

    monkeypatch.setattr(event_list, "SyncIpcClient", Client)
    answers = []
    worker = _no_event_image_network("unix:/tmp/selected.sock", 7, 2)
    worker.done.connect(lambda *args: answers.append(args))
    worker.run()
    assert seen == [("unix:/tmp/selected.sock", "events.thumbnail", {"id": 7})]
    assert answers == [(7, 2, None)]


def test_loader_runs_one_request_newest_wish_first_and_forgets_after_stop(qtbot, monkeypatch):
    from neurowatch.widgets.event_list import EventImageLoader

    workers = _FakeWorkers(monkeypatch)
    loader = EventImageLoader(None)
    ready = []
    loader.ready.connect(ready.append)
    for event_id in (1, 2, 3):
        loader.thumbnail(event_id)
    # One request at a time: the first; then the newest wish (3), not 2.
    assert [w.event_id for w in workers.made] == [1]
    workers.answer(None)
    assert loader.state(1) == EventImageLoader.MISSING
    assert [w.event_id for w in workers.made] == [1, 3]
    # A picture asked for urgently (the detail pane) jumps the queue.
    loader.image(9)
    workers.answer(_jpeg(320, 180))
    assert loader.thumbnail(3, request=False) is not None
    assert workers.made[-1].event_id == 9
    # Missing pictures are not asked for again until retried.
    loader.thumbnail(1)
    assert workers.made[-1].event_id == 9
    generation = workers.made[-1].generation
    loader.stop()
    workers.made[-1].done.emit(9, generation, _jpeg(320, 180))
    assert loader.image(9, request=False) is None
    assert ready == [1, 3]


def test_loader_bounds_caches_and_refuses_oversized_pictures(qtbot, monkeypatch):
    from neurowatch.widgets import event_list

    workers = _FakeWorkers(monkeypatch)
    loader = event_list.EventImageLoader(None)
    data = _jpeg(320, 180)
    for event_id in range(1, 34):
        loader.image(event_id)
        workers.answer(data)
    assert len(loader._full) == event_list.FULL_CACHE and 1 not in loader._full
    assert loader.thumbnail(1, request=False) is not None
    loader.image(50)
    workers.answer(_jpeg(2048, 2048))
    assert loader.image(50, request=False) is None
    assert loader.state(50) == event_list.EventImageLoader.FAILED


def test_detail_pane_offers_retry_only_when_the_picture_failed(qtbot, monkeypatch):
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EventImageLoader
    from neurowatch.widgets.event_preview import EventPreview

    workers = _FakeWorkers(monkeypatch)
    preview = EventPreview(EventImageLoader(None))
    qtbot.addWidget(preview)
    preview.show()
    event = Event(3, "motion", "cam", 5000, 6000, has_image=True)
    preview.set_event(event, "Gate")
    assert "Loading" in preview.picture_message
    workers.answer(RuntimeError("offline"))
    assert "click to try again" in preview.picture_message
    preview.retry()
    assert workers.made[-1].event_id == 3 and len(workers.made) == 2
    workers.answer(_jpeg(320, 180))
    assert preview.picture_message == ""
    preview.stop()
    assert preview.event_id is None


def _freeze_event_list_clock(monkeypatch, hour):
    from datetime import datetime
    from types import SimpleNamespace

    from neurowatch.utils import recorder_time
    from neurowatch.widgets import event_list

    recorder_time.set_effective(recorder_time.EffectiveZone(name="UTC", source="setting"))
    now = datetime(2027, 1, 2, hour, 0, 0, 500000, tzinfo=UTC).timestamp()
    monkeypatch.setattr(event_list, "time", SimpleNamespace(time=lambda: now))
    return int(now * 1000)


def test_model_groups_days_and_updates_rows_in_place(qtbot, monkeypatch):

    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EVENT_ROLE, HEADER_ROLE, EventListModel

    now = _freeze_event_list_clock(monkeypatch, hour=12)
    day = 86_400_000
    model = EventListModel()
    model.set_events(
        [
            Event(1, "motion", "c", now - 2 * day, now - 2 * day + 1000),
            Event(2, "motion", "c", now - 1000, None),
        ]
    )
    rows = [
        model.index(r).data(HEADER_ROLE) or model.index(r).data(EVENT_ROLE).id
        for r in range(model.rowCount())
    ]
    assert rows[0] == "Today" and rows[1] == 2 and rows[3] == 1
    changed = []
    reset = []
    model.dataChanged.connect(lambda a, b: changed.append((a.row(), b.row())))
    model.modelReset.connect(lambda: reset.append(True))
    model.upsert(Event(2, "motion", "c", now - 1000, now))
    assert changed == [(1, 1)] and not reset
    inserted = []
    model.rowsInserted.connect(lambda _p, first, last: inserted.append((first, last)))
    model.upsert(Event(3, "motion", "c", now, None))
    assert inserted == [(1, 1)] and model.row_of(3) == 1 and model.row_of(2) == 2
    model.remove(1)
    assert model.rowCount() == 3  # The older heading went with its only event.


def test_model_groups_days_across_midnight(qtbot, monkeypatch):
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EVENT_ROLE, HEADER_ROLE, EventListModel

    now = _freeze_event_list_clock(monkeypatch, hour=0)
    model = EventListModel()
    model.set_events([Event(2, "motion", "c", now - 1000, None)])
    assert model.index(0).data(HEADER_ROLE) == "Yesterday"
    model.upsert(Event(3, "motion", "c", now, None))
    rows = [
        model.index(r).data(HEADER_ROLE) or model.index(r).data(EVENT_ROLE).id
        for r in range(model.rowCount())
    ]
    assert rows == ["Today", 3, "Yesterday", 2]


# ── What a saved picture shows (the recorder's note) ──────────────────────


def _with_note(jpeg: bytes, text: str) -> bytes:
    """``jpeg`` with ``text`` as a comment after its start, as the recorder
    writes it."""
    body = text.encode()
    return jpeg[:2] + b"\xff\xfe" + (len(body) + 2).to_bytes(2, "big") + body + jpeg[2:]


def test_the_recorders_note_says_what_a_saved_picture_shows():
    from neurowatch.models.event_images import PictureNote, parse_note, picture_note

    note = parse_note(
        "NeuroWatch event picture; aspect=1.3333; region=0.1000,0.2000,0.3000,0.4000; box=drawn"
    )
    assert note is not None
    assert note.aspect is not None and abs(note.aspect - 4 / 3) < 1e-3
    assert note.region == (0.1, 0.2, 0.3, 0.4) and note.boxed
    assert parse_note("NeuroWatch event picture") == PictureNote()
    assert parse_note("Made elsewhere; box=drawn") is None
    odd = parse_note("NeuroWatch event picture; aspect=-1; region=0.9,0.9,0.5,0.5; box=no; x")
    assert odd == PictureNote(), "unusable parts are left out"

    jpeg = _jpeg(64, 36)
    assert picture_note(jpeg) is None, "a picture saved before: no note"
    noted = _with_note(jpeg, "NeuroWatch event picture; aspect=1.7778; box=drawn")
    assert picture_note(noted) == PictureNote(aspect=1.7778, boxed=True)
    assert picture_note(_with_note(jpeg, "a camera's own comment")) is None
    assert picture_note(b"not a jpeg") is None
    assert picture_note(b"\xff\xd8\xff\xfe\x00") is None, "cut short"


def test_the_event_box_is_placed_on_the_picture_as_it_was_saved():
    from neurowatch.models.event_images import PictureNote, box_on_picture, parse_note

    size = (640, 360)
    bbox = (0.25, 0.25, 0.5, 0.5)

    def close(found, expected):
        assert found is not None
        assert all(abs(a - b) < 1e-6 for a, b in zip(found, expected, strict=True)), found

    # No note (an older recorder) or a 16:9 camera: the box as it is.
    close(box_on_picture(bbox, None, size), bbox)
    close(box_on_picture(bbox, PictureNote(aspect=16 / 9), size), bbox)
    # A 4:3 camera sits between bars: the box is within the middle 3/4.
    close(
        box_on_picture(bbox, PictureNote(aspect=4 / 3), size),
        (0.125 + 0.25 * 0.75, 0.25, 0.5 * 0.75, 0.5),
    )
    # Cropped to the object: the box in the cropped part.
    cropped = PictureNote(aspect=16 / 9, region=(0.2, 0.2, 0.6, 0.6))
    close(box_on_picture(bbox, cropped, size), (0.05 / 0.6, 0.05 / 0.6, 0.5 / 0.6, 0.5 / 0.6))
    # Drawn on the picture already, outside the crop, or no box: none.
    assert box_on_picture(bbox, PictureNote(aspect=16 / 9, boxed=True), size) is None
    other_moment = parse_note("NeuroWatch event picture; aspect=1.7778; box=elsewhere")
    assert other_moment is not None and other_moment.box_elsewhere
    assert box_on_picture(bbox, other_moment, size) is None
    assert box_on_picture((0.0, 0.0, 0.1, 0.1), cropped, size) is None
    assert box_on_picture(None, None, size) is None
    assert box_on_picture(bbox, None, (0, 0)) is None


def test_a_picture_with_its_box_drawn_is_not_outlined_again(qtbot, monkeypatch):
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EventImageLoader
    from neurowatch.widgets.event_preview import EventPreview

    workers = _FakeWorkers(monkeypatch)
    preview = EventPreview(EventImageLoader(None))
    qtbot.addWidget(preview)
    preview.show()
    event = Event(4, "object", "cam", 5000, None, bbox=(0.25, 0.25, 0.5, 0.5), has_image=True)
    preview.set_event(event, "Gate")
    workers.answer(_with_note(_jpeg(640, 360), "NeuroWatch event picture; box=drawn"))
    assert preview.picture_message == ""
    assert preview._picture.outlined_box() is None
    # Cropped, without the box drawn: outlined where it is in the crop.
    preview.set_event(Event(5, "object", "cam", 5000, None, bbox=event.bbox, has_image=True))
    workers.answer(
        _with_note(_jpeg(640, 360), "NeuroWatch event picture; aspect=1.7778; region=0,0,0.5,0.5")
    )
    outlined = preview._picture.outlined_box()
    assert outlined is not None
    assert [round(v, 3) for v in outlined] == [0.5, 0.5, 0.5, 0.5]
    # A picture saved before: the box over the whole picture, as always.
    preview.set_event(Event(6, "object", "cam", 5000, None, bbox=event.bbox, has_image=True))
    workers.answer(_jpeg(640, 360))
    assert preview._picture.outlined_box() == event.bbox


def test_a_replaced_picture_stays_shown_until_the_new_one_comes(qtbot, monkeypatch):
    from neurowatch.models.event_images import picture_replaced
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EventImageLoader
    from neurowatch.widgets.event_preview import EventPreview

    workers = _FakeWorkers(monkeypatch)
    loader = EventImageLoader(None)
    preview = EventPreview(loader)
    qtbot.addWidget(preview)
    preview.show()
    first = Event(7, "object", "cam", 5000, None, bbox=(0.1, 0.1, 0.2, 0.2), has_image=True)
    preview.set_event(first, "Gate")
    workers.answer(_jpeg(320, 180))
    old = loader.image(7, request=False)
    assert old is not None and len(workers.made) == 1
    # The same event again, unchanged: nothing asked for.
    preview.set_event(first, "Gate")
    assert len(workers.made) == 1
    # A better picture with its own box: asked for once, the old one shown meanwhile.
    better = Event(7, "object", "cam", 5000, None, bbox=(0.5, 0.5, 0.2, 0.2), has_image=True)
    assert picture_replaced(first, better)
    loader.refresh(7)
    preview.set_event(better, "Gate")
    assert len(workers.made) == 2 and workers.made[-1].event_id == 7
    assert preview.picture_message == "" and loader.image(7, request=False) is old
    outlined = preview._picture.outlined_box()
    assert outlined is not None
    assert [round(v, 6) for v in outlined] == list(better.bbox), "the new box, at once"
    workers.answer(_jpeg(640, 360))
    new = loader.image(7, request=False)
    assert new is not None and new.width() == 640
    preview.set_event(better, "Gate")
    assert len(workers.made) == 2, "not asked for again"


def test_only_changes_that_may_bring_another_picture_ask_for_it_again():
    from dataclasses import replace

    from neurowatch.models.event_images import picture_replaced
    from neurowatch.models.events import Event

    event = Event(8, "object", "cam", 5000, None, bbox=(0.1, 0.1, 0.2, 0.2), has_image=True)
    assert not picture_replaced(event, replace(event, score=0.9))
    assert not picture_replaced(event, replace(event, acknowledged=True))
    assert picture_replaced(event, replace(event, bbox=(0.2, 0.1, 0.2, 0.2)))
    assert picture_replaced(event, replace(event, end_ms=9000)), "its last picture"
    assert picture_replaced(replace(event, has_image=False), event), "its first picture"
    assert not picture_replaced(event, replace(event, has_image=False, end_ms=9000))
    ended = replace(event, end_ms=9000)
    assert not picture_replaced(ended, replace(ended, acknowledged=True))
