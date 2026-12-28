"""Performance diagnostics page.

Renders a periodic snapshot of the backend's ``stats.get_performance``
JSON-RPC response. Every value shown here is measured — the page never
fabricates zeros for missing sources. When a collector reports itself as
unavailable, the page renders the *reason* string so operators can tell
"no GPU" apart from "permission denied" apart from "backend offline".

Threading model:
- The IPC call runs on a private ``_StatsWorker(QThread)`` so the main
  Qt thread never blocks on socket I/O.
- Rendering happens back on the main thread via signal/slot.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from PySide6.QtCore import QEvent, Qt, QTimer, Signal
from PySide6.QtGui import QCloseEvent
from PySide6.QtWidgets import (
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QScrollArea,
    QSizePolicy,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.camera_health import computer_line, overview
from neurowatch.models.disk_optimization import disk_optimization_notice
from neurowatch.models.restream import RestreamStatus, clients_text
from neurowatch.models.video_decoder import acceleration_notice, h265_notice
from neurowatch.theme import (
    active_colors,
    set_button_variant,
    set_label_role,
    set_status_tone,
    settings_page_stylesheet,
)
from neurowatch.utils.network import format_bitrate
from neurowatch.utils.threads import Worker
from neurowatch.widgets.camera_diagnostics import CameraDiagnostics, themed
from neurowatch.widgets.camera_security import CameraSecuritySection

logger = logging.getLogger(__name__)


# Severity → hex color. Kept out of a stylesheet string so the color used
# for the top-of-page bottleneck banner is discoverable from tests.
_SEVERITY_COLORS = {
    "ok": "#3fbf6f",
    "warning": "#e0a020",
    "critical": "#d0453d",
}
_DEFAULT_BOTTLENECK_COLOR = "#475569"
#: A graphics card without its driver: the tray's "problem" amber.
_DRIVER_MISSING_COLOR = "#f59e0b"

_ACCEL_PRESENTATION = {
    "vaapi": (
        "▣",
        "VA-API",
        "Hardware video decoding is active through VA-API.",
        "#67e8f9",
    ),
    "nvdec": (
        "◆",
        "NVIDIA NVDEC",
        "Hardware video decoding is active on NVIDIA NVDEC.",
        "#a3e635",
    ),
    "d3d11": (
        "▣",
        "Direct3D 11",
        "Hardware video decoding is active through Direct3D 11.",
        "#67e8f9",
    ),
    "d3d12": (
        "▣",
        "Direct3D 12",
        "Hardware video decoding is active through Direct3D 12.",
        "#67e8f9",
    ),
    "qsv": (
        "▣",
        "Intel Quick Sync",
        "Hardware video decoding is active on Intel Quick Sync.",
        "#67e8f9",
    ),
    "v4l2_m2m": (
        "▤",
        "V4L2 M2M",
        "Hardware video decoding is active through V4L2 M2M.",
        "#c4b5fd",
    ),
    "software": (
        "◌",
        "CPU Decode",
        "Hardware decoding is unavailable; video is decoded in software.",
        "#fbbf24",
    ),
    "blocked": (
        "!",
        "Local live view blocked",
        "Update GStreamer to a supported runtime containing the 1.24.6 VA DMA-BUF fix.",
        "#ff8b81",
    ),
}


_RESTREAM_UNKNOWN = "Not reported by this recorder."
#: Camera streams with players listed by name; the rest are counted.
_RESTREAM_CAMERAS = 12


# ---------------------------------------------------------------------------
# Worker
# ---------------------------------------------------------------------------


class _StatsWorker(Worker):
    """Runs one ``stats.get_performance`` call (with ``stats.stream_health``
    and ``restream.status``) and emits the result."""

    snapshot_ready = Signal(object)  # dict OR Exception

    def __init__(self, factory: Callable[[], Any]) -> None:
        super().__init__()
        self._factory = factory

    def run(self) -> None:
        try:
            client = self._factory()
            result = client.call("stats.get_performance")
            if isinstance(result, dict):
                try:
                    health = client.call("stats.stream_health")
                    if isinstance(health, dict):
                        result = {**result, "stream_health": health.get("stream_health")}
                except Exception as error:
                    # An older recorder: the cards show no verdict.
                    logger.debug("No stream health: %s", error)
                try:
                    result = {**result, "restream": client.call("restream.status")}
                except Exception as error:
                    # An older recorder: the rest of the page does not need it.
                    logger.debug("No restreaming status: %s", error)
            self.snapshot_ready.emit(result)
        except Exception as e:
            self.snapshot_ready.emit(e)


# ---------------------------------------------------------------------------
# Snapshot text helpers — pure functions, unit-testable via public helpers.
# ---------------------------------------------------------------------------


def _fmt_bytes(n: int | float | None) -> str:
    if n is None:
        return "—"
    n = float(n)
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if n < 1024.0:
            return f"{n:.1f} {unit}"
        n /= 1024.0
    return f"{n:.1f} PiB"


def _fmt_pct(v: float | int | None, precision: int = 1) -> str:
    if v is None:
        return "—"
    return f"{float(v):.{precision}f}%"


def _fmt_number(v: float | int | None, precision: int = 1) -> str:
    if v is None:
        return "—"
    return f"{float(v):.{precision}f}"


# ---------------------------------------------------------------------------
# Widget
# ---------------------------------------------------------------------------


@dataclass
class _Row:
    key: QLabel
    val: QLabel


_BOTTLENECK_NAMES = {
    "cpu": "CPU",
    "gpu": "GPU",
    "ram": "Memory",
    "ipc": "IPC",
    "decode_render": "Decode/render",
    "motion": "Motion detection",
}


def _bottleneck_sentence(kind: str, severity: str, explanation: str) -> str:
    """Banner text in words, e.g. ``CPU · Critical — CPU saturated at 96%``."""
    if kind.lower() == "none":
        return explanation or "No bottleneck detected"
    name = _BOTTLENECK_NAMES.get(kind.lower(), kind.upper())
    text = f"{name} · {severity.capitalize()}"
    return f"{text} — {explanation}" if explanation else text


def restream_lines(status: RestreamStatus, names: dict[str, str]) -> list[tuple[str, str, str]]:
    """(name, players, what NeuroWatch does for it) of every address watched
    now: the combined streams (and those that cannot run), then the cameras
    with most players first."""
    lines: list[tuple[str, str, str]] = []
    for view in status.running_views:
        encoders = [f"encodes it with {view.encoder}"] if view.encoder else []
        if view.web_encoder:
            encoders.append(f"encodes it for the web with {view.web_encoder}")
        where = [clients_text(view.clients)] if view.clients or not view.on_wall else []
        where += ["on the web"] if view.web_encoder else []
        where += ["on the video wall"] if view.on_wall else []
        if view.on_wall and not encoders:
            work = "shows it on the video wall, without encoding it"
        else:
            work = f"{' and '.join(encoders) or 'is starting it'}, once for all players"
        lines.append(
            (
                view.name or view.path,
                " · ".join(where),
                f"NeuroWatch draws the cameras into one picture and {work}",
            )
        )
    for view in status.views:
        if view.state == "error":
            lines.append((view.name or view.path, "", f"Cannot run: {view.note}"))
    cameras = sorted(
        (s for s in status.streams if s.kind == "camera" and s.clients > 0),
        key=lambda s: (-s.clients, s.path),
    )
    for camera in cameras[:_RESTREAM_CAMERAS]:
        name = names.get(camera.camera_id or "", camera.name) or camera.path
        lines.append(
            (
                name + (" (sub stream)" if camera.path.endswith("/sub") else ""),
                clients_text(camera.clients),
                "Passed on as the camera sends it: no decoding, no encoding",
            )
        )
    left = len(cameras) - _RESTREAM_CAMERAS
    if left > 0:
        lines.append((f"{left} more", "", "Camera streams with players"))
    return lines


class PerformancePage(QWidget):
    """Diagnostics page: how the cameras and this computer are doing in plain
    words, then every camera. The measurements (process, RPC, decoder,
    restreaming) are behind Technical Details."""

    # Emitted on the main thread after each refresh reply (snapshot or error)
    # has been rendered into the page.
    snapshot_rendered = Signal()
    # "Test My System…": check that every camera recorded (the window opens it).
    test_system_requested = Signal()

    def __init__(
        self,
        ipc_client: Any = None,
        client_factory: Callable[[], Any] | None = None,
        refresh_interval_ms: int = 2000,
        parent: QWidget | None = None,
        security_client_factory: Callable[[], Any] | None = None,
    ) -> None:
        super().__init__(parent)
        if ipc_client is None and client_factory is None:
            raise ValueError("PerformancePage requires ipc_client or client_factory")
        self._client = ipc_client
        self._client_factory = client_factory or (lambda: ipc_client)
        self._refresh_interval_ms = int(refresh_interval_ms)
        self._active_worker: _StatsWorker | None = None
        self._last_snapshot: dict[str, Any] | None = None
        self._last_error: str | None = None
        self._names: dict[str, str] = {}
        # The camera security check, when the window gives it a recorder.
        self._security_client_factory = security_client_factory
        self._security: CameraSecuritySection | None = None

        self.setObjectName("PerformancePage")
        self._colors = active_colors()
        self.setStyleSheet(settings_page_stylesheet("PerformancePage"))
        self._build_ui()

        self._timer = QTimer(self)
        self._timer.setSingleShot(False)
        self._timer.timeout.connect(self.refresh_now)

    # ------------------------------------------------------------------
    # Public API used by main window + tests
    # ------------------------------------------------------------------

    def start_refresh(self) -> None:
        """Kick off the first refresh and start the periodic timer."""
        if self._refresh_interval_ms > 0:
            self._timer.start(self._refresh_interval_ms)
        self.refresh_now()
        # The security check is read once per opening, not every tick.
        if self._security is not None:
            self._security.load()

    def stop_refresh(self) -> None:
        self._timer.stop()
        if self._security is not None:
            self._security.stop()

    @property
    def security_section(self) -> CameraSecuritySection | None:
        """The "Camera security" section; None without a security client."""
        return self._security

    def refresh_now(self) -> None:
        """Start an asynchronous refresh; ``snapshot_rendered`` fires when done.

        Returns immediately. A request already in flight is not duplicated —
        the next timer tick picks up fresh data instead.
        """
        if self._active_worker is not None:
            return
        worker = _StatsWorker(self._client_factory)
        worker.snapshot_ready.connect(self._on_snapshot)
        worker.finished.connect(lambda w=worker: self._on_worker_finished(w))
        worker.finished.connect(worker.deleteLater)
        self._active_worker = worker
        worker.start()

    # ------------------------------------------------------------------
    # Test-oriented accessors
    # ------------------------------------------------------------------

    def snapshot_text(self) -> str:
        """Concatenated, human-readable text of the entire page.
        Used by tests to assert content without coupling to layout."""
        parts: list[str] = []
        for widget in (
            self._summary_container,
            self._process_grid_container,
            self._gpu_container,
            self._ipc_grid_container,
            self._cameras_container,
            self._restream_container,
            self._analytics_container,
            self._bottleneck_container,
        ):
            for child in widget.findChildren(QLabel):
                # A label shortened with "…" keeps its whole text in `full`.
                text = getattr(child, "full", None) or child.text()
                if text:
                    parts.append(text)
        if self._last_error is not None:
            parts.append(f"error: {self._last_error}")
        return "\n".join(parts)

    def gpu_utilization_text(self) -> str:
        return self._gpu_utilization_label.text()

    def acceleration_text(self) -> str:
        return f"{self._accel_badge_label.text()} {self._accel_detail_label.text()}"

    def bottleneck_text(self) -> str:
        return self._bottleneck_label.text()

    def summary_text(self) -> str:
        """What the page says before anything is opened."""
        labels = (
            self._headline_label,
            self._counts_label,
            self._computer_label,
            self._decoding_label,
            self._h265_label,
            self._disk_optimization_label,
        )
        return "\n".join(label.text() for label in labels if label.text())

    def bottleneck_style(self) -> str:
        return self._bottleneck_label.styleSheet()

    # ------------------------------------------------------------------
    # Rendering
    # ------------------------------------------------------------------

    def _build_ui(self) -> None:
        root = QVBoxLayout(self)
        root.setContentsMargins(24, 24, 24, 24)
        root.setSpacing(16)

        header = QHBoxLayout()
        title = QLabel("System Health")
        title.setObjectName("pageTitle")
        header.addWidget(title)
        header.addStretch(1)
        self.technical_button = QPushButton("Technical Details")
        self.technical_button.setCheckable(True)
        self.technical_button.setToolTip(
            "The recorder's processor, memory, network, video decoder and restreaming figures."
        )
        set_button_variant(self.technical_button, "secondary")
        self.technical_button.toggled.connect(self._show_technical)
        header.addWidget(self.technical_button)
        self.test_system_button = QPushButton("Test My System…")
        self.test_system_button.setToolTip(
            "Check that every camera recorded, the drive is healthy and alerts get through."
        )
        self.test_system_button.clicked.connect(self.test_system_requested.emit)
        header.addWidget(self.test_system_button)
        root.addLayout(header)

        # Scrollable body for very-many-camera deployments.
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QFrame.Shape.NoFrame)
        body = QWidget()
        body.setObjectName("performanceBody")
        body_layout = QVBoxLayout(body)
        body_layout.setContentsMargins(0, 0, 12, 0)
        body_layout.setSpacing(12)

        self._summary_container = self._labeled_section("Right now")
        summary_layout = self._summary_container.layout()
        assert summary_layout is not None
        self._headline_label = QLabel("Asking the recorder…")
        self._headline_label.setObjectName("healthHeadline")
        self._counts_label = QLabel("")
        set_label_role(self._counts_label, "hint")
        self._computer_label = QLabel("")
        self._decoding_label = QLabel("")
        set_status_tone(self._decoding_label, "warning")
        for label in (
            self._headline_label,
            self._counts_label,
            self._computer_label,
            self._decoding_label,
        ):
            label.setTextFormat(Qt.TextFormat.PlainText)
            label.setWordWrap(True)
            label.setVisible(label is self._headline_label)
            summary_layout.addWidget(label)
        # H.265 on the CPU of an ARM board whose hardware decoder it cannot use.
        self._h265_label = QLabel("")
        self._h265_label.setObjectName("h265Notice")
        self._h265_label.setWordWrap(True)
        set_status_tone(self._h265_label, "warning")
        self._h265_label.setVisible(False)
        summary_layout.addWidget(self._h265_label)
        # Disk maintenance that can reach a recording drive (Windows
        # defragmentation, Linux RAID checks, scrubs, trims and indexing):
        # running (a warning) or only scheduled (a note).
        self._disk_optimization_label = QLabel("")
        self._disk_optimization_label.setObjectName("diskOptimizationNotice")
        self._disk_optimization_label.setTextFormat(Qt.TextFormat.PlainText)
        self._disk_optimization_label.setWordWrap(True)
        set_status_tone(self._disk_optimization_label, "info")
        self._disk_optimization_label.setVisible(False)
        summary_layout.addWidget(self._disk_optimization_label)
        body_layout.addWidget(self._summary_container)

        self._technical_container = QWidget()
        technical = QVBoxLayout(self._technical_container)
        technical.setContentsMargins(0, 0, 0, 0)
        technical.setSpacing(12)
        self._technical_container.setVisible(False)
        body_layout.addWidget(self._technical_container)

        self._bottleneck_container = QWidget()
        b_layout = QVBoxLayout(self._bottleneck_container)
        b_layout.setContentsMargins(0, 0, 0, 0)
        self._bottleneck_label = QLabel("Awaiting first snapshot…")
        self._bottleneck_label.setWordWrap(True)
        self._color_bottleneck(_DEFAULT_BOTTLENECK_COLOR)
        b_layout.addWidget(self._bottleneck_label)
        technical.addWidget(self._bottleneck_container)

        # Process + IPC row.
        row = QHBoxLayout()
        self._process_grid_container = self._labeled_section("Backend process")
        self._process_grid = self._grid_of(
            self._process_grid_container,
            (
                "Backend CPU",
                "Backend RSS",
                "Backend Mem %",
                "System CPU",
                "System Memory",
                "Network down",
                "Network up",
                "Siblings",
            ),
        )
        cpu_scale_help = (
            "Top-style process CPU: 100% equals one fully used logical CPU core. "
            "Use System CPU for whole-machine utilization."
        )
        self._process_grid["Backend CPU"].key.setText("Backend CPU (one-core scale):")
        self._process_grid["Backend CPU"].key.setToolTip(cpu_scale_help)
        self._process_grid["Backend CPU"].val.setToolTip(cpu_scale_help)
        row.addWidget(
            self._process_grid_container,
            0,
            Qt.AlignmentFlag.AlignTop,
        )

        self._ipc_grid_container = self._labeled_section("RPC control plane")
        self._ipc_grid = self._grid_of(
            self._ipc_grid_container,
            (
                "Requests",
                "Messages",
                "Bytes in",
                "Bytes out",
                "Avg handler time",
                "p95 handler time",
                "Drops",
                "Backpressure",
                "In-flight",
            ),
        )
        row.addWidget(
            self._ipc_grid_container,
            0,
            Qt.AlignmentFlag.AlignTop,
        )
        technical.addLayout(row)

        # Compact decoder strip. Keeping this separate from the variable-height
        # camera list prevents a small status summary from becoming a tall,
        # mostly empty box when many cameras are present.
        self._gpu_container = self._section_frame()
        self._gpu_container.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Maximum)
        gpu_layout = QHBoxLayout(self._gpu_container)
        gpu_layout.setContentsMargins(16, 12, 16, 12)
        gpu_layout.setSpacing(10)
        decoder_heading = QLabel("Active decoder")
        decoder_heading.setObjectName("cardTitle")
        gpu_layout.addWidget(decoder_heading)
        self._accel_badge_label = QLabel("◌ Decoder unknown")
        self._accel_badge_label.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self._accel_detail_label = QLabel("Waiting for backend decoder information…")
        self._accel_detail_label.setWordWrap(True)
        self._color_acceleration(self._colors.text_muted, self._colors.text_muted)
        self._accel_detail_label.setSizePolicy(
            QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred
        )
        self._gpu_status_label = QLabel("—")
        set_label_role(self._gpu_status_label, "hint")
        self._gpu_utilization_label = QLabel("—")
        self._gpu_memory_label = QLabel("—")
        self._gpu_decoder_label = QLabel("—")
        for metric_label in (
            self._gpu_utilization_label,
            self._gpu_memory_label,
            self._gpu_decoder_label,
        ):
            set_label_role(metric_label, "hint")
        self._gpu_reason_label = QLabel("")
        self._gpu_reason_label.setWordWrap(True)
        set_status_tone(self._gpu_reason_label, "warning")
        gpu_layout.addWidget(self._accel_badge_label)
        gpu_layout.addWidget(self._accel_detail_label, stretch=1)

        telemetry_layout = QGridLayout()
        telemetry_layout.setContentsMargins(0, 0, 0, 0)
        telemetry_layout.setHorizontalSpacing(10)
        telemetry_layout.setVerticalSpacing(1)
        telemetry_layout.addWidget(self._gpu_status_label, 0, 0, 1, 2)
        telemetry_layout.addWidget(self._gpu_utilization_label, 1, 0)
        telemetry_layout.addWidget(self._gpu_decoder_label, 1, 1)
        telemetry_layout.addWidget(self._gpu_memory_label, 2, 0, 1, 2)
        telemetry_layout.addWidget(self._gpu_reason_label, 3, 0, 1, 2)
        gpu_layout.addLayout(telemetry_layout)
        technical.addWidget(self._gpu_container)

        self._cameras_container = self._labeled_section("Cameras")
        cameras_layout = self._cameras_container.layout()
        assert cameras_layout is not None
        self._camera_diagnostics = CameraDiagnostics()
        cameras_layout.addWidget(self._camera_diagnostics)
        # How to read a camera's Details; shown while any are open.
        note = QLabel(
            "Streams: green is connected, yellow is waiting or reconnecting, grey is not in "
            "use (it opens when something needs it). "
            "Rates measure incoming compressed payload, excluding network overhead. "
            "Consumers are backend subscriptions, not people; Web can serve multiple viewers. "
            "Idle connections close after a short wait. The frame buffer is compressed video "
            "shared by every consumer; a decoder box marks each place a picture is decoded, and "
            "a dashed line a plugin using the video wall's pictures instead of decoding again. "
            "Missing measurements show —."
        )
        note.setWordWrap(True)
        set_label_role(note, "hint")
        note.setVisible(False)
        self._details_note = note
        self._camera_diagnostics.details_open.connect(note.setVisible)
        cameras_layout.addWidget(note)
        body_layout.addWidget(self._cameras_container)

        self._restream_container = self._labeled_section("Restreaming")
        restream_layout = self._restream_container.layout()
        assert restream_layout is not None
        self._restream_label = QLabel(_RESTREAM_UNKNOWN)
        self._restream_label.setWordWrap(True)
        restream_layout.addWidget(self._restream_label)
        restream_rows = QWidget()
        self._restream_grid = QGridLayout(restream_rows)
        self._restream_grid.setContentsMargins(0, 0, 0, 0)
        self._restream_grid.setHorizontalSpacing(16)
        self._restream_grid.setVerticalSpacing(5)
        self._restream_grid.setColumnStretch(2, 1)
        self._restream_rows: list[tuple[QLabel, QLabel, QLabel]] = []
        restream_layout.addWidget(restream_rows)
        technical.addWidget(self._restream_container)

        if self._security_client_factory is not None:
            self._security = CameraSecuritySection(self._security_client_factory, parent=body)
            body_layout.addWidget(self._security)

        self._analytics_container = self._labeled_section("Analytics plugins")
        self._analytics_label = QLabel(
            "Analytics run in separate processes. "
            "Open Plugins to see their status and camera bindings."
        )
        self._analytics_label.setWordWrap(True)
        analytics_layout = self._analytics_container.layout()
        assert analytics_layout is not None
        analytics_layout.addWidget(self._analytics_label)
        technical.addWidget(self._analytics_container)

        # Footer with capture timestamp.
        self._captured_label = QLabel("Last capture: —")
        set_label_role(self._captured_label, "hint")
        technical.addWidget(self._captured_label)
        body_layout.addStretch(1)

        scroll.setWidget(body)
        self._scroll = scroll
        root.addWidget(scroll, stretch=1)

    def _show_technical(self, shown: bool) -> None:
        self._technical_container.setVisible(shown)
        if shown:
            self._scroll.verticalScrollBar().setValue(0)

    def _section_frame(self) -> QFrame:
        f = QFrame()
        f.setObjectName("settingsCard")
        return f

    def _labeled_section(self, heading: str) -> QWidget:
        f = self._section_frame()
        layout = QVBoxLayout(f)
        layout.setContentsMargins(16, 14, 16, 16)
        layout.setSpacing(8)
        heading_label = QLabel(heading)
        heading_label.setObjectName("cardTitle")
        layout.addWidget(heading_label)
        f.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred)
        return f

    def _grid_of(self, container: QWidget, labels: tuple[str, ...]) -> dict[str, _Row]:
        grid_widget = QWidget()
        grid = QGridLayout(grid_widget)
        grid.setContentsMargins(0, 0, 0, 0)
        grid.setHorizontalSpacing(16)
        grid.setVerticalSpacing(5)
        grid.setColumnStretch(1, 1)
        rows: dict[str, _Row] = {}
        for idx, name in enumerate(labels):
            k = QLabel(f"{name}:")
            set_label_role(k, "hint")
            v = QLabel("—")
            v.setAlignment(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter)
            grid.addWidget(k, idx, 0)
            grid.addWidget(v, idx, 1)
            rows[name] = _Row(key=k, val=v)
        container_layout = container.layout()
        assert container_layout is not None  # installed by _labeled_section
        container_layout.addWidget(grid_widget)
        return rows

    # ------------------------------------------------------------------
    # Snapshot handling
    # ------------------------------------------------------------------

    def _on_worker_finished(self, worker: _StatsWorker) -> None:
        if self._active_worker is worker:
            self._active_worker = None

    def _on_snapshot(self, payload: Any) -> None:
        if isinstance(payload, Exception):
            self._last_error = str(payload)
            self._render_error(str(payload))
        elif not isinstance(payload, dict):
            self._last_error = f"unexpected response type: {type(payload).__name__}"
            self._render_error(self._last_error)
        else:
            self._last_error = None
            self._last_snapshot = payload
            self._render_snapshot(payload)
        self.snapshot_rendered.emit()

    def _say(self, label: QLabel, text: str, tone: str | None = None) -> None:
        if label.text() != text:
            label.setText(text)
        if tone is not None and label.property("tone") != tone:
            set_status_tone(label, tone)
        label.setVisible(bool(text))

    def _render_summary(self, snap: dict[str, Any]) -> None:
        """How the cameras and this computer are doing, in plain words."""
        verdicts = self._camera_diagnostics.verdicts.values()
        tone, headline, counts = overview(verdict.level for verdict in verdicts)
        self._say(self._headline_label, headline, tone)
        self._say(self._counts_label, counts)
        tone, text = computer_line(snap.get("bottleneck"), snap.get("process"))
        self._say(self._computer_label, text, "muted" if tone == "success" else tone)
        acceleration = snap.get("video_acceleration")
        info = acceleration if isinstance(acceleration, dict) else {}
        text = ""
        if info.get("kind") == "blocked":
            text = "Live view is off on this computer. Technical Details says what to update."
        elif acceleration_notice(info) is not None:
            text = (
                "The graphics card's driver is missing, so the processor does all the video "
                "work. Technical Details says what to install."
            )
        self._say(self._decoding_label, text)
        notice = disk_optimization_notice(snap.get("disk_optimization"))
        if notice is None:
            self._say(self._disk_optimization_label, "")
        else:
            self._say(self._disk_optimization_label, notice.text, notice.tone)

    def _render_error(self, reason: str) -> None:
        self._say(self._headline_label, "The recorder is not answering", "error")
        self._say(self._counts_label, "")
        self._say(self._computer_label, "It may be starting. This page tries again by itself.")
        self._say(self._decoding_label, "")
        self._say(self._disk_optimization_label, "")
        self._bottleneck_label.setText(f"Backend unavailable: {reason}")
        self._color_bottleneck(_SEVERITY_COLORS["critical"])
        for row in self._process_grid.values():
            row.val.setText("—")
        for row in self._ipc_grid.values():
            row.val.setText("—")
        self._render_acceleration({})
        self._gpu_status_label.setText("Hardware telemetry unavailable")
        self._gpu_utilization_label.setText("—")
        self._gpu_memory_label.setText("—")
        self._gpu_decoder_label.setText("—")
        self._gpu_reason_label.setText(f"error: {reason}")
        self._captured_label.setText("Last capture: never (backend error)")

    def _render_snapshot(self, snap: dict[str, Any]) -> None:
        # Process
        proc = snap.get("process", {}) or {}
        self._process_grid["Backend CPU"].val.setText(_fmt_pct(proc.get("cpu_percent")))
        self._process_grid["Backend RSS"].val.setText(_fmt_bytes(proc.get("rss_bytes")))
        self._process_grid["Backend Mem %"].val.setText(_fmt_pct(proc.get("memory_percent")))
        self._process_grid["System CPU"].val.setText(_fmt_pct(proc.get("system_cpu_percent")))
        self._process_grid["System Memory"].val.setText(_fmt_pct(proc.get("system_memory_percent")))
        network = proc.get("network") if isinstance(proc.get("network"), dict) else {}
        self._process_grid["Network down"].val.setText(
            format_bitrate(network.get("rx_bits_per_sec")) if network else "—"
        )
        self._process_grid["Network up"].val.setText(
            format_bitrate(network.get("tx_bits_per_sec")) if network else "—"
        )
        siblings = proc.get("siblings") or []
        if siblings:
            sib_text = ", ".join(
                f"{s.get('label', '?')} (pid {s.get('pid', '?')}, "
                f"{_fmt_pct(s.get('cpu_percent'))} CPU, {_fmt_bytes(s.get('rss_bytes'))})"
                for s in siblings
            )
        else:
            sib_text = "none"
        self._process_grid["Siblings"].val.setText(sib_text)

        # IPC
        ipc = snap.get("ipc", {}) or {}
        self._ipc_grid["Requests"].val.setText(str(ipc.get("requests_total", 0)))
        self._ipc_grid["Messages"].val.setText(str(ipc.get("messages_total", 0)))
        self._ipc_grid["Bytes in"].val.setText(_fmt_bytes(ipc.get("bytes_in_total")))
        self._ipc_grid["Bytes out"].val.setText(_fmt_bytes(ipc.get("bytes_out_total")))
        self._ipc_grid["Avg handler time"].val.setText(
            f"{_fmt_number(ipc.get('avg_latency_ms'))} ms"
        )
        self._ipc_grid["p95 handler time"].val.setText(
            f"{_fmt_number(ipc.get('p95_latency_ms'))} ms"
        )
        self._ipc_grid["Drops"].val.setText(str(ipc.get("drops_total", 0)))
        self._ipc_grid["Backpressure"].val.setText(str(ipc.get("backpressure_events_total", 0)))
        self._ipc_grid["In-flight"].val.setText(str(ipc.get("inflight", 0)))

        # Active decoder and optional GPU telemetry are intentionally separate:
        # VA-API can be actively decoding even when its driver exposes no live
        # utilization counters.
        self._render_acceleration(snap.get("video_acceleration") or {})
        h265 = h265_notice(
            snap.get("video_acceleration"), snap.get("stream_connections"), self._names
        )
        self._h265_label.setText(h265)
        self._h265_label.setVisible(bool(h265))

        # GPU telemetry
        gpu = snap.get("gpu", {}) or {}
        status = gpu.get("status")
        if status == "available":
            metrics = gpu.get("metrics") or {}
            name = metrics.get("name", "GPU")
            source = metrics.get("source", "?")
            self._gpu_status_label.setText(f"Telemetry device: {name}")
            util = metrics.get("utilization_percent")
            self._gpu_utilization_label.setText(
                f"Utilization: {_fmt_pct(util)}" if util is not None else "Utilization: unavailable"
            )
            used = metrics.get("memory_used_bytes")
            total = metrics.get("memory_total_bytes")
            if used is not None and total is not None:
                self._gpu_memory_label.setText(f"Memory: {_fmt_bytes(used)} / {_fmt_bytes(total)}")
            else:
                self._gpu_memory_label.setText("Memory: unavailable")
            dec = metrics.get("decoder_utilization_percent")
            self._gpu_decoder_label.setText(
                f"Decoder: {_fmt_pct(dec)}" if dec is not None else "Decoder: unavailable"
            )
            self._gpu_reason_label.setText(f"Metrics source: {source}")
            set_status_tone(self._gpu_reason_label, "muted")
        else:
            reason = gpu.get("reason") or "no GPU counter source detected"
            self._gpu_status_label.setText("Hardware telemetry unavailable")
            # Explicitly clear — do NOT show fabricated 0%.
            self._gpu_utilization_label.setText("Utilization: —")
            self._gpu_memory_label.setText("Memory: —")
            self._gpu_decoder_label.setText("Decoder: —")
            self._gpu_reason_label.setText(reason)
            set_status_tone(self._gpu_reason_label, "warning")

        raw = snap.get("restream")
        restream = RestreamStatus.from_json(raw) if isinstance(raw, dict) else None
        self._render_restream(restream)

        # Cameras
        self._camera_diagnostics.update_snapshot(
            snap.get("cameras") or [],
            snap.get("stream_connections"),
            self._names,
            plugin_consumers=snap.get("plugin_stream_consumers"),
            decoder=(snap.get("video_acceleration") or {}).get("label"),
            restream=restream,
            stream_health=snap.get("stream_health"),
        )

        self._render_summary(snap)

        # Bottleneck
        b = snap.get("bottleneck", {}) or {}
        kind = str(b.get("kind", "none"))
        severity = str(b.get("severity", "ok")).lower()
        explanation = str(b.get("explanation", ""))
        color = _SEVERITY_COLORS.get(severity, _DEFAULT_BOTTLENECK_COLOR)
        self._bottleneck_label.setText(_bottleneck_sentence(kind, severity, explanation))
        self._color_bottleneck(color)

        captured = str(snap.get("captured_at_utc", "—"))
        self._captured_label.setText(f"Last capture: {captured}")

    def _render_restream(self, status: RestreamStatus | None) -> None:
        """The server's state, then what each watched address costs."""
        if status is None:
            self._restream_label.setText(_RESTREAM_UNKNOWN)
            set_status_tone(self._restream_label, "muted")
            lines: list[tuple[str, str, str]] = []
        else:
            off = status.state == "off"
            self._restream_label.setText("Off." if off else status.text)
            set_status_tone(self._restream_label, status.tone)
            lines = restream_lines(status, self._names)
        while len(self._restream_rows) < len(lines):
            row = (QLabel(), QLabel(), QLabel())
            for column, label in enumerate(row):
                label.setTextFormat(Qt.TextFormat.PlainText)
                self._restream_grid.addWidget(label, len(self._restream_rows), column)
            row[2].setWordWrap(True)
            set_label_role(row[2], "hint")
            self._restream_rows.append(row)
        for index, row in enumerate(self._restream_rows):
            texts = lines[index] if index < len(lines) else ("", "", "")
            for label, text in zip(row, texts, strict=True):
                label.setText(text)
                label.setVisible(index < len(lines))

    def _render_acceleration(self, acceleration: object) -> None:
        info = acceleration if isinstance(acceleration, dict) else {}
        kind = str(info.get("kind", "unknown")).lower()
        icon, label, detail, color = _ACCEL_PRESENTATION.get(
            kind,
            (
                "◌",
                "Decoder unknown",
                "The backend did not report its active video decoder.",
                self._colors.text_muted,
            ),
        )
        detail_color = self._colors.text_muted
        notice = acceleration_notice(info)
        reason = info.get("reason")
        if notice is not None:
            # A graphics card that can decode video, without its driver: which
            # card, what is missing, the packages to install.
            icon, label, color = "⚠", "CPU Decode — GPU driver missing", _DRIVER_MISSING_COLOR
            detail_color = _DRIVER_MISSING_COLOR
            lines = [f"Graphics card: {notice.card}", notice.text]
            if notice.detail:
                lines += ["Packages to install:", notice.detail]
            detail = "\n".join(lines)
        elif kind == "software" and isinstance(reason, str) and reason:
            detail = reason  # e.g. the graphics card is not available until sign-in
        elif kind == "software" and info.get("decoder_preference") == "software":
            detail = "Video is decoded in software: CPU only is chosen in Settings → Video Wall."
        self._accel_badge_label.setText(f"{icon} {label}")
        self._accel_badge_label.setAccessibleName(f"Video acceleration: {label}")
        warning = info.get("decoder_preference_warning")
        if isinstance(warning, str) and warning:
            detail = f"{detail} {warning}"  # the chosen decoder is not on this computer
        self._accel_detail_label.setText(detail)
        self._color_acceleration(color, detail_color)

    # -- look -----------------------------------------------------------

    def _color_bottleneck(self, background: str) -> None:
        self._bottleneck_label.setStyleSheet(
            "font-size: 13px; font-weight: 600; padding: 8px 12px; color: #ffffff; "
            f"background: {background}; border-radius: 8px;"
        )

    def _color_acceleration(self, badge: str, detail: str) -> None:
        self._accel_badge_label.setStyleSheet(
            f"color: {themed(badge)}; background: transparent; border: none; "
            "font-size: 13px; font-weight: 700; padding: 0 4px;"
        )
        self._accel_detail_label.setStyleSheet(f"font-size: 12px; color: {themed(detail)};")

    def changeEvent(self, event: QEvent) -> None:
        # The app's style changed: follow it when that was a theme change.
        if event.type() == QEvent.Type.StyleChange and active_colors() != self._colors:
            self._colors = active_colors()
            # Not while Qt is still restyling these very widgets.
            QTimer.singleShot(0, self, self._apply_theme)
        super().changeEvent(event)

    def _apply_theme(self) -> None:
        self.setStyleSheet(settings_page_stylesheet("PerformancePage"))
        old, self._camera_diagnostics = self._camera_diagnostics, CameraDiagnostics()
        layout = self._cameras_container.layout()
        assert layout is not None  # installed by _labeled_section
        layout.replaceWidget(old, self._camera_diagnostics)
        self._camera_diagnostics.restore_view(old)
        self._camera_diagnostics.details_open.connect(self._details_note.setVisible)
        self._details_note.setVisible(False)
        old.setParent(None)
        old.deleteLater()
        if self._last_snapshot is not None:
            self._render_snapshot(self._last_snapshot)
        if self._last_error is not None:
            self._render_error(self._last_error)
        elif self._last_snapshot is None:
            self._render_acceleration({})

    def set_camera_names(self, names: dict[str, str]) -> None:
        """Show cameras by name rather than by id."""
        if names == self._names:
            return  # sent again after every camera change
        self._names = dict(names)
        if self._last_snapshot is not None:
            self._render_snapshot(self._last_snapshot)
        if self._security is not None:
            self._security.set_camera_names(self._names)

    def _name(self, camera_id: object) -> str:
        return self._names.get(str(camera_id), str(camera_id or "?"))

    def closeEvent(self, event: QCloseEvent) -> None:
        self.stop_refresh()
        if self._security is not None:
            self._security.shutdown()
        worker = self._active_worker
        if worker is not None:
            # Drop the late reply: the page is going away.
            try:
                worker.snapshot_ready.disconnect(self._on_snapshot)
            except (RuntimeError, TypeError):
                pass
            worker.wait()
            self._active_worker = None
        super().closeEvent(event)
