"""Behavior tests for the performance diagnostics page.

These tests use pytest-qt to drive a real ``PerformancePage`` widget with a
stubbed IPC client. Nothing here depends on a live backend, live camera, or
real hardware — the client is a plain object with a ``call`` method.
"""

from __future__ import annotations

import threading
from typing import Any

import pytest
from PySide6.QtWidgets import QSizePolicy

from neurowatch.widgets.performance_page import PerformancePage


def _wait_render(qtbot, page, timeout_ms: int = 2000):
    """Fire refresh_now and wait for the render signal.

    The production refresh path is non-blocking, so tests must observe the
    ``snapshot_rendered`` signal to know when the widget has consumed the
    reply — never call ``worker.wait()`` or ``processEvents()`` on the main
    thread.
    """
    with qtbot.waitSignal(page.snapshot_rendered, timeout=timeout_ms):
        page.refresh_now()


class _StubClient:
    """Minimal SyncIpcClient stand-in that records calls and returns queued responses."""

    def __init__(self, responses: list[Any] | Any = None) -> None:
        if responses is None:
            responses = []
        if not isinstance(responses, list):
            responses = [responses]
        self._responses = list(responses)
        self.calls: list[tuple[str, dict | None]] = []
        self.restream: dict[str, Any] | None = None
        self.stream_health: list[dict[str, Any]] | None = None

    def call(self, method: str, params: dict | None = None) -> Any:
        if method == "stats.stream_health":
            if self.stream_health is None:
                raise RuntimeError("an older recorder")
            return {"stream_health": self.stream_health}
        if method == "restream.status":
            if self.restream is None:
                raise RuntimeError("an older recorder")
            return self.restream
        self.calls.append((method, params))
        if not self._responses:
            raise RuntimeError("no queued response")
        head = self._responses.pop(0)
        if isinstance(head, Exception):
            raise head
        return head


def test_analytics_status_is_available_on_the_plugins_page(qtbot):
    page = PerformancePage(ipc_client=_StubClient(_snapshot()))
    qtbot.addWidget(page)
    _wait_render(qtbot, page)
    assert "Analytics run in separate processes" in page.snapshot_text()


def _snapshot(**overrides: Any) -> dict:
    base: dict = {
        "captured_at_utc": "2026-09-16T12:00:00Z",
        "video_acceleration": {
            "kind": "nvdec",
            "label": "NVDEC",
            "hardware": True,
        },
        "process": {
            "cpu_percent": 12.5,
            "rss_bytes": 268_435_456,
            "memory_percent": 3.1,
            "system_cpu_percent": 40.0,
            "system_memory_percent": 55.0,
            "siblings": [
                {"label": "nw-backend", "pid": 42, "cpu_percent": 12.5, "rss_bytes": 268_435_456}
            ],
        },
        "gpu": {
            "status": "available",
            "metrics": {
                "name": "NVIDIA Test GPU",
                "source": "nvidia-smi",
                "utilization_percent": 30.0,
                "memory_used_bytes": 1_073_741_824,
                "memory_total_bytes": 8_589_934_592,
                "decoder_utilization_percent": 20.0,
            },
        },
        "ipc": {
            "requests_total": 8,
            "messages_total": 8,
            "bytes_in_total": 1024,
            "bytes_out_total": 4096,
            "avg_latency_ms": 2.1,
            "p95_latency_ms": 4.7,
            "drops_total": 0,
            "backpressure_events_total": 0,
            "inflight": 0,
        },
        "cameras": [
            {
                "camera_id": "cam-1",
                "renderer_fps": None,
                "decoder_fps": 25.0,
                "renderer_drops": 0,
                "decoder_drops": 0,
                "end_to_end_latency_ms": 41.0,
                "state": "streaming",
            }
        ],
        "bottleneck": {
            "kind": "none",
            "severity": "ok",
            "explanation": "all monitored subsystems within normal range",
        },
    }
    base.update(overrides)
    return base


def test_performance_page_renders_process_and_ipc_fields(qtbot):
    client = _StubClient(_snapshot())
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    text = page.snapshot_text()
    assert "12.5" in text, "backend CPU% must be shown"
    assert "256" in text or "268" in text, "RSS must be shown in MB or bytes: got {text!r}"
    assert "55" in text, "system memory% must be shown"
    assert "2.1" in text, "avg IPC latency must be shown"
    assert "4.7" in text, "p95 IPC latency must be shown"


def test_performance_page_renders_gpu_when_available(qtbot):
    client = _StubClient(_snapshot())
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    text = page.snapshot_text()
    assert "NVIDIA Test GPU" in text
    assert "nvidia-smi" in text
    assert "30" in text  # utilization
    assert "NVIDIA NVDEC" in page.acceleration_text()
    assert "hardware video decoding is active" in page.acceleration_text().lower()
    assert "border: none" in page._accel_badge_label.styleSheet()
    assert "background: transparent" in page._accel_badge_label.styleSheet()
    assert page._gpu_container.sizePolicy().verticalPolicy() == QSizePolicy.Policy.Maximum, (
        "decoder summary must remain compact instead of stretching with camera health"
    )


def test_performance_page_reports_blocked_local_live_view(qtbot):
    client = _StubClient(
        _snapshot(
            video_acceleration={
                "kind": "blocked",
                "label": "Live view blocked — update GStreamer",
                "hardware": False,
                "available": False,
            }
        )
    )
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    assert "Local live view blocked" in page.acceleration_text()
    assert "1.24.6" in page.acceleration_text()


_DRIVER_MISSING = {
    "kind": "software",
    "label": "Software (avdec)",
    "hardware": False,
    "available": True,
    "reason": (
        "This PC has Intel graphics that can decode video, but its VA-API driver (iHD)"
        " isn't installed, so video is decoded on the CPU."
    ),
    "reason_code": "VAAPI_DRIVER_MISSING",
    "cause": "driver_not_installed",
    "gpu": {
        "vendor": "Intel",
        "kernel_driver": "i915",
        "render_node": "/dev/dri/renderD128",
        "va_driver": "iHD",
    },
    "suggested_packages": {
        "deb": ["intel-media-va-driver"],
        "rpm": ["libva-intel-media-driver"],
        "arch": ["intel-media-driver"],
    },
}


def test_a_graphics_card_without_its_driver_names_the_card_and_the_packages(qtbot):
    client = _StubClient(_snapshot(video_acceleration=_DRIVER_MISSING))
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    text = page.acceleration_text()
    assert "GPU driver missing" in page._accel_badge_label.text()
    assert "Graphics card: Intel (i915, /dev/dri/renderD128)" in text
    assert "VA-API driver (iHD) isn't installed" in text
    assert "Debian/Ubuntu: intel-media-va-driver" in text
    assert "Fedora: libva-intel-media-driver" in text
    assert "Arch: intel-media-driver" in text
    assert "#f59e0b" in page._accel_badge_label.styleSheet(), "amber, a warning"
    assert "#f59e0b" in page._accel_detail_label.styleSheet()


def test_performance_page_shows_vaapi_available_with_unknown_counters(qtbot):
    snap = _snapshot(
        video_acceleration={
            "kind": "vaapi",
            "label": "VA-API",
            "hardware": True,
        },
        gpu={
            "status": "available",
            "metrics": {
                "name": "VA-API device",
                "source": "vaapi",
                "utilization_percent": None,
                "memory_used_bytes": None,
                "memory_total_bytes": None,
                "decoder_utilization_percent": None,
            },
        },
    )
    client = _StubClient(snap)
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    text = page.snapshot_text().lower()
    assert "va-api device" in text
    assert "source: vaapi" in text
    assert "gpu: unavailable" not in text
    assert page.gpu_utilization_text() == "Utilization: unavailable"
    assert "VA-API" in page.acceleration_text()


def test_performance_page_shows_gpu_unavailable_with_reason(qtbot):
    snap = _snapshot(gpu={"status": "unavailable", "reason": "no supported GPU counter source"})
    client = _StubClient(snap)
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    text = page.snapshot_text().lower()
    assert "unavailable" in text
    assert "no supported gpu counter source" in text
    # No fabricated numbers — no fake 0% GPU utilization shown as a real value.
    assert "0%" not in page.gpu_utilization_text()


def test_performance_page_renders_per_camera_health(qtbot):
    client = _StubClient(_snapshot())
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    text = page.snapshot_text()
    assert "cam-1" in text
    assert "Connected" in text
    page._camera_diagnostics.cards["cam-1"].details_button.click()
    text = page.snapshot_text()
    assert "25.0 fps" in text
    assert "streaming" in text.lower()


def test_the_page_says_in_plain_words_how_things_are_first(qtbot):
    page = PerformancePage(ipc_client=_StubClient(_snapshot()), refresh_interval_ms=0)
    qtbot.addWidget(page)
    page.show()
    _wait_render(qtbot, page)
    assert page.summary_text() == (
        "Your camera is working\n"
        "This computer keeps up with the work (processor 40% used, memory 55% used)."
    )
    assert not page._process_grid_container.isVisible(), "the figures wait for a click"
    assert not page._details_note.isVisible()
    page.technical_button.click()
    assert page._process_grid_container.isVisible() and page._gpu_container.isVisible()
    page._camera_diagnostics.cards["cam-1"].details_button.click()
    assert page._details_note.isVisible()

    page._on_snapshot(_snapshot(
        cameras=[{"camera_id": "cam-1", "state": "offline"},
                 {"camera_id": "cam-2", "state": "streaming"}],
        bottleneck={"kind": "ram", "severity": "critical", "explanation": "memory at 97%"},
    ))
    said = page.summary_text()
    assert "1 of 2 cameras needs a look\n1 not connected · 1 working well" in said
    assert "running low on memory" in said
    page._on_snapshot(RuntimeError("backend not reachable"))
    assert "The recorder is not answering" in page.summary_text()


def test_performance_page_shows_bottleneck_severity_and_explanation(qtbot):
    snap = _snapshot(
        bottleneck={
            "kind": "cpu",
            "severity": "critical",
            "explanation": "CPU saturated at 96% — pipelines will drop frames",
        }
    )
    client = _StubClient(snap)
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    b_text = page.bottleneck_text()
    assert "cpu" in b_text.lower()
    assert "critical" in b_text.lower()
    assert "96%" in b_text


def test_performance_page_shows_error_state_on_ipc_failure(qtbot):
    client = _StubClient(RuntimeError("backend not reachable"))
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    text = page.snapshot_text().lower()
    assert "error" in text or "unavailable" in text
    assert "backend not reachable" in page.snapshot_text()


def test_performance_page_periodic_refresh_triggers_call(qtbot):
    # Two snapshots — one for the first refresh, one for the timer-driven refresh.
    snap1 = _snapshot()
    snap2 = _snapshot(bottleneck={"kind": "ipc", "severity": "warning", "explanation": "slow"})
    client = _StubClient([snap1, snap2])
    page = PerformancePage(ipc_client=client, refresh_interval_ms=50)
    qtbot.addWidget(page)

    page.start_refresh()
    # The timer-driven refresh is asynchronous: wait for the second snapshot
    # to be *rendered*, not merely requested.
    qtbot.waitUntil(lambda: page.bottleneck_text().lower().startswith("ipc"), timeout=1500)
    page.stop_refresh()

    assert len(client.calls) >= 2
    assert client.calls[0][0] == "stats.get_performance"


def test_performance_page_calls_client_with_stats_get_performance(qtbot):
    client = _StubClient(_snapshot())
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    assert client.calls, "refresh must invoke the IPC client"
    method, params = client.calls[0]
    assert method == "stats.get_performance"
    # Bounded, credential-free: params are empty or None.
    assert params in (None, {}), f"stats method should not receive params, got {params!r}"


@pytest.mark.parametrize(
    "severity, expected_color_hex_substring",
    [
        ("ok", "#3fbf6f"),
        ("warning", "#e0a020"),
        ("critical", "#d0453d"),
    ],
)
def test_performance_page_bottleneck_color_reflects_severity(
    qtbot, severity, expected_color_hex_substring
):
    snap = _snapshot(bottleneck={"kind": "cpu", "severity": severity, "explanation": "test"})
    client = _StubClient(snap)
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)

    _wait_render(qtbot, page)

    assert expected_color_hex_substring.lower() in page.bottleneck_style().lower(), (
        f"severity {severity} should render with color {expected_color_hex_substring}"
    )


def test_performance_page_refresh_does_not_block_main_thread(qtbot):
    """A slow backend must not freeze the UI: refresh_now returns while the
    IPC call is still in flight, and the render arrives later via signal."""
    release = threading.Event()
    entered = threading.Event()

    class _SlowClient(_StubClient):
        def call(self, method: str, params: dict | None = None) -> Any:
            entered.set()
            release.wait(timeout=5)
            return super().call(method, params)

    client = _SlowClient(_snapshot())
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)
    rendered: list[bool] = []
    page.snapshot_rendered.connect(lambda: rendered.append(True))

    try:
        page.refresh_now()
        assert entered.wait(timeout=2), "worker never issued the IPC call"
        assert rendered == [], "refresh_now must not wait for the backend reply"
        assert "NVIDIA Test GPU" not in page.snapshot_text()
    finally:
        release.set()

    qtbot.waitUntil(lambda: rendered == [True], timeout=2000)
    assert "NVIDIA Test GPU" in page.snapshot_text()


def test_stream_connections_show_roles_rates_and_disconnected_streams(qtbot):
    snap = _snapshot(
        stream_connections=[
            {
                "camera_id": "cam-1",
                "stream": "main",
                "state": "streaming",
                "consumers": 2,
                "roles": {"recording": 1, "browser": 1},
                "video_bps": 2_000_000,
                "audio_bps": 64_000,
                "fps": 25.0,
                "buffer_bytes": 1_048_576,
                "buffer_units": 25,
                "queue_drops": 3,
            },
            {
                "camera_id": "cam-1",
                "stream": "sub",
                "state": "disconnected",
                "consumers": 0,
                "roles": {},
                "buffer_bytes": 0,
                "buffer_units": 0,
                "queue_drops": 0,
            },
        ]
    )
    page = PerformancePage(ipc_client=_StubClient(snap), refresh_interval_ms=0)
    qtbot.addWidget(page)
    page.set_camera_names({"cam-1": "Gate"})
    _wait_render(qtbot, page)
    page._camera_diagnostics.cards["cam-1"].details_button.click()
    text = page.snapshot_text()
    for value in (
        "Gate",
        "Main",
        "Sub",
        "2 consumers",
        "Recording",
        "Web",
        "Frame buffer",
        "2 Mbps",
        "64 Kbps",
        "Not in use",
        "1.0 MiB · 25 frames · 3 drops",
    ):
        assert value in text, (value, text)


def test_the_stream_health_check_renders_with_and_without_the_field(qtbot):
    rows = [{"camera_id": "cam-1", "stream": "main", "state": "streaming", "consumers": 1,
             "roles": {"recording": 1}}]
    health = [{
        "camera_id": "cam-1", "status": "advisory",
        "findings": [{"code": "long_keyframe_interval", "severity": "advisory",
                      "stream": "main",
                      "summary": "Keyframe every 5.0 s: the picture comes back slowly.",
                      "advice": "Set the keyframe interval to 1 to 2 seconds."}],
        "streams": [{"stream": "main", "state": "streaming", "gop_samples": 12,
                     "keyframe_interval_s": {"latest": 5, "average": 5, "min": 5, "max": 5}}],
    }]
    client = _StubClient(_snapshot(stream_connections=rows))
    client.stream_health = health
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)
    page.set_camera_names({"cam-1": "Gate"})
    _wait_render(qtbot, page)
    text = page.snapshot_text()
    assert "Could be better" in text and "Full pictures come too rarely" in text
    assert "Keyframe" not in text, "the measurements are behind Details"
    page._camera_diagnostics.cards["cam-1"].details_button.click()
    text = page.snapshot_text()
    assert "Keyframe every 5.0 s" in text
    assert "Keyframe 5.0 s" in text

    older = PerformancePage(ipc_client=_StubClient(_snapshot(stream_connections=rows)),
                            refresh_interval_ms=0)
    qtbot.addWidget(older)
    older.set_camera_names({"cam-1": "Gate"})
    _wait_render(qtbot, older)
    text = older.snapshot_text()
    assert "Gate" in text
    assert "Could be better" not in text and "Checking…" not in text


def test_h265_on_the_cpu_of_an_arm_board_is_said_with_the_cameras(qtbot):
    rows = [
        {"camera_id": "gate", "stream": "main", "codec": "h265", "roles": {"desktop": 1}},
        {"camera_id": "yard", "stream": "main", "codec": "h264", "roles": {"desktop": 1}},
    ]
    v4l2 = {"kind": "v4l2_m2m", "label": "V4L2", "hardware": True}
    client = _StubClient(_snapshot(video_acceleration=v4l2, stream_connections=rows))
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)
    page.set_camera_names({"gate": "Front gate", "yard": "Yard"})
    _wait_render(qtbot, page)
    assert page._h265_label.isVisibleTo(page)
    assert "hardware decoder for H.264 only" in page._h265_label.text()
    assert "Cameras: Front gate." in page._h265_label.text()

    client = _StubClient(_snapshot(stream_connections=rows))
    other = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(other)
    _wait_render(qtbot, other)
    assert not other._h265_label.isVisibleTo(other), "NVDEC decodes H.265"


def _render_next(qtbot, page):
    """``_wait_render`` once the previous refresh's worker has finished, so
    back-to-back renders never find a request still in flight."""
    qtbot.waitUntil(lambda: page._active_worker is None, timeout=2000)
    _wait_render(qtbot, page)


def test_windows_defragmentation_is_a_warning_while_it_runs_and_a_note_when_scheduled(qtbot):
    running = {
        "state": "running",
        "text": "Windows disk defragmentation (Optimize Drives) is running on this computer.",
        "drives": [{"path": "D:\\", "media": "hard_disk"}],
    }
    client = _StubClient(
        [
            _snapshot(disk_optimization=running),
            _snapshot(disk_optimization={"state": "scheduled", "text": "Scheduled every week."}),
            _snapshot(),
            RuntimeError("recorder gone"),
        ]
    )
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)
    label = page._disk_optimization_label

    _render_next(qtbot, page)
    assert label.isVisibleTo(page)
    assert label.property("tone") == "warning"
    assert label.text() == running["text"]
    assert running["text"] in page.summary_text()

    _render_next(qtbot, page)
    assert label.isVisibleTo(page)
    assert label.property("tone") == "info"
    assert label.text() == "Scheduled every week."

    # An older recorder, another system, or nothing to say: no notice.
    _render_next(qtbot, page)
    assert not label.isVisibleTo(page)
    assert "defragmentation" not in page.summary_text()

    page._say(label, "left over", "warning")
    _render_next(qtbot, page)
    assert not label.isVisibleTo(page), "cleared while the recorder does not answer"


def test_linux_maintenance_shows_the_recorders_linux_words(qtbot):
    # The recorder's words on Linux (``linux_tests.rs`` pins them in full).
    scheduled = (
        "Disk maintenance is scheduled on this computer: fstrim.timer (trims the drives' "
        "unused space). When it runs, it can interrupt or slow continuous video recording: it "
        "keeps the disk busy, so writing video has to wait its turn and can stall. Recording "
        "drive: /var/lib/neurowatch on /dev/nvme0n1p2. fstrim: run it less often or at a "
        "quiet time (sudo systemctl edit fstrim.timer), or leave the recording filesystem out "
        "by adding the mount option X-fstrim.notrim to it in /etc/fstab."
    )
    running = (
        "Disk maintenance is running on this computer: RAID array md0 is checking its disks "
        "(12.3% done). It can interrupt or slow continuous video recording: it keeps the disk "
        "busy, so writing video has to wait its turn and can stall. Recording drive: "
        "/srv/recordings on /dev/md0. RAID checks keep the array healthy: let this one "
        "finish, and schedule them for a quiet time (the mdadm checkarray cron job or the "
        "mdcheck timer) rather than turning them off."
    )
    client = _StubClient(
        [
            _snapshot(
                disk_optimization={
                    "state": "scheduled",
                    "text": scheduled,
                    "drives": [{"path": "/var/lib/neurowatch on /dev/nvme0n1p2", "media": "ssd"}],
                    "jobs": ["fstrim.timer"],
                }
            ),
            _snapshot(
                disk_optimization={
                    "state": "running",
                    "text": running,
                    "drives": [{"path": "/srv/recordings on /dev/md0", "media": "hard_disk"}],
                    "jobs": ["RAID array md0 is checking its disks (12.3% done)"],
                }
            ),
        ]
    )
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)
    label = page._disk_optimization_label

    _render_next(qtbot, page)
    assert label.isVisibleTo(page)
    assert label.property("tone") == "info"
    assert label.text() == scheduled
    assert "X-fstrim.notrim" in page.summary_text()

    _render_next(qtbot, page)
    assert label.property("tone") == "warning"
    assert label.text() == running


def test_a_malformed_defragmentation_value_shows_nothing(qtbot):
    client = _StubClient(_snapshot(disk_optimization={"state": "running", "text": 42}))
    page = PerformancePage(ipc_client=client, refresh_interval_ms=0)
    qtbot.addWidget(page)
    _wait_render(qtbot, page)
    assert not page._disk_optimization_label.isVisibleTo(page)


def _restream(streams: list[dict[str, Any]], state: str = "running") -> dict[str, Any]:
    total = sum(s["clients"] for s in streams)
    bind = "0.0.0.0:8555" if state == "running" else None
    return {"state": state, "bind": bind, "port": 8555, "total_clients": total, "streams": streams}


def test_restreaming_says_who_watches_and_what_it_costs(qtbot):
    client = _StubClient([_snapshot(), _snapshot(), _snapshot()])
    page = PerformancePage(ipc_client=client)
    qtbot.addWidget(page)
    _wait_render(qtbot, page)
    assert "Not reported by this recorder." in page.snapshot_text()
    view = {"path": "/views/stitched", "kind": "view", "name": "Stitched View", "id": "s1"}
    cameras = [
        {
            "path": f"/cameras/c{i}" + ("/sub" if i == 0 else ""),
            "kind": "camera",
            "name": f"C{i}",
            "camera_id": f"c{i}",
            "clients": 20 - i,
        }
        for i in range(15)
    ]
    broken = {"path": "", "kind": "view", "name": "Old", "id": "s2", "state": "error"}
    broken |= {"clients": 0, "detail": "Its settings cannot be read"}
    client.restream = _restream([{**view, "clients": 1, "encoder": "VA-API"}, broken, *cameras])
    _wait_render(qtbot, page)
    text = page.snapshot_text()
    assert "Running on 0.0.0.0:8555" in text
    assert "encodes it with VA-API, once for all players" in text
    assert "Cannot run: Its settings cannot be read." in text
    assert "C0 (sub stream)" in text and "20 clients" in text
    assert "no decoding, no encoding" in text
    assert "3 more" in text and "C13" not in text, "a long list is counted, not listed"
    client.restream = _restream([{**view, "clients": 0, "encoder": None}], "off")
    _wait_render(qtbot, page)
    assert not any(label.isVisibleTo(page) for row in page._restream_rows for label in row)


def test_the_camera_security_section_is_built_only_with_its_client(qtbot):
    page = PerformancePage(ipc_client=_StubClient(_snapshot()), refresh_interval_ms=0)
    qtbot.addWidget(page)
    assert page.security_section is None

    secure = PerformancePage(
        ipc_client=_StubClient([_snapshot(), _snapshot()]),
        refresh_interval_ms=0,
        security_client_factory=_StubClient,
    )
    qtbot.addWidget(secure)
    section = secure.security_section
    assert section is not None
    # Read once each time the view opens, not on the stats timer.
    with qtbot.waitSignal(section.reports_rendered, timeout=2000):
        secure.start_refresh()
    secure.set_camera_names({"cam-1": "Garden"})
    assert section._names == {"cam-1": "Garden"}
    secure.stop_refresh()
    secure.close()
    assert not section.is_busy()
