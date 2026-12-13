"""Add Camera: a typed address finds its streams over ONVIF, else over the
usual RTSP stream addresses (``camera.discovery.detect``). A fake client
stands in for the backend."""

from __future__ import annotations

import pytest

from neurowatch.models.discovery import DetectStatus, detect_outcome_text

PASSWORD = "S3cr3t-pw!"

RUNNING = {
    "detect_id": "d1",
    "status": "running",
    "stage": "paths",
    "done": 3,
    "total": 26,
    "message": "Trying the usual Hikvision stream addresses on port 554 (4 of 26)…",
    "outcome": None,
    "method": None,
    "brand": None,
    "open_ports": [554],
    "onvif_device_url": None,
    "candidate": None,
    "streams": [],
    "main_stream_id": None,
    "sub_stream_id": None,
}

FOUND = {
    **RUNNING,
    "status": "done",
    "stage": "finished",
    "done": 3,
    "message": "Found over RTSP (Hikvision addresses on port 554).",
    "outcome": "found",
    "method": "rtsp",
    "brand": "Hikvision",
    "candidate": {
        "candidate_id": "c9",
        "address": "192.168.1.64",
        "state": "ready",
        "manufacturer": "Hikvision",
        "found_by": ["rtsp"],
    },
    "streams": [
        {
            "stream_id": "s1",
            "name": "Main stream (Hikvision address)",
            "width": 2560,
            "height": 1440,
            "encoding": "H265",
            "source": "rtsp:hikvision:/Streaming/Channels/101",
            "url": "rtsp://192.168.1.64:554/Streaming/Channels/101",
        },
        {
            "stream_id": "s2",
            "name": "Sub stream (Hikvision address)",
            "width": 640,
            "height": 360,
            "encoding": "H264",
            "source": "rtsp:hikvision:/Streaming/Channels/102",
            "url": "rtsp://192.168.1.64:554/Streaming/Channels/102",
        },
    ],
    "main_stream_id": "s1",
    "sub_stream_id": "s2",
}


def test_a_status_is_read_from_the_backend_and_tolerates_odd_fields() -> None:
    status = DetectStatus.from_dict(FOUND)
    assert not status.running
    assert (status.outcome, status.method, status.brand) == ("found", "rtsp", "Hikvision")
    assert status.open_ports == (554,)
    assert status.candidate is not None and status.candidate.candidate_id == "c9"
    assert [s.label for s in status.streams] == [
        "Main stream (Hikvision address) · 2560×1440 · H265",
        "Sub stream (Hikvision address) · 640×360 · H264",
    ]
    assert status.url_of("s2") == "rtsp://192.168.1.64:554/Streaming/Channels/102"
    assert status.url_of("nope") is None
    running = DetectStatus.from_dict(RUNNING)
    assert running.running and (running.done, running.total) == (3, 26)
    odd = DetectStatus.from_dict(
        {"status": "done", "open_ports": ["x", True, 554], "streams": "no", "done": True}
    )
    assert odd.open_ports == (554,) and odd.streams == () and odd.done == 0


@pytest.mark.parametrize(
    ("outcome", "tone", "words"),
    [
        ("credentials_rejected", "error", "stopped after 2 tries"),
        ("credentials_needed", "warning", "username and password"),
        ("password_text_needed", "warning", "Allow sending the password unencrypted"),
        ("unsupported_sign_in", "error", "Stream URLs"),
        ("no_stream_found", "warning", "port 554"),
        ("unreachable", "error", "did not answer"),
        ("timed_out", "warning", "too long"),
        ("cancelled", "muted", "Stopped."),
        ("something_new", "error", "Backend words"),
    ],
)
def test_each_outcome_has_a_plain_message(outcome: str, tone: str, words: str) -> None:
    status = DetectStatus.from_dict(
        {**RUNNING, "status": "done", "outcome": outcome, "message": "Backend words"}
    )
    got_tone, text = detect_outcome_text(status)
    assert got_tone == tone
    assert words in text
    assert PASSWORD not in text


def test_found_says_how_and_warns_when_already_added() -> None:
    assert detect_outcome_text(DetectStatus.from_dict(FOUND)) == (
        "success",
        "Found over RTSP (Hikvision addresses). Check the streams, then Add Camera.",
    )
    onvif = DetectStatus.from_dict({**FOUND, "method": "onvif"})
    assert detect_outcome_text(onvif)[1].startswith("Found over ONVIF.")
    added = DetectStatus.from_dict(
        {
            **FOUND,
            "candidate": {
                **FOUND["candidate"],  # type: ignore[dict-item]
                "state": "already_added",
                "matched_camera": {"name": "Gate"},
            },
        }
    )
    tone, text = detect_outcome_text(added)
    assert tone == "warning" and text.endswith("Added as Gate.")
    no_port = DetectStatus.from_dict(
        {**RUNNING, "status": "done", "outcome": "no_rtsp_port", "message": "tried 554, 8554"}
    )
    assert detect_outcome_text(no_port) == ("error", "tried 554, 8554")
