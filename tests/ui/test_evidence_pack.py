"""Evidence packs in the desktop app: the model (parameters, status, words),
the Evidence Pack window's flow (IPC stubbed; the backend's own tests make
real packs) and where it is opened from."""

from __future__ import annotations

import os
from typing import Any

import pytest
from PySide6.QtCore import Qt

from neurowatch.dialogs import evidence_pack_dialog
from neurowatch.dialogs.evidence_pack_dialog import EvidencePackDialog
from neurowatch.models import evidence_pack, export_verify
from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_groups import ReviewItem
from neurowatch.models.events import Event
from neurowatch.utils.recorder_time import qdatetime_for

T0 = 1_700_000_000_000  # an epoch-ms moment
FINGERPRINT = "34750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e"


# ---------------------------------------------------------------------------
# Model
# ---------------------------------------------------------------------------


def _done(**extra: Any) -> dict[str, Any]:
    status: dict[str, Any] = {
        "job_id": "p1",
        "kind": "evidence_pack",
        "state": "done",
        "progress": 1.0,
        "step": "finished",
        "camera_ids": ["cam-a", "cam-b"],
        "path": "/exports/Evidence_2023-11-14_22-13-20_Break-in",
        "format": "folder",
        "cameras": [
            {"id": "cam-a", "name": "Gate", "state": "done"},
            {
                "id": "cam-b",
                "name": "Yard",
                "state": "no_recordings",
                "note": "nothing was recorded in the range",
            },
        ],
        "file_count": 6,
        "size_bytes": 12_345_678,
        "signature": {
            "state": "signed",
            "manifest_path": "/exports/x/evidence-pack.manifest.json",
            "signature_path": "/exports/x/evidence-pack.manifest.sig",
            "public_key": "ab" * 32,
            "fingerprint": FINGERPRINT,
        },
        "warnings": ["Yard had no recordings in the range."],
    }
    status.update(extra)
    return status


def test_pack_status_is_read_tolerantly():
    job = evidence_pack.PackJob.from_json(_done(progress=7))
    assert job.finished and job.progress == 1.0
    assert job.file_count == 6 and job.size_bytes == 12_345_678
    assert job.signature_state == "signed" and job.fingerprint == FINGERPRINT
    assert [c.state for c in job.cameras] == ["done", "no_recordings"]
    assert job.camera_ids == ("cam-a", "cam-b")
    running = evidence_pack.PackJob.from_json(
        {"job_id": "p", "state": "running", "progress": "x", "cameras": "no", "file_count": True}
    )
    assert not running.finished and running.progress == 0.0
    assert running.cameras == () and running.file_count is None


def test_the_finished_pack_names_its_path_files_signature_and_fingerprint():
    job = evidence_pack.PackJob.from_json(_done())
    text = evidence_pack.result_text(job)
    assert text.startswith(
        "Saved the evidence pack /exports/Evidence_2023-11-14_22-13-20_Break-in "
        "(6 files, 12 MB). Signed by this recorder"
    )
    assert "key fingerprint 3475 0f98 bd59" in text
    assert text.endswith("Yard had no recordings in the range.")
    assert evidence_pack.camera_lines(job) == [
        "Yard: no recordings in the range (nothing was recorded in the range)"
    ]
    unsigned = evidence_pack.PackJob.from_json(
        _done(signature={"state": "unsigned", "reason": "the key cannot be read"}, warnings=[])
    )
    assert "Not signed: the key cannot be read." in evidence_pack.result_text(unsigned)
    cancelled = evidence_pack.PackJob.from_json({"job_id": "p", "state": "cancelled"})
    assert evidence_pack.result_text(cancelled) == "Evidence pack cancelled. Nothing was saved."
    failed = evidence_pack.PackJob.from_json({"job_id": "p", "state": "failed", "error": "full"})
    assert evidence_pack.result_text(failed) == "The evidence pack could not be made: full"


def test_progress_names_the_step_and_the_camera():
    job = evidence_pack.PackJob.from_json(
        {
            "job_id": "p",
            "state": "running",
            "progress": 0.4,
            "step": "exporting",
            "step_camera_id": "cam-b",
            "cameras": [
                {"id": "cam-a", "name": "Gate", "state": "done"},
                {"id": "cam-b", "name": "Yard", "state": "running"},
            ],
        }
    )
    assert evidence_pack.progress_text(job) == "Exporting Yard (2 of 2)… 40%"
    stills = evidence_pack.PackJob.from_json(
        {"job_id": "p", "state": "running", "progress": 0.9, "step": "stills"}
    )
    assert evidence_pack.progress_text(stills) == "Making the contact sheet… 90%"


def test_requests_are_checked_and_sent_as_the_recorder_reads_them():
    check = evidence_pack.check_request
    assert check([], 0, 1, "", "") == "Choose at least one camera."
    assert "at most 16" in (check([str(i) for i in range(17)], 0, 1, "", "") or "")
    assert check(["a"], 5, 5, "", "") == "The end must be later than the start."
    assert "24 hours" in (check(["a"], 0, 24 * 3_600_000 + 1, "", "") or "")
    assert "title" in (check(["a"], 0, 1, "t" * 201, "") or "")
    assert "notes" in (check(["a"], 0, 1, "", "n" * 4001) or "")
    assert check(["a"], 0, 1, "Break-in", "") is None
    params = evidence_pack.start_params(
        ["cam-a"],
        T0,
        T0 + 60_000,
        title=" Break-in ",
        format=evidence_pack.ZIP,
        burn_timestamp=True,
        source_kind="event",
        event_ids=[7],
    )
    assert params == {
        "camera_ids": ["cam-a"],
        "start_ms": T0,
        "end_ms": T0 + 60_000,
        "title": "Break-in",
        "notes": "",
        "format": "zip",
        "compatibility": "original",
        "burn_timestamp": True,
        "source": {"kind": "event", "event_ids": [7]},
    }, "no path: the recorder's exports folder"


def test_pack_names_follow_the_recorder_and_never_replace_anything(tmp_path):
    name = evidence_pack.pack_name("Back door / side gate!", T0, evidence_pack.ZIP)
    assert name.startswith("Evidence_") and name.endswith("_Back_door___side_gate.zip")
    assert evidence_pack.pack_name("", T0, evidence_pack.FOLDER).count("_") == 2
    (tmp_path / "Evidence_x").mkdir()
    (tmp_path / "Evidence_x (2)").mkdir()
    assert evidence_pack.unused_path(str(tmp_path), "Evidence_x") == str(
        tmp_path / "Evidence_x (3)"
    )
    assert evidence_pack.unused_path(str(tmp_path), "Evidence_y.zip") == str(
        tmp_path / "Evidence_y.zip"
    )


def test_an_event_a_review_item_and_a_bookmark_prefill_the_pack():
    motion = Event(id=4, kind="motion", camera_id="cam-a", start_ms=T0, end_ms=T0 + 5_000)
    preset = evidence_pack.prefill(motion, now_ms=T0 + 60_000, pre_sec=10, post_sec=15)
    assert preset == evidence_pack.Prefill(
        camera_ids=("cam-a",),
        start_ms=T0 - 10_000,
        end_ms=T0 + 20_000,
        source_kind="event",
        event_ids=(4,),
    )
    item = ReviewItem.of(
        [motion, Event(id=5, kind="motion", camera_id="cam-a", start_ms=T0 + 1, end_ms=T0 + 9)]
    )
    grouped = evidence_pack.prefill(item, now_ms=T0 + 60_000, pre_sec=0, post_sec=0)
    assert grouped is not None
    assert grouped.source_kind == "review_item" and grouped.event_ids == (4, 5)
    mark = Event(id=9, kind="bookmark", camera_id="cam-a", start_ms=T0, end_ms=None, detail="Van")
    marked = evidence_pack.prefill(mark, now_ms=T0 + 60_000, pre_sec=1, post_sec=1)
    assert marked is not None
    assert marked.source_kind == "bookmark" and marked.title == "Van"
    nowhere = Event(id=1, kind="motion", camera_id=None, start_ms=T0, end_ms=T0 + 1)
    assert evidence_pack.prefill(nowhere, now_ms=T0, pre_sec=1, post_sec=1) is None


def test_camera_choices_are_read_from_the_recorder():
    answer = {
        "cameras": [
            {"id": "cam-a", "name": "Gate", "has_recordings": True, "watermarked": True},
            {"id": "cam-b", "name": "", "has_recordings": False},
            {"name": "no id"},
        ]
    }
    choices = evidence_pack.choices_from(answer)
    assert [(c.id, c.name, c.has_recordings, c.watermarked) for c in choices] == [
        ("cam-a", "Gate", True, True),
        ("cam-b", "cam-b", False, False),
    ]
    assert evidence_pack.choices_from(None) == []


def test_checking_a_pack_reads_as_sentences():
    files = [
        {"name": "clips/Gate.mp4", "state": "ok"},
        {"name": "summary.json", "state": "ok"},
    ]
    valid = {
        "status": "valid",
        "kind": "evidence_pack",
        "container": "zip",
        "fingerprint": FINGERPRINT,
        "files": files,
        "manifest": {"incident": {"title": "Break-in"}},
    }
    text, tone = export_verify.verification_text(valid)
    assert tone == "success"
    assert text.startswith("Valid evidence pack “Break-in”: signed by this recorder")
    assert "All 2 files are as they were exported." in text
    modified = dict(valid, status="modified", files=[*files, {"name": "x.txt", "state": "added"}])
    text, tone = export_verify.verification_text(modified)
    assert tone == "error" and "x.txt extra" in text
    other = dict(valid, status="other_recorder")
    assert "whoever exported the pack" in export_verify.verification_text(other)[0]
    assert "*.zip" in export_verify.FILE_FILTER


# ---------------------------------------------------------------------------
# The window
# ---------------------------------------------------------------------------


class _Calls:
    """Stands in for the window's worker threads: records each batch."""

    def __init__(self) -> None:
        self.batches: list[tuple[list[tuple[str, dict]], Any]] = []

    def __call__(self, calls, handler=None):
        self.batches.append((list(calls), handler))

    def methods(self) -> list[str]:
        return [method for calls, _ in self.batches for method, _ in calls]

    def last(self, method: str) -> tuple[dict, Any]:
        for calls, handler in reversed(self.batches):
            for name, params in calls:
                if name == method:
                    return params, handler
        raise AssertionError(f"{method} was not called: {self.methods()}")


CAMERAS = [
    CameraConfig(id="cam-a", name="Gate", url="rtsp://x/a"),
    CameraConfig(id="cam-b", name="Yard", url="rtsp://x/b"),
    CameraConfig(id="cam-c", name="Door", url="rtsp://x/c"),
]


@pytest.fixture
def window(qtbot, monkeypatch):
    monkeypatch.setattr(EvidencePackDialog, "last_folder", "")
    calls = _Calls()
    preset = evidence_pack.Prefill(
        camera_ids=("cam-b",),
        start_ms=T0,
        end_ms=T0 + 60_000,
        title="Break-in",
        source_kind="event",
        event_ids=(4,),
    )
    dlg = EvidencePackDialog(CAMERAS, "unix:/tmp/nw-test.sock", prefill=preset, runner=calls)
    qtbot.addWidget(dlg)
    dlg.calls = calls  # type: ignore[attr-defined]
    yield dlg
    dlg.shutdown()


def _check(dlg: EvidencePackDialog, camera_id: str) -> None:
    for row in range(dlg.camera_list.count()):
        item = dlg.camera_list.item(row)
        if item.data(Qt.ItemDataRole.UserRole) == camera_id:
            item.setCheckState(Qt.CheckState.Checked)


def test_the_window_opens_with_the_event_and_asks_which_cameras_have_recordings(window):
    assert window.chosen_cameras() == ["cam-b"]
    assert window.span() == (T0, T0 + 60_000)
    assert window.title_edit.text() == "Break-in"
    assert window.start_button.isEnabled()
    window._ask_cameras()
    params, handler = window.calls.last("export.pack_cameras")
    assert params == {
        "start_ms": T0,
        "end_ms": T0 + 60_000,
        "camera_ids": ["cam-a", "cam-b", "cam-c"],
    }
    handler(
        [
            {
                "cameras": [
                    {"id": "cam-a", "name": "Gate", "has_recordings": False},
                    {"id": "cam-b", "name": "Yard", "has_recordings": True, "watermarked": True},
                    {"id": "cam-c", "name": "Door", "has_recordings": True},
                ]
            }
        ]
    )
    assert window.camera_list.item(0).text() == "Gate — no recordings in this time"
    assert window.camera_list.item(1).text() == "Yard — watermarked"
    assert not window.watermark_note.isHidden()
    _check(window, "cam-a")
    assert "listed in the summary" in window.camera_hint.text()
    # A failed check is only a missing hint.
    window._ask_cameras()
    window.calls.last("export.pack_cameras")[1](RuntimeError("down"))
    assert window.start_button.isEnabled()


def test_no_camera_or_a_backwards_range_cannot_be_started(window):
    window.camera_list.item(1).setCheckState(Qt.CheckState.Unchecked)
    assert not window.start_button.isEnabled()
    _check(window, "cam-a")
    assert window.start_button.isEnabled()
    window.to_edit.setDateTime(qdatetime_for(T0 - 60_000))
    assert not window.start_button.isEnabled()


def test_making_a_pack_follows_it_to_the_end(window, monkeypatch, tmp_path):
    _check(window, "cam-c")
    window._set_folder(str(tmp_path))
    window.format_combo.setCurrentIndex(window.format_combo.findData(evidence_pack.ZIP))
    assert window.compatibility_combo.currentData() == evidence_pack.ORIGINAL
    window.compatibility_combo.setCurrentIndex(
        window.compatibility_combo.findData(evidence_pack.H264)
    )
    window.burn_check.setChecked(True)
    window.notes_edit.setPlainText("Side gate open")
    window.start_button.click()

    params, handler = window.calls.last("export.pack_start")
    assert params["camera_ids"] == ["cam-b", "cam-c"]
    assert (params["start_ms"], params["end_ms"]) == (T0, T0 + 60_000)
    assert params["title"] == "Break-in" and params["notes"] == "Side gate open"
    assert params["format"] == "zip" and params["compatibility"] == "h264"
    assert params["burn_timestamp"] is True
    assert params["source"] == {"kind": "event", "event_ids": [4]}
    assert os.path.dirname(params["path"]) == str(tmp_path)
    assert os.path.basename(params["path"]).endswith("_Break-in.zip")
    assert EvidencePackDialog.last_folder == str(tmp_path)
    assert window.running() and not window.start_button.isEnabled()
    assert not window.camera_list.isEnabled(), "the request is fixed while it runs"
    assert not window.cancel_button.isHidden()

    handler([{"job_id": "p1", "state": "running", "progress": 0.0, "step": "preparing"}])
    window._poll()
    window._poll()  # one status request at a time
    assert window.calls.methods().count("export.pack_status") == 1
    status, on_status = window.calls.last("export.pack_status")
    assert status == {"job_id": "p1"}
    on_status([{"job_id": "p1", "state": "running", "progress": 0.5, "step": "signing"}])
    assert window.status_label.text() == "Signing… 50%"
    assert window.progress.value() == 500

    window._poll()
    window.calls.last("export.pack_status")[1]([_done(path=params["path"])])
    text = window.status_label.text()
    assert text.startswith("Saved the evidence pack ")
    assert "(6 files, 12 MB)" in text and "3475 0f98" in text
    assert "Yard: no recordings in the range" in text
    assert not window.running() and window.start_button.isEnabled()
    assert window.camera_list.isEnabled()
    assert not window.show_button.isHidden() and window.progress.isHidden()


def test_without_a_folder_the_pack_goes_to_the_exports_folder(window):
    window.start_button.click()
    params, _ = window.calls.last("export.pack_start")
    assert "path" not in params


def test_a_failed_start_and_a_lost_service_are_reported(window):
    window.start_button.click()
    window.calls.last("export.pack_start")[1](RuntimeError("No recordings in this range"))
    assert "could not be started: No recordings in this range" in window.status_label.text()
    assert not window.running()

    window.start_button.click()
    window.calls.last("export.pack_start")[1]([{"job_id": "p2", "state": "running"}])
    for _ in range(evidence_pack_dialog.MAX_POLL_FAILURES):
        window._poll()
        window.calls.last("export.pack_status")[1](ConnectionError("gone"))
    assert "Lost track of the evidence pack" in window.status_label.text()
    assert not window.running()


def test_cancel_asks_first_then_cancels(window, monkeypatch):
    window.start_button.click()
    window.calls.last("export.pack_start")[1]([{"job_id": "p3", "state": "running"}])
    answers = [False, True]
    monkeypatch.setattr(evidence_pack_dialog, "ask", lambda *a, **k: answers.pop(0))
    window.cancel_button.click()
    assert "export.pack_cancel" not in window.calls.methods()
    window.cancel_button.click()
    params, _ = window.calls.last("export.pack_cancel")
    assert params == {"job_id": "p3"}
    window._poll()
    window.calls.last("export.pack_status")[1]([{"job_id": "p3", "state": "cancelled"}])
    assert window.status_label.text() == "Evidence pack cancelled. Nothing was saved."


def test_closing_during_a_pack_asks_and_cancels_it(window, monkeypatch):
    window.start_button.click()
    window.calls.last("export.pack_start")[1]([{"job_id": "p4", "state": "running"}])
    answers = [False, True]
    monkeypatch.setattr(evidence_pack_dialog, "ask", lambda *a, **k: answers.pop(0))
    window.reject()
    assert "export.pack_cancel" not in window.calls.methods()
    window.reject()
    assert window.calls.last("export.pack_cancel")[0] == {"job_id": "p4"}
    # Answers arriving after closing are dropped.
    window.calls.last("export.pack_start")[1]([{"job_id": "p4", "state": "done"}])


# ---------------------------------------------------------------------------
# Where it is opened from
# ---------------------------------------------------------------------------


def test_the_event_details_offer_an_evidence_pack(qtbot):
    from neurowatch.widgets.event_preview import EventImageLoader, EventPreview

    preview = EventPreview(EventImageLoader(None))
    qtbot.addWidget(preview)
    event = Event(id=4, kind="motion", camera_id="cam-a", start_ms=T0, end_ms=T0 + 5_000)
    preview.set_event(event, "Gate")
    with qtbot.waitSignal(preview.pack_requested, timeout=500) as signal:
        preview._pack.click()
    assert signal.args == [event]


def test_the_export_window_hands_its_camera_and_clip_to_the_pack(qtbot):
    from neurowatch.dialogs.export_video_dialog import ExportVideoDialog

    dlg = ExportVideoDialog(CAMERAS, "unix:/tmp/nw-test.sock", camera_id="cam-c")
    qtbot.addWidget(dlg)
    try:
        assert dlg.pack_button.text() == "Evidence Pack…"
        dlg.from_edit.setDateTime(qdatetime_for(T0 - T0 % 60_000))
        dlg.to_edit.setDateTime(qdatetime_for(T0 - T0 % 60_000 + 120_000))
        preset = dlg.evidence_pack_prefill()
        assert preset.camera_ids == ("cam-c",)
        assert (preset.start_ms, preset.end_ms) == (T0 - T0 % 60_000, T0 - T0 % 60_000 + 120_000)
        assert preset.source_kind == "custom"
    finally:
        dlg.shutdown()
