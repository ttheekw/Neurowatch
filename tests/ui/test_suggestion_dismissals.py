"""Dismissed optimization suggestions: kept per camera, read and written in
the background, and every failure forgotten."""

from __future__ import annotations

import json
import threading
from pathlib import Path

import pytest

from neurowatch.models import suggestion_dismissals
from neurowatch.models.suggestion_dismissals import (
    MAX_CAMERAS,
    MAX_PER_CAMERA,
    SuggestionDismissals,
    parse,
    shared_dismissals,
)


def _store(path: Path) -> SuggestionDismissals:
    store = SuggestionDismissals(lambda: path)
    store.start_loading()
    assert store.wait_idle()
    return store


def test_dismissals_are_kept_per_camera_and_come_back_after_a_restart(tmp_path):
    path = tmp_path / "state" / "stream-suggestions.json"
    store = _store(path)
    assert store.loaded
    assert store.dismissed("gate") == frozenset()
    store.dismiss("gate", "high_frame_rate:main")
    store.dismiss("gate", "h264_to_h265:main")
    store.dismiss("yard", "substream_frame_rate:sub")
    # Memory first: shown at once, written behind.
    assert store.dismissed("gate") == {"high_frame_rate:main", "h264_to_h265:main"}
    assert store.wait_idle()
    saved = json.loads(path.read_text(encoding="utf-8"))
    assert saved == {
        "version": 1,
        "dismissed": {
            "gate": ["h264_to_h265:main", "high_frame_rate:main"],
            "yard": ["substream_frame_rate:sub"],
        },
    }
    again = _store(path)
    assert again.dismissed("gate") == {"high_frame_rate:main", "h264_to_h265:main"}
    again.restore("gate")
    assert again.dismissed("gate") == frozenset()
    assert again.wait_idle()
    assert json.loads(path.read_text(encoding="utf-8"))["dismissed"] == {
        "yard": ["substream_frame_rate:sub"]
    }


@pytest.mark.parametrize(
    "content",
    ["not json", "[]", '{"dismissed": 5}', '{"dismissed": {"gate": "x", "": ["a"], "y": [1, ""]}}'],
)
def test_a_file_that_cannot_be_understood_is_nothing_dismissed(tmp_path, content):
    path = tmp_path / "stream-suggestions.json"
    path.write_text(content, encoding="utf-8")
    store = _store(path)
    assert store.loaded
    assert store.dismissed("gate") == frozenset()


def test_a_folder_that_cannot_be_read_or_written_fails_silently(tmp_path):
    blocker = tmp_path / "a-file"
    blocker.write_text("", encoding="utf-8")
    path = blocker / "stream-suggestions.json"  # under a file: never a folder
    store = _store(path)
    assert store.loaded
    store.dismiss("gate", "high_frame_rate:main")
    assert store.wait_idle()
    assert store.dismissed("gate") == {"high_frame_rate:main"}, "kept for this session"

    def broken() -> Path:
        raise OSError("no state folder")

    failing = SuggestionDismissals(broken)
    failing.start_loading()
    assert failing.wait_idle()
    failing.dismiss("gate", "high_frame_rate:main")
    assert failing.wait_idle()
    assert failing.dismissed("gate") == {"high_frame_rate:main"}


def test_reading_and_writing_never_wait_on_the_file(tmp_path):
    release = threading.Event()
    path = tmp_path / "stream-suggestions.json"
    path.write_text(json.dumps({"dismissed": {"gate": ["old:main"]}}), encoding="utf-8")

    def slow() -> Path:
        release.wait(10)
        return path

    store = SuggestionDismissals(slow)
    store.start_loading()
    # The file is not read yet: reading memory and changing it return at once.
    assert not store.loaded
    assert store.dismissed("gate") == frozenset()
    store.dismiss("gate", "new:main")
    store.restore("yard")
    assert store.dismissed("gate") == {"new:main"}
    release.set()
    assert store.wait_idle()
    # The file's own dismissals were merged in before anything was written.
    assert store.dismissed("gate") == {"old:main", "new:main"}
    assert json.loads(path.read_text(encoding="utf-8"))["dismissed"] == {
        "gate": ["new:main", "old:main"]
    }


def test_restoring_before_the_file_is_read_is_not_undone(tmp_path):
    release = threading.Event()
    path = tmp_path / "stream-suggestions.json"
    path.write_text(json.dumps({"dismissed": {"gate": ["old:main"]}}), encoding="utf-8")

    def slow() -> Path:
        release.wait(10)
        return path

    store = SuggestionDismissals(slow)
    store.start_loading()
    store.restore("gate")
    release.set()
    assert store.wait_idle()
    assert store.dismissed("gate") == frozenset()
    assert json.loads(path.read_text(encoding="utf-8"))["dismissed"] == {}


def test_what_is_kept_is_bounded(tmp_path):
    store = _store(tmp_path / "stream-suggestions.json")
    for index in range(MAX_PER_CAMERA + 5):
        store.dismiss("gate", f"code_{index}:main")
    assert len(store.dismissed("gate")) == MAX_PER_CAMERA
    store.dismiss("", "high_frame_rate:main")
    store.dismiss("gate\n", "high_frame_rate:main")
    store.dismiss("yard", "x" * 1000)
    assert store.dismissed("") == frozenset()
    assert store.dismissed("yard") == frozenset()
    for index in range(MAX_CAMERAS + 3):
        store.dismiss(f"camera-{index}", "high_frame_rate:main")
    assert store.wait_idle()
    raw = json.loads((tmp_path / "stream-suggestions.json").read_text(encoding="utf-8"))
    assert len(raw["dismissed"]) == MAX_CAMERAS
    assert "camera-0" not in raw["dismissed"], "the oldest made room"
    assert len(parse({"dismissed": {f"c{i}": ["a:main"] for i in range(2 * MAX_CAMERAS)}})) == (
        MAX_CAMERAS
    )


def test_the_shared_store_reads_the_desktops_state_folder(monkeypatch, tmp_path):
    monkeypatch.setenv("XDG_STATE_HOME", str(tmp_path))
    (tmp_path / "neurowatch").mkdir()
    (tmp_path / "neurowatch" / "stream-suggestions.json").write_text(
        json.dumps({"version": 1, "dismissed": {"gate": ["high_frame_rate:main"]}}),
        encoding="utf-8",
    )
    monkeypatch.setattr(suggestion_dismissals, "_shared", None)
    store = shared_dismissals()
    assert shared_dismissals() is store
    assert store.wait_idle()
    assert store.dismissed("gate") == {"high_frame_rate:main"}
