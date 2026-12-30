"""Add / Edit camera dialog — Search network, ONVIF lookup and Advanced modes.

Network search and ONVIF run in the backend (``camera.discovery.*``), the
same service the web portal uses; this dialog only shows its answers.
"""

from __future__ import annotations

import base64
import ipaddress
import logging
from collections.abc import Iterable
from urllib.parse import quote as url_quote
from urllib.parse import unquote as url_unquote

from PySide6.QtCore import QPointF, QRectF, QSize, Qt, QTimer, Signal
from PySide6.QtGui import QColor, QPainter, QPaintEvent, QPen, QPixmap, QShowEvent
from PySide6.QtWidgets import (
    QBoxLayout,
    QButtonGroup,
    QCheckBox,
    QComboBox,
    QDialog,
    QDialogButtonBox,
    QFileDialog,
    QFormLayout,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QHeaderView,
    QLabel,
    QLineEdit,
    QListWidget,
    QListWidgetItem,
    QMenu,
    QPlainTextEdit,
    QPushButton,
    QRadioButton,
    QScrollArea,
    QSpinBox,
    QStackedWidget,
    QTableWidget,
    QTableWidgetItem,
    QTabWidget,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.confirm import confirm_action
from neurowatch.dialogs.first_password_dialog import SET, FirstPasswordDialog
from neurowatch.dialogs.ip_fix_dialog import IpFixDialog
from neurowatch.dialogs.talk_page import TalkPage
from neurowatch.ipc.auth import may
from neurowatch.ipc.sync_client import BackendOfflineError, IpcError, SyncIpcClient
from neurowatch.models import bulk_add, camera_brands, watermark
from neurowatch.models.camera import (
    CameraConfig,
    CameraRecordingConfig,
    CameraStream,
    DiscoveryIdentity,
    LocalRecordingDest,
    hardware_identity,
)
from neurowatch.models.camera_credentials import HIDDEN_VALUE_NOT_SAVED, has_hidden_address
from neurowatch.models.camera_first_password import USERNAME as FIRST_USERNAME
from neurowatch.models.camera_first_password import needs_first_password
from neurowatch.models.camera_move import AUTO_FOLLOW_TEXT, AUTO_FOLLOW_TIP
from neurowatch.models.certificate import (
    SKIP_CHECK_DETAIL,
    SKIP_CHECK_TEXT,
    CertificateState,
    format_fingerprint,
    is_rtsps,
)
from neurowatch.models.discovery import (
    AUTO_ENABLE_OUTCOMES,
    SUPPORTED_BRANDS_TEXT,
    AutoEnableOffer,
    Candidate,
    DetectStatus,
    IpFixPlan,
    IpFixStatus,
    RangeSuggestion,
    SetupStatus,
    StreamChoice,
    check_range,
    detect_outcome_text,
    discovered_streams,
    media_summary,
    onvif_failure_may_fall_back,
    parse_range,
    range_suggestions,
    same_mac,
    setup_outcome_text,
    widen_to_network,
)
from neurowatch.models.motion import (
    camera_event_topics,
    camera_events_status,
    uses_camera_events,
    with_camera_events,
)
from neurowatch.models.privacy import masks_problem
from neurowatch.models.recording_policy import policy_problem
from neurowatch.theme import (
    active_colors,
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
    themed_menu,
)
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.forms import PageGap, StatusLine, align_labels
from neurowatch.utils.screens import screen_of
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.privacy_mask_editor import PrivacyMaskEditor
from neurowatch.widgets.recording_policy import RecordingPolicyEditor
from neurowatch.widgets.setup_progress import SetupProgress
from neurowatch.widgets.window_chrome import (
    card_overlay,
    chrome_size_hint,
    install_dialog_chrome,
    positions_windows,
)

logger = logging.getLogger(__name__)


#: Address prefixes of USB cameras on this computer: Linux (V4L2) and
#: Windows (Media Foundation). The backend reads the same forms.
LOCAL_DEVICE_PREFIXES = ("/dev/video", "mfvideo:")


#: JSON-RPC "method not found": an older recorder.
_METHOD_NOT_FOUND = -32601
#: The port box's default (the usual ONVIF port): not sent to a stream check,
#: which tries it for ONVIF anyway and never asks a web port over RTSP.
_DEFAULT_ONVIF_PORT = 80


def _is_local_device(url: str) -> bool:
    """True for USB cameras on this computer, which take no credentials."""
    return url.strip().startswith(LOCAL_DEVICE_PREFIXES)


def _inject_creds(url: str, user: str, password: str) -> str:
    """Embed user:password@ into a URL if credentials are given and not already present."""
    if not user or "://" not in url:
        return url
    scheme, rest = url.split("://", 1)
    if "@" in rest:
        return url  # already embedded
    enc_u = url_quote(user, safe="")
    enc_p = url_quote(password, safe="")
    return f"{scheme}://{enc_u}:{enc_p}@{rest}" if enc_p else f"{scheme}://{enc_u}@{rest}"


def _manual_streams(
    url: str, sub_url: str, extra: list[str], known: list[CameraStream]
) -> list[CameraStream]:
    """Stream list for URLs entered by hand: main, sub, then the rest.

    Empty when there is nothing beyond main and sub and no earlier list to
    keep (their built-in options cover it). Name and resolution carry over
    from ``known`` by URL.
    """
    if not extra and not known:
        return []
    by_url = {s.url: s for s in known}
    urls = list(dict.fromkeys(u for u in [url, sub_url, *extra] if u))
    streams: list[CameraStream] = []
    for index, stream_url in enumerate(urls):
        previous = by_url.get(stream_url)
        streams.append(
            CameraStream(
                id=str(index + 1),
                url=stream_url,
                name=previous.name if previous else "",
                width=previous.width if previous else None,
                height=previous.height if previous else None,
            )
        )
    return streams


def _authority_end(rest: str) -> int:
    """Where the authority of ``rest`` (a URL after ``://``) ends: at its
    path, query or fragment, so an ``@`` in ``?user=me@example.com`` is not
    taken for a login."""
    ends = [index for index in (rest.find(c) for c in "/?#") if index >= 0]
    return min(ends, default=len(rest))


def _split_credentials(url: str) -> tuple[str, str, str]:
    """(url without ``user:password@``, user, password)."""
    if "://" not in url:
        return url, "", ""
    scheme, rest = url.split("://", 1)
    end = _authority_end(rest)
    authority, tail = rest[:end], rest[end:]
    if "@" not in authority:
        return url, "", ""
    userinfo, host = authority.rsplit("@", 1)
    user, _, password = userinfo.partition(":")
    return f"{scheme}://{host}{tail}", url_unquote(user), url_unquote(password)


def _url_host_port(url: str) -> tuple[str, int | None]:
    """The host of a URL (no credentials) and its port, if it names one."""
    if "://" not in url:
        return "", None
    rest = url.split("://", 1)[1]
    authority = rest[: _authority_end(rest)].rsplit("@", 1)[-1]
    if authority.startswith("["):
        host, _, rest = authority[1:].partition("]")
        port = rest[1:] if rest.startswith(":") else ""
    else:
        host, _, port = authority.partition(":")
    return host, int(port) if port.isdigit() else None


def _saved_stream_choices(cam: CameraConfig) -> list[StreamChoice]:
    """A camera's saved streams, to choose from again without asking the camera."""
    streams = cam.streams or [s for s in cam.stream_options() if s.url]
    return [
        StreamChoice(
            stream_id=s.id,
            name=s.name,
            width=s.width,
            height=s.height,
            url=_split_credentials(s.url)[0],
        )
        for s in streams
        if s.url
    ]


def _address_key(address: str) -> tuple[int, int | str]:
    """Sorts IPv4 addresses by number (192.168.1.9 before 192.168.1.10)."""
    try:
        return (0, int(ipaddress.IPv4Address(address)))
    except ValueError:
        return (1, address)


def _password_b64(password: str) -> str:
    return base64.b64encode(password.encode()).decode() if password else ""


# ---------------------------------------------------------------------------
# Background workers — every backend call runs off the main thread.
# Network search and ONVIF run in the backend (camera.discovery.*).
# ---------------------------------------------------------------------------


#: The camera dialog's tabs that are named in code.
USB_TAB = "USB Camera"
#: "&&" is one "&" on screen: Qt reads a single one as a keyboard shortcut.
PLUGINS_TAB = "Plugins && Events"
DECODING_TAB = "Decoding"
TALK_TAB = "Talk"
PRIVACY_TAB = "Privacy"


def _page_scroll(page: QWidget) -> QScrollArea:
    """A settings page in a scroll area of its own (the dialog stays on screen)."""
    scroll = QScrollArea()
    scroll.setWidgetResizable(True)
    scroll.setFrameShape(QFrame.Shape.NoFrame)
    scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
    scroll.setWidget(page)
    return scroll


class _RpcWorker(Worker):
    """Runs one backend call."""

    done = Signal(object)  # result, or Exception

    def __init__(self, endpoint: str | None, method: str, params: dict | None = None) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._method = method
        self._params = params or {}

    def run(self) -> None:
        try:
            self.done.emit(SyncIpcClient(endpoint=self._endpoint).call(self._method, self._params))
        except Exception as e:
            self.done.emit(e)


class _StreamsWorker(Worker):
    """Finds a device by address (unless it came from a search), then reads
    its streams with the credentials given for it."""

    done = Signal(object)  # camera.discovery.profiles result, or Exception

    def __init__(
        self,
        endpoint: str | None,
        candidate_id: str | None,
        host: str,
        port: int,
        username: str,
        password: str,
        allow_password_text: bool = False,
        camera_id: str | None = None,
    ) -> None:
        super().__init__()
        self._allow_password_text = allow_password_text
        self._endpoint = endpoint
        self._candidate_id = candidate_id
        self._host = host
        self._port = port
        self._username = username
        self._password = password
        # A saved camera asked again without a new password: the recorder
        # uses its saved login, at the camera's own address only.
        self._camera_id = camera_id

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            candidate_id = self._candidate_id
            if not candidate_id:
                found = client.call(
                    "camera.discovery.lookup", {"address": self._host, "port": self._port}
                )
                candidate_id = str(found["candidate"]["candidate_id"])
            params: dict = {"candidate_id": candidate_id}
            if self._username:
                params["username"] = self._username
                params["password_b64"] = _password_b64(self._password)
                if self._allow_password_text:
                    params["allow_password_text"] = True
            if self._camera_id and not self._password:
                params["camera_id"] = self._camera_id
            self.done.emit(client.call("camera.discovery.profiles", params))
        except Exception as e:
            self.done.emit(e)


class _PolledJobWorker(Worker):
    """Starts a background job in the recorder and polls it until it ends or
    is stopped (a stop sends one cancel, then waits a few polls for the
    recorder to end it). Never blocks the UI thread."""

    progress = Signal(object)  # status dict
    done = Signal(object)  # final status dict, or Exception

    POLL_MS = 400
    #: After a stop, how many more polls wait for the backend to end it.
    STOP_POLLS = 20
    START = ""
    STATUS = ""
    CANCEL = ""
    ID_KEY = ""

    def __init__(self) -> None:
        super().__init__()
        self._endpoint: str | None = None
        self._stopping = False

    def stop(self) -> None:
        self._stopping = True

    def _start_params(self) -> dict:
        raise NotImplementedError

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            status = client.call(self.START, self._start_params())
            self.progress.emit(status)
            job_id = str(status[self.ID_KEY])
            cancel_sent = False
            polls_after_stop = 0
            while status.get("status") == "running":
                for _ in range(self.POLL_MS // 100):
                    if self._stopping:
                        break
                    self.msleep(100)
                if self._stopping:
                    if not cancel_sent:
                        cancel_sent = True
                        try:
                            client.call(self.CANCEL, {self.ID_KEY: job_id}, timeout=2.0)
                        except Exception as e:  # the backend ends it by itself anyway
                            logger.debug("%s failed: %s", self.CANCEL, e)
                    else:
                        self.msleep(100)
                    polls_after_stop += 1
                    if polls_after_stop > self.STOP_POLLS:
                        break
                status = client.call(self.STATUS, {self.ID_KEY: job_id})
                self.progress.emit(status)
            self.done.emit(status)
        except Exception as e:
            self.done.emit(e)


class _DetectWorker(_PolledJobWorker):
    """Finds a typed-in camera's streams (``camera.discovery.detect``): ONVIF
    first, else the usual RTSP stream addresses. Polls until it ends or is
    stopped; the password goes only into the start request."""

    START = "camera.discovery.detect"
    STATUS = "camera.discovery.detect_status"
    CANCEL = "camera.discovery.detect_cancel"
    ID_KEY = "detect_id"

    def __init__(
        self,
        endpoint: str | None,
        host: str,
        port: int,
        username: str,
        password: str,
        allow_password_text: bool = False,
        camera_id: str | None = None,
    ) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._host = host
        self._port = port
        self._username = username
        self._password = password
        self._allow_password_text = allow_password_text
        # As in ``_StreamsWorker``: the saved login, used by the recorder.
        self._camera_id = camera_id

    def _start_params(self) -> dict:
        params: dict = {"address": self._host}
        if self._port and self._port != _DEFAULT_ONVIF_PORT:
            params["port"] = self._port
        if self._username:
            params["username"] = self._username
            params["password_b64"] = _password_b64(self._password)
            if self._allow_password_text:
                params["allow_password_text"] = True
        if self._camera_id and not self._password:
            params["camera_id"] = self._camera_id
        # Not kept once sent.
        self._password = ""
        return params


class _SetupWorker(_PolledJobWorker):
    """Turns a Reolink or EZVIZ camera's local RTSP (and ONVIF) on
    (``camera.setup.*``), only after the operator confirmed it. Polls until it
    ends or is stopped; the password goes only into the start request."""

    START = "camera.setup.start"
    STATUS = "camera.setup.status"
    CANCEL = "camera.setup.cancel"
    ID_KEY = "setup_id"

    def __init__(
        self,
        endpoint: str | None,
        host: str,
        brand: str,
        username: str,
        password: str,
        allow_password_text: bool = False,
        camera_id: str | None = None,
    ) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._host = host
        self._brand = brand
        self._username = username
        self._password = password
        self._allow_password_text = allow_password_text
        self._camera_id = camera_id

    def _start_params(self) -> dict:
        params: dict = {"address": self._host, "brand": self._brand, "confirmed": True}
        if self._username:
            params["username"] = self._username
            params["password_b64"] = _password_b64(self._password)
        if self._allow_password_text:
            # Reolink: sign in over plain HTTP when its HTTPS port is closed.
            params["allow_password_text"] = True
        if self._camera_id and not self._password:
            params["camera_id"] = self._camera_id
        # Not kept once sent.
        self._password = ""
        return params


class _BatchWorker(Worker):
    """Signs in to the ticked cameras with one login and, when ``add``, adds
    each with the streams the backend picks; a few at a time."""

    row = Signal(str, str, str, object)  # candidate_id, phase, detail, added camera dict
    #: How many cameras are contacted at once.
    PARALLEL = 4

    def __init__(
        self,
        endpoint: str | None,
        jobs: list[tuple[str, str]],  # (candidate_id, name)
        username: str,
        password: str,
        *,
        add: bool,
        record: bool,
    ) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._jobs = jobs
        self._username = username
        self._password = password
        self._add = add
        self._record = record

    def run(self) -> None:
        from concurrent.futures import ThreadPoolExecutor

        with ThreadPoolExecutor(max_workers=self.PARALLEL) as pool:
            for job in self._jobs:
                pool.submit(self._one, *job)

    def _one(self, candidate_id: str, name: str) -> None:
        if self.isInterruptionRequested():
            return
        client = SyncIpcClient(endpoint=self._endpoint)
        self.row.emit(candidate_id, bulk_add.CHECKING, "", None)
        params: dict = {"candidate_id": candidate_id}
        if self._username:
            params["username"] = self._username
            params["password_b64"] = _password_b64(self._password)
        try:
            found = client.call("camera.discovery.profiles", params)
        except Exception as e:  # IpcError or the backend going away
            message = getattr(e, "message", str(e))
            self.row.emit(candidate_id, bulk_add.phase_for_error(message), message, None)
            return
        if not isinstance(found, dict) or not found.get("main_stream_id"):
            self.row.emit(candidate_id, bulk_add.NO_STREAMS, "", None)
            return
        detail = bulk_add.stream_detail(found)
        if not self._add or self.isInterruptionRequested():
            self.row.emit(candidate_id, bulk_add.SIGNED_IN, detail, None)
            return
        self.row.emit(candidate_id, bulk_add.ADDING, detail, None)
        request = {
            "candidate_id": candidate_id,
            "main_stream_id": found["main_stream_id"],
            "name": name,
            "record": self._record,
        }
        if found.get("sub_stream_id"):
            request["sub_stream_id"] = found["sub_stream_id"]
        try:
            camera = client.call("camera.discovery.add", request)
        except Exception as e:
            self.row.emit(candidate_id, bulk_add.FAILED, getattr(e, "message", str(e)), None)
            return
        self.row.emit(candidate_id, bulk_add.ADDED, detail, camera)


class _ScanWorker(Worker):
    """Starts a network search and polls it until it ends or is stopped."""

    progress = Signal(object)  # camera.discovery.results dict
    done = Signal(object)  # final results dict, or Exception

    POLL_MS = 1200

    def __init__(self, endpoint: str | None, scope: dict) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._scope = scope
        self._stopping = False

    def stop(self) -> None:
        self._stopping = True

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            results = client.call("camera.discovery.start", self._scope)
            self.progress.emit(results)
            scan_id = results["scan_id"]
            while results.get("status") == "running":
                for _ in range(self.POLL_MS // 100):
                    if self._stopping:
                        break
                    self.msleep(100)
                if self._stopping:
                    client.call("camera.discovery.cancel", {"scan_id": scan_id})
                results = client.call("camera.discovery.results", {"scan_id": scan_id})
                self.progress.emit(results)
                if self._stopping:
                    break
            self.done.emit(results)
        except Exception as e:
            self.done.emit(e)


class _IpFixWorker(Worker):
    """Changes a wrong-subnet camera's address (``camera.discovery.ip_fix``)
    and polls the change until it ends or is stopped. The password goes
    only into the start request."""

    progress = Signal(object)  # camera.discovery.ip_fix_status dict
    done = Signal(object)  # final status dict, or Exception

    POLL_MS = 500
    #: Polls before giving up on hearing the end (the recorder ends a change
    #: within seconds).
    MAX_POLLS = 240

    def __init__(self, endpoint: str | None, params: dict, password: str) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._params = params
        self._password = password
        self._stopping = False

    def stop(self) -> None:
        self._stopping = True

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            params = {**self._params, "password_b64": _password_b64(self._password)}
            self._password = ""
            status = client.call("camera.discovery.ip_fix", params)
            self.progress.emit(status)
            fix_id = status["fix_id"]
            cancelled = False
            polls = 0
            while status.get("state") == "running" and polls < self.MAX_POLLS:
                polls += 1
                for _ in range(self.POLL_MS // 100):
                    if self._stopping:
                        break
                    self.msleep(100)
                if self._stopping and not cancelled:
                    cancelled = True
                    client.call("camera.discovery.ip_fix_cancel", {"fix_id": fix_id})
                status = client.call("camera.discovery.ip_fix_status", {"fix_id": fix_id})
                self.progress.emit(status)
            self.done.emit(status)
        except Exception as e:
            self.done.emit(e)


class _TestWorker(Worker):
    """Runs camera.test IPC call off the main thread."""

    result = Signal(object)

    def __init__(
        self,
        url: str,
        username: str = "",
        password_b64: str = "",
        endpoint: str | None = None,
        camera_id: str | None = None,
    ) -> None:
        super().__init__()
        self._url = url
        self._username = username
        self._password_b64 = password_b64
        self._endpoint = endpoint
        # A saved camera: without a new password the recorder adds its saved
        # login, and either way the saved values of the address's hidden
        # credential parameters, for the camera's own address only.
        self._camera_id = camera_id

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            # This dialog shows the test picture: an explicit desktop preview.
            params: dict = {"url": self._url, "preview": True}
            if self._username:
                params["username"] = self._username
            if self._password_b64:
                params["password_b64"] = self._password_b64
            if self._camera_id:
                params["camera_id"] = self._camera_id
            self.result.emit(client.call("camera.test", params))
        except Exception as e:
            self.result.emit(e)


# ---------------------------------------------------------------------------
# Dialog
# ---------------------------------------------------------------------------


class _SearchGlyph(QWidget):
    """A magnifier drawn in the theme's muted colour (no icon files needed)."""

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setFixedSize(QSize(40, 40))
        self.searching = False

    def paintEvent(self, _event: QPaintEvent) -> None:
        colors = active_colors()
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
        color = QColor(colors.accent if self.searching else colors.text_muted)
        pen = QPen(color, 2.5)
        pen.setCapStyle(Qt.PenCapStyle.RoundCap)
        painter.setPen(pen)
        painter.setBrush(Qt.BrushStyle.NoBrush)
        painter.drawEllipse(QRectF(7, 7, 19, 19))
        painter.drawLine(QPointF(23.5, 23.5), QPointF(32, 32))
        painter.end()


class _EmptyResults(QFrame):
    """What the search list shows instead of an empty table."""

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("emptyState")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(24, 16, 24, 16)
        layout.setSpacing(6)
        layout.addStretch(1)
        self._glyph = _SearchGlyph()
        layout.addWidget(self._glyph, alignment=Qt.AlignmentFlag.AlignHCenter)
        self.title = QLabel()
        self.title.setObjectName("emptyTitle")
        self.title.setAlignment(Qt.AlignmentFlag.AlignCenter)
        layout.addWidget(self.title)
        self.detail = QLabel()
        self.detail.setObjectName("emptyDetail")
        self.detail.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self.detail.setWordWrap(True)
        layout.addWidget(self.detail)

        self._actions = QWidget()
        actions = QHBoxLayout(self._actions)
        actions.setContentsMargins(0, 6, 0, 0)
        actions.setSpacing(8)
        actions.addStretch(1)
        self.search_again = QPushButton("Search Again")
        set_button_variant(self.search_again, "primary")
        self.lookup = QPushButton("Look Up by Address")
        set_button_variant(self.lookup, "secondary")
        self.manual = QPushButton("Enter Stream URL")
        set_button_variant(self.manual, "secondary")
        for button in (self.search_again, self.lookup, self.manual):
            actions.addWidget(button)
        actions.addStretch(1)
        layout.addWidget(self._actions)
        layout.addStretch(1)

    def show_state(
        self, title: str, detail: str, *, actions: bool = False, searching: bool = False
    ) -> None:
        self.title.setText(title)
        self.detail.setText(detail)
        self.detail.setVisible(bool(detail))
        self._actions.setVisible(actions)
        self._glyph.searching = searching
        self._glyph.update()


class AddEditCameraDialog(QDialog):
    """Modal dialog for creating or editing a CameraConfig.

    Search tab  — search the recorder's network for ONVIF cameras (adding only).
    USB Camera tab — the cameras plugged into this computer, by name, with
                  a picture of the one chosen (adding only).
    Camera tab  — name and credentials, then the streams: found over ONVIF
                  (address → Load Streams → main and grid stream) or entered
                  as URLs. The chosen method is what Save uses, whichever tab
                  is showing; an edited camera keeps its saved streams and
                  password unless they are changed.
    Recording, Motion tabs — the camera's other settings.
    """

    recording_policy_copied = Signal(object, object)

    def __init__(
        self,
        camera: CameraConfig | None = None,
        parent: QWidget | None = None,
        ipc_endpoint: str | None = None,
        existing_names: Iterable[str] = (),
        records_all_cameras: bool = False,
        watermark_default: bool = False,
    ) -> None:
        super().__init__(parent)
        #: The recorder's export watermark setting, which ``inherit`` follows.
        self._watermark_default = watermark_default
        self._watermark_mode = watermark.camera_mode(camera.watermark if camera else None)
        self._endpoint = ipc_endpoint or None
        #: Names in use, so cameras added from a search get distinct ones.
        self._camera_names: set[str] = set(existing_names)
        self._is_edit = camera is not None
        #: Settings → Recording records every camera: this camera's own
        #: choice is kept but has no effect, so the box cannot change it.
        self._records_all = records_all_cameras
        # A new camera records unless the operator unticks it (2026-12-02: one
        # added by hand used to start not recording, found only by its missing
        # footage); an edited camera keeps its saved choice (`_load`).
        self._saved_local_enabled = not self._is_edit
        self.setWindowTitle("Edit Camera" if self._is_edit else "Add Camera")
        # One width for every tab: the motion and schedule editors need room.
        self.setMinimumWidth(840)
        self.setModal(True)
        apply_dialog_theme(self)

        self._test_worker: _TestWorker | None = None
        self._streams_worker: _StreamsWorker | None = None
        self._detect_worker: _DetectWorker | None = None
        # What the last stream check of a typed address found: (host, the
        # ONVIF device service that accepted the password, or None, and
        # whether ONVIF refused the password).
        self._detected: tuple[str, str | None, bool] | None = None
        # Turning a Reolink or EZVIZ camera's RTSP on, after a confirmation.
        self._setup_worker: _SetupWorker | None = None
        # What a stream check offered to turn on, if anything.
        self._auto_enable_offer: AutoEnableOffer | None = None
        # The maker the recorder identified (or a search result named).
        self._detected_brand: str | None = None
        # A search result loaded over ONVIF: (host, port) to check at the
        # usual RTSP addresses if ONVIF does not answer.
        self._pick_fallback: tuple[str, int] | None = None
        # Whether the streams listed were just read from the camera (their
        # audio and PTZ are then known).
        self._media_known = False
        self._scan_worker: _ScanWorker | None = None
        # Fix IP: the plan being fetched, the change being made, and the
        # camera (by MAC) to find again once it moved.
        self._fix_plan_worker: _RpcWorker | None = None
        self._fix_worker: _IpFixWorker | None = None
        self._fix_plan: IpFixPlan | None = None
        self._fixed_mac: str | None = None
        # A camera that just got its first password, until it is found again.
        self._new_password_mac: str | None = None
        self._fix_status_is_hint = False
        self._interfaces_worker: _RpcWorker | None = None
        # The USB cameras on this computer, asked for by "USB camera…".
        self._usb_worker: _RpcWorker | None = None
        self._usb_menu: QMenu | None = None
        # The address chosen from that menu: while it is the main URL, the
        # camera is that USB camera and keeps no network identity.
        self._usb_address: str | None = None
        # The USB Camera tab's list, and the address its picture is of.
        self._usb_list_worker: _RpcWorker | None = None
        self._usb_tested: str | None = None
        # Search tab: the ticked cameras, their progress, and those added.
        self._batch_worker: _BatchWorker | None = None
        self._ticked: dict[str, bool] = {}
        self._progress: dict[str, bulk_add.RowProgress] = {}
        self._added: list[dict] = []
        self._batch_ids: list[str] = []
        self._batch_adds = False
        # The device the ONVIF tab reads, when it came from a search or lookup.
        self._candidate: Candidate | None = None
        # The search result chosen with Set Up Manually: read over ONVIF only.
        self._search_pick: Candidate | None = None
        self._discovered: list[StreamChoice] = []
        # Streams of the camera being edited, so names and resolutions survive
        # an edit in the Advanced tab.
        self._original_streams: list[CameraStream] = list(camera.streams) if camera else []
        self._camera_id: str | None = camera.id if camera else None
        # The recorder has a password saved for the camera being edited. It
        # never sends it: it is kept unless a new one is typed (or the
        # username cleared), and checks of the camera name it by id.
        self._has_password: bool = camera.has_password if camera else False
        self._original_discovery: DiscoveryIdentity | None = camera.discovery if camera else None
        # Main and grid stream URLs to keep selected when streams load again.
        self._keep_choice: tuple[str | None, str | None] = (None, None)
        # Settings this dialog does not show, kept as they were.
        self._motion: dict = dict(camera.motion) if camera else {}
        #: Streams decoded all the time for plugins (``always_decode``).
        self._always_decode: list[str] = list(camera.always_decode) if camera else []
        self._onvif: dict | None = camera.onvif if camera else None
        # rtsps:// certificate trust: what the camera's config says until the
        # recorder answers (``camera.certificate.status``).
        pinned = camera.tls.get("pinned_sha256") if camera else None
        self._cert_state = CertificateState(pinned=pinned if isinstance(pinned, str) else None)
        self._cert_worker: _RpcWorker | None = None
        self._motion_worker: _RpcWorker | None = None
        self._policy_worker: _RpcWorker | None = None
        self._record_action_worker: _RpcWorker | None = None
        self._record_action = ""
        #: The Privacy tab asked for the camera's picture (once, when shown).
        self._privacy_picture_asked = False
        self._recording_policy = {
            key: getattr(camera.recording, key) if camera else None
            for key in (
                "mode",
                "weekly_rules",
                "event_pre_sec",
                "event_post_sec",
                "non_event_keep_hours",
            )
        }

        layout = install_dialog_chrome(self, "Edit camera" if self._is_edit else "Add camera")
        subtitle = QLabel(
            "Change how NeuroWatch connects to this camera, how it records, what it detects, "
            "and how it is decoded."
            if self._is_edit
            else "Search the network for cameras, use one plugged into this computer, or enter "
            "a camera's address."
        )
        subtitle.setObjectName("dialogSubtitle")
        layout.addWidget(subtitle)

        # ── Tab widget ──────────────────────────────────────────────────────
        self._tabs = QTabWidget()
        self._search_tab: QWidget | None = None
        self._usb_tab: QWidget | None = None
        if not self._is_edit:
            self._search_tab = self._build_search_tab()
            self._tabs.addTab(self._search_tab, "Search Network")
            self._usb_tab = self._build_usb_tab()
            self._tabs.addTab(self._usb_tab, USB_TAB)
        self._camera_tab = self._build_camera_tab()
        self._tabs.addTab(self._camera_tab, "Camera")
        self._tabs.addTab(self._build_recording_tab(), "Recording")
        # Only for a camera that is there to talk through; it saves by itself.
        self._talk_page: TalkPage | None = None
        if camera is not None and camera.url.startswith(("rtsp://", "rtsps://")):
            self._talk_page = TalkPage(self._endpoint, camera.id)
            self._tabs.addTab(_page_scroll(self._talk_page), TALK_TAB)
        self._tabs.addTab(self._build_privacy_tab(camera), PRIVACY_TAB)
        # What the camera detects itself (ONVIF events) and the analytics
        # plugins that analyse it; decoding for plugins is a tab of its own.
        self._tabs.addTab(self._build_motion_tab(), PLUGINS_TAB)
        self._tabs.addTab(self._build_decoding_tab(), DECODING_TAB)
        # Every tab stays in sight beside the connection test: the dialog is as
        # wide as they need rather than hiding some behind scroll arrows.
        self._tabs.setUsesScrollButtons(False)

        # ── Connection test: below the tabs, or beside them on a short screen ──
        self._test_panel = QWidget()
        test_layout = QVBoxLayout(self._test_panel)
        test_layout.setContentsMargins(0, 0, 0, 0)
        test_layout.setSpacing(10)
        self._preview = QLabel("No preview")
        self._preview.setFixedSize(320, 180)
        self._preview.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self._preview.setObjectName("previewSurface")
        self._preview.setAccessibleName("Connection test preview")
        test_layout.addWidget(self._preview, alignment=Qt.AlignmentFlag.AlignHCenter)

        self._status_label = QLabel()
        self._status_label.setWordWrap(True)
        test_layout.addWidget(self._status_label)

        self._test_btn = QPushButton("Test Connection")
        set_button_variant(self._test_btn, "secondary")
        self._test_btn.clicked.connect(self._on_test)
        test_layout.addWidget(self._test_btn)
        test_layout.addStretch(1)

        self._body = QBoxLayout(QBoxLayout.Direction.TopToBottom)
        self._body.setSpacing(16)
        self._body.addWidget(self._tabs, stretch=1)
        self._body.addWidget(self._test_panel)
        layout.addLayout(self._body)

        buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel
        )
        self._ok_btn = buttons.button(QDialogButtonBox.StandardButton.Ok)
        self._ok_btn.setText("Save Changes" if self._is_edit else "Add Camera")
        buttons.accepted.connect(self._on_accept)
        buttons.rejected.connect(self.reject)
        style_button_box(buttons)
        layout.addWidget(buttons)

        self._tabs.currentChanged.connect(lambda _index: self._on_tab_changed())
        self._motion_timer = QTimer(self)
        self._motion_timer.setInterval(2000)
        self._motion_timer.timeout.connect(self._poll_motion_if_visible)
        self._motion_timer.start()
        self._on_tab_changed()

        # Pre-fill if editing; edits open on the Camera tab.
        if camera:
            self._fill(camera)
            self._tabs.setCurrentWidget(self._camera_tab)
            if is_rtsps(camera.url):
                self._load_certificate_status()
        self._interfaces_loaded = False

    #: Share of the screen's height the stacked layout may use before the
    #: connection test moves beside the tabs.
    STACKED_SCREEN_SHARE = 0.85

    def setVisible(self, visible: bool) -> None:  # noqa: N802
        # Decided before showing, so the dialog opens at its final size and
        # is centred with it.
        if visible and not self.isVisible():
            self.fit_to_screen()
        super().setVisible(visible)

    def fit_to_screen(self) -> None:
        """Stack the connection test under the tabs when that fits the
        screen's height, else put it beside them."""
        self._set_direction(QBoxLayout.Direction.TopToBottom)
        stacked = chrome_size_hint(self).height()
        # Only a shown connection test can move beside the tabs.
        wide = (
            not self._test_panel.isHidden()
            and stacked > self._available_height() * self.STACKED_SCREEN_SHARE
        )
        if wide:
            self._set_direction(QBoxLayout.Direction.LeftToRight)
        self.setProperty("columns", 2 if wide else 1)

    def _set_direction(self, direction: QBoxLayout.Direction) -> None:
        self._body.setDirection(direction)
        # Every enclosing layout caches its size: measure the new arrangement.
        widget: QWidget | None = self._test_panel
        while widget is not None:
            layout = widget.layout()
            if layout is not None:
                layout.invalidate()
            widget.updateGeometry()  # its parent layout caches its size too
            if widget is self:
                break
            widget = widget.parentWidget()
        self._body.invalidate()

    def _available_height(self) -> int:
        screen = screen_of(self.parentWidget() or self)
        return screen.availableGeometry().height() if screen is not None else 10_000

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        # The recorder's networks are listed once the dialog is on screen.
        if self._search_tab is not None and not self._interfaces_loaded:
            self._interfaces_loaded = True
            self._load_interfaces()
        self._load_motion_status()

    # ------------------------------------------------------------------
    # Search tab
    # ------------------------------------------------------------------

    def _build_search_tab(self) -> QWidget:
        w = QWidget()
        vl = QVBoxLayout(w)
        vl.setSpacing(8)

        hint = QLabel(
            "Find the cameras on the recorder's network (ONVIF, Hikvision, Dahua, Xiongmai, "
            "and any device with its RTSP port open), tick the ones to add, and add them all "
            "with one login. Nothing is sent until you click Search."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        self._brands_label = QLabel(SUPPORTED_BRANDS_TEXT)
        self._brands_label.setWordWrap(True)
        set_label_role(self._brands_label, "hint")
        hints = QVBoxLayout()
        hints.setSpacing(4)
        hints.addWidget(hint)
        hints.addWidget(self._brands_label)
        top = QHBoxLayout()
        top.setSpacing(12)
        top.addLayout(hints, stretch=1)
        self._add_usb_btn = QPushButton("Add a USB Camera")
        self._add_usb_btn.setToolTip("Use a camera plugged into this computer")
        set_button_variant(self._add_usb_btn, "secondary")
        self._add_usb_btn.clicked.connect(self._show_usb_tab)
        top.addWidget(self._add_usb_btn, alignment=Qt.AlignmentFlag.AlignTop)
        vl.addLayout(top)

        row = QHBoxLayout()
        self._net_combo = QComboBox()
        self._net_combo.setAccessibleName("Network to search")
        self._net_combo.addItem("This recorder's network", {"scope": "current"})
        self._net_combo.addItem("Another range…", {"scope": "cidr"})
        self._net_combo.currentIndexChanged.connect(self._on_network_changed)
        row.addWidget(self._net_combo, stretch=1)
        self._range_edit = QLineEdit()
        self._range_edit.setPlaceholderText("192.168.1.x, 192.168.1.10-50 or 192.168.1.64")
        self._range_edit.setToolTip(
            "A network (192.168.1.x or 192.168.1.0/24), a range (192.168.1.10-50) or "
            "one address; separate several with commas. At most 1024 addresses."
        )
        self._range_edit.setAccessibleName("Range to search")
        self._range_edit.setVisible(False)
        self._range_edit.returnPressed.connect(self._on_search)
        self._range_edit.textChanged.connect(self._on_range_edited)
        row.addWidget(self._range_edit, stretch=1)
        self._search_btn = QPushButton("Search")
        set_button_variant(self._search_btn, "primary")
        self._search_btn.clicked.connect(self._on_search)
        row.addWidget(self._search_btn)
        vl.addLayout(row)
        vl.addWidget(self._build_range_help())

        self._search_status = QLabel()
        self._search_status.setWordWrap(True)
        vl.addWidget(self._search_status)

        self._results_table = QTableWidget(0, 4)
        self._results_table.setHorizontalHeaderLabels(["Device", "Address", "Status", "MAC"])
        self._results_table.setSelectionBehavior(QTableWidget.SelectionBehavior.SelectRows)
        self._results_table.setSelectionMode(QTableWidget.SelectionMode.SingleSelection)
        self._results_table.setEditTriggers(QTableWidget.EditTrigger.NoEditTriggers)
        self._results_table.setShowGrid(False)
        self._results_table.setAlternatingRowColors(True)
        self._results_table.verticalHeader().setVisible(False)
        header = self._results_table.horizontalHeader()
        header.setHighlightSections(False)
        header.setDefaultAlignment(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter)
        # The device name takes the spare width; address and status fit.
        header.setSectionResizeMode(0, QHeaderView.ResizeMode.Stretch)
        header.setSectionResizeMode(1, QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(2, QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(3, QHeaderView.ResizeMode.ResizeToContents)
        self._results_table.itemSelectionChanged.connect(self._on_result_selected)
        self._results_table.itemChanged.connect(self._on_result_ticked)

        # No rows: a panel says why (not searched yet, searching, none found,
        # failed) instead of an empty table.
        self._results_empty = _EmptyResults()
        self._results_empty.search_again.clicked.connect(self._on_search)
        self._results_empty.lookup.clicked.connect(lambda: self._show_camera_tab("onvif"))
        self._results_empty.manual.clicked.connect(lambda: self._show_camera_tab("urls"))
        self._results_stack = QStackedWidget()
        self._results_stack.setMinimumHeight(170)
        self._results_stack.addWidget(self._results_empty)
        self._results_stack.addWidget(self._results_table)
        vl.addWidget(self._results_stack, stretch=1)
        self._results_state = "idle"

        # A camera on another subnet: why it cannot be added, and Fix IP's
        # progress and result.
        self._fix_status = QLabel()
        self._fix_status.setWordWrap(True)
        self._fix_status.setVisible(False)
        vl.addWidget(self._fix_status)

        # One login for every ticked camera.
        self._login_row = QWidget()
        login = QHBoxLayout(self._login_row)
        login.setContentsMargins(0, 0, 0, 0)
        login.setSpacing(6)
        login_label = QLabel("Camera login:")
        login.addWidget(login_label)
        self._bulk_user = QLineEdit()
        self._bulk_user.setPlaceholderText("Username (e.g. admin)")
        self._bulk_user.setAccessibleName("Username for the ticked cameras")
        login.addWidget(self._bulk_user, stretch=1)
        self._bulk_pass = QLineEdit()
        self._bulk_pass.setEchoMode(QLineEdit.EchoMode.Password)
        self._bulk_pass.setPlaceholderText("Password")
        self._bulk_pass.setAccessibleName("Password for the ticked cameras")
        self._bulk_pass.returnPressed.connect(lambda: self._run_batch(add=True))
        login.addWidget(self._bulk_pass, stretch=1)
        self._check_btn = QPushButton("Check Login")
        self._check_btn.setToolTip("Sign in to every ticked camera without adding it")
        set_button_variant(self._check_btn, "secondary")
        self._check_btn.clicked.connect(lambda: self._run_batch(add=False))
        login.addWidget(self._check_btn)
        vl.addWidget(self._login_row)

        self._use_row = QWidget()
        use_row = QHBoxLayout(self._use_row)
        use_row.setContentsMargins(0, 0, 0, 0)
        self._bulk_record = QCheckBox("Record the added cameras")
        self._bulk_record.setChecked(True)
        use_row.addWidget(self._bulk_record)
        note = QLabel(
            "Not listed? On the Camera tab, choose Automatic to look it up by address, "
            "or Stream URLs to enter its address yourself."
        )
        note.setWordWrap(True)
        set_label_role(note, "hint")
        use_row.addWidget(note, stretch=1)
        self._fix_btn = QPushButton("Fix IP…")
        self._fix_btn.setToolTip(
            "Move the selected camera from another subnet onto this recorder's network"
        )
        set_button_variant(self._fix_btn, "secondary")
        self._fix_btn.setEnabled(False)
        # Changing a camera's address is for the recorder's admins.
        self._fix_btn.setVisible(may("admin"))
        self._fix_btn.clicked.connect(self._on_fix_ip)
        use_row.addWidget(self._fix_btn)
        # Only there for a camera that nobody has given a password.
        self._first_password_btn = QPushButton("Set First Password…")
        set_button_variant(self._first_password_btn, "secondary")
        self._first_password_btn.hide()
        self._first_password_btn.clicked.connect(self._on_first_password)
        use_row.addWidget(self._first_password_btn)
        self._use_btn = QPushButton("Set Up Manually…")
        self._use_btn.setToolTip("Choose the streams of the selected camera yourself")
        set_button_variant(self._use_btn, "secondary")
        self._use_btn.setEnabled(False)
        self._use_btn.clicked.connect(self._use_selected)
        use_row.addWidget(self._use_btn)
        vl.addWidget(self._use_row)
        self._set_results_state("idle")
        return w

    def _build_range_help(self) -> QWidget:
        """Under the range box: what the typed text searches (or what is wrong
        with it, before Search is pressed), and networks to search with one
        click: the recorder's own and the cameras' factory networks."""
        box = QWidget()
        box.setStyleSheet('QPushButton[chip="true"] { padding: 2px 10px; border-radius: 11px; }')
        layout = QVBoxLayout(box)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(4)
        preview_row = QHBoxLayout()
        preview_row.setSpacing(6)
        self._range_preview = QLabel()
        self._range_preview.setWordWrap(True)
        self._range_preview.setAccessibleName("What the range searches")
        preview_row.addWidget(self._range_preview, stretch=1)
        self._widen_btn = QPushButton()
        set_button_variant(self._widen_btn, "ghost")
        self._widen_btn.setToolTip("Search every address of this camera's network instead")
        self._widen_btn.clicked.connect(self._widen_range)
        self._widen_btn.hide()
        preview_row.addWidget(self._widen_btn)
        layout.addLayout(preview_row)

        self._chip_row = QHBoxLayout()
        self._chip_row.setSpacing(6)
        chips_label = QLabel("Try:")
        set_label_role(chips_label, "hint")
        self._chip_row.addWidget(chips_label)
        self._chip_row.addStretch(1)
        layout.addLayout(self._chip_row)
        self._chips: list[QPushButton] = []
        self._set_range_chips(range_suggestions([]))

        self._range_help = box
        box.setVisible(False)
        self._on_range_edited()
        return box

    def _set_range_chips(self, suggestions: list[RangeSuggestion]) -> None:
        for chip in self._chips:
            self._chip_row.removeWidget(chip)
            chip.setParent(None)
            chip.deleteLater()
        self._chips = []
        for suggestion in suggestions:
            chip = QPushButton(suggestion.label)
            chip.setProperty("chip", True)
            chip.setProperty("range", suggestion.text)
            chip.setCheckable(True)
            chip.setToolTip(suggestion.tooltip)
            chip.setAccessibleName(f"Search {suggestion.text}")
            set_button_variant(chip, "secondary")
            chip.clicked.connect(lambda _checked=False, text=suggestion.text: self._use_range(text))
            # Before the stretch that keeps the chips left-aligned.
            self._chip_row.insertWidget(self._chip_row.count() - 1, chip)
            self._chips.append(chip)
        self._sync_chips()

    def _sync_chips(self) -> None:
        typed = self._range_edit.text().strip()
        for chip in self._chips:
            chip.setChecked(chip.property("range") == typed)

    def _range_mode(self) -> bool:
        return (self._net_combo.currentData() or {}).get("scope") == "cidr"

    def _use_range(self, text: str) -> None:
        """Search ``text``: switch to a typed range, ready to search."""
        if not self._range_mode():
            for index in range(self._net_combo.count()):
                if (self._net_combo.itemData(index) or {}).get("scope") == "cidr":
                    self._net_combo.setCurrentIndex(index)
                    break
        self._range_edit.setText(text)
        self._range_edit.setFocus()

    def _widen_range(self) -> None:
        try:
            single = parse_range(self._range_edit.text()).single
        except ValueError:
            return
        if single:
            self._use_range(widen_to_network(single))

    def _on_range_edited(self, _text: str = "") -> None:
        """Say what the typed text searches, or what is wrong with it."""
        text = self._range_edit.text()
        self._widen_btn.hide()
        if not text.strip():
            set_status_tone(self._range_preview, "muted")
            self._range_preview.setText(
                "Type a network (192.168.1.x), a range (192.168.1.10-50) or one address; "
                "separate several with commas."
            )
        else:
            try:
                found = parse_range(text)
            except ValueError as e:
                set_status_tone(self._range_preview, "warning")
                self._range_preview.setText(str(e))
            else:
                set_status_tone(self._range_preview, "muted")
                self._range_preview.setText(found.summary)
                if found.single:
                    self._widen_btn.setText(f"Search all of {widen_to_network(found.single)}")
                    self._widen_btn.show()
        self._sync_chips()
        self._sync_search_button()

    def _sync_search_button(self) -> None:
        """Search needs a valid range when one is typed; Stop is always on."""
        if self._scan_worker is not None:
            return
        typed_ok = check_range(self._range_edit.text()) is None
        self._search_btn.setEnabled(not self._range_mode() or typed_ok)

    def _set_results_state(self, state: str, detail: str = "") -> None:
        """Show the result table when it has rows, else the panel for
        ``state``: "idle", "searching", "none" or "failed"."""
        self._results_state = state
        if self._results_table.rowCount():
            self._results_stack.setCurrentWidget(self._results_table)
        else:
            network = self._net_combo.currentText()
            if network.startswith("This "):
                network = "t" + network[1:]  # mid-sentence
            if state == "searching":
                self._results_empty.show_state(
                    "Searching…", "Cameras appear here as they answer.", searching=True
                )
            elif state == "none":
                self._results_empty.show_state(
                    "No cameras found",
                    detail or "No camera answered the search.",
                    actions=True,
                )
            elif state == "failed":
                self._results_empty.show_state("Search failed", detail, actions=True)
            else:
                self._results_empty.show_state(
                    "Search for cameras",
                    f"Click Search to list the cameras on {network}."
                    if self._range_edit.isHidden()
                    else "Type what to search, or pick a network under the box, then click Search.",
                )
            self._results_stack.setCurrentWidget(self._results_empty)
        self._sync_search_status()

    def _sync_search_status(self) -> None:
        """The status line is hidden while the panel already says the same."""
        said_by_panel = not self._results_table.rowCount() and self._results_state in (
            "none",
            "failed",
        )
        self._search_status.setVisible(bool(self._search_status.text()) and not said_by_panel)
        # Nothing to select; the panel offers the alternatives the hint names.
        self._use_row.setVisible(not said_by_panel)

    def _load_interfaces(self) -> None:
        """List the recorder's networks (local only; nothing is probed)."""
        worker = _RpcWorker(self._endpoint, "camera.discovery.interfaces")
        worker.done.connect(self._on_interfaces)
        worker.finished.connect(worker.deleteLater)
        self._interfaces_worker = worker
        worker.start()

    def _on_interfaces(self, result: object) -> None:
        self._interfaces_worker = None
        if not isinstance(result, dict):
            return
        interfaces = [i for i in result.get("interfaces", []) if isinstance(i, dict)]
        for iface in interfaces:
            label = f"{iface.get('name', '')} ({iface.get('cidr', '')})"
            if iface.get("primary"):
                self._net_combo.setItemText(0, f"This recorder's network ({iface.get('cidr', '')})")
            else:
                self._net_combo.insertItem(
                    self._net_combo.count() - 1,
                    label,
                    {"scope": "interface", "interface": iface.get("id", "")},
                )
        self._set_range_chips(range_suggestions(interfaces))
        if self._results_state == "idle":
            self._set_results_state("idle")  # names the network found

    def _on_network_changed(self) -> None:
        typed = self._range_mode()
        self._range_edit.setVisible(typed)
        self._range_help.setVisible(typed)
        if typed:
            self._range_edit.setFocus()
        self._on_range_edited()
        if self._results_state == "idle":
            self._set_results_state("idle")

    def _on_search(self) -> None:
        if self._scan_worker is not None:
            self._scan_worker.stop()
            self._search_btn.setEnabled(False)
            set_status_tone(self._search_status, "info")
            self._search_status.setText("Stopping…")
            return
        scope = dict(self._net_combo.currentData() or {"scope": "current"})
        if scope.get("scope") == "cidr":
            text = self._range_edit.text().strip()
            problem = check_range(text)
            if problem:
                set_status_tone(self._search_status, "warning")
                self._search_status.setText(problem)
                self._search_status.setVisible(True)
                return
            scope["cidr"] = text
        self._start_scan(scope)

    def _start_scan(self, scope: dict) -> None:
        self._results_table.setRowCount(0)
        self._use_btn.setEnabled(False)
        self._fix_btn.setEnabled(False)
        set_status_tone(self._search_status, "info")
        self._search_status.setText("Searching…")
        self._set_results_state("searching")
        self._search_btn.setText("Stop")
        worker = _ScanWorker(self._endpoint, scope)
        worker.progress.connect(self._on_scan_progress)
        worker.done.connect(self._on_scan_done)
        worker.finished.connect(worker.deleteLater)
        self._scan_worker = worker
        worker.start()

    def _show_results(self, results: dict) -> list[Candidate]:
        candidates = [
            Candidate.from_dict(c) for c in results.get("candidates", []) if isinstance(c, dict)
        ]
        candidates.sort(
            key=lambda c: (not c.can_add, c.state == "possible_match", _address_key(c.address))
        )
        selected = self._selected_candidate()
        self._results_table.blockSignals(True)
        self._results_table.setRowCount(len(candidates))
        for row, candidate in enumerate(candidates):
            cid = candidate.candidate_id
            addable = (
                candidate.can_add
                and self._progress.get(cid, bulk_add.RowProgress()).phase != bulk_add.ADDED
            )
            # Ticked by default, except a device that may be a camera already added.
            ticked = self._ticked.setdefault(cid, addable and candidate.state != "possible_match")
            title = QTableWidgetItem(candidate.title)
            title.setData(Qt.ItemDataRole.UserRole, candidate)
            title.setToolTip(candidate.details)
            flags = title.flags() & ~Qt.ItemFlag.ItemIsEditable
            if addable:
                title.setFlags(flags | Qt.ItemFlag.ItemIsUserCheckable)
                title.setCheckState(
                    Qt.CheckState.Checked if ticked and addable else Qt.CheckState.Unchecked
                )
            else:
                title.setFlags(flags & ~Qt.ItemFlag.ItemIsUserCheckable)
            self._results_table.setItem(row, 0, title)
            address = QTableWidgetItem(candidate.address)
            if candidate.wrong_subnet_text:
                address.setToolTip(candidate.wrong_subnet_text)
            self._results_table.setItem(row, 1, address)
            status = QTableWidgetItem()
            self._paint_status(status, candidate)
            status.setToolTip(candidate.note or "")
            self._results_table.setItem(row, 2, status)
            self._results_table.setItem(row, 3, QTableWidgetItem(candidate.mac or ""))
            if selected and selected.candidate_id == cid:
                self._results_table.selectRow(row)
        self._results_table.blockSignals(False)
        self._set_results_state(self._results_state)
        self._sync_add_button()
        return candidates

    def _paint_status(self, item: QTableWidgetItem, candidate: Candidate) -> None:
        """The status text, green when it worked and red when it did not."""
        item.setText(self._status_text(candidate))
        progress = self._progress.get(candidate.candidate_id)
        tone = progress.tone if progress and progress.phase != bulk_add.IDLE else ""
        if not tone and candidate.wrong_subnet:
            tone = "warning"  # the "Wrong subnet" badge
        colors = active_colors()
        color = {"success": colors.success, "error": colors.error, "warning": colors.warning}.get(
            tone
        )
        if color:
            item.setForeground(QColor(color))
        else:
            item.setData(Qt.ItemDataRole.ForegroundRole, None)

    def _status_text(self, candidate: Candidate) -> str:
        progress = self._progress.get(candidate.candidate_id)
        return progress.text if progress and progress.text else candidate.status_text

    # -- one login, several cameras ------------------------------------

    def _rows(self) -> list[tuple[int, Candidate]]:
        rows = []
        for row in range(self._results_table.rowCount()):
            item = self._results_table.item(row, 0)
            data = item.data(Qt.ItemDataRole.UserRole) if item else None
            if isinstance(data, Candidate):
                rows.append((row, data))
        return rows

    def _ticked_candidates(self) -> list[Candidate]:
        return [
            candidate
            for row, candidate in self._rows()
            if (item := self._results_table.item(row, 0)) is not None
            and item.flags() & Qt.ItemFlag.ItemIsUserCheckable
            and item.checkState() == Qt.CheckState.Checked
        ]

    def _on_result_ticked(self, item: QTableWidgetItem) -> None:
        candidate = item.data(Qt.ItemDataRole.UserRole)
        if item.column() == 0 and isinstance(candidate, Candidate):
            self._ticked[candidate.candidate_id] = item.checkState() == Qt.CheckState.Checked
            self._sync_add_button()

    def _on_tab_changed(self) -> None:
        # The connection test belongs to one camera's streams (Camera tab):
        # the Search tab tests each camera as it adds it.
        on_search = self._search_tab is not None and self._tabs.currentWidget() is self._search_tab
        self._test_panel.setVisible(
            not on_search
            and self._tabs.tabText(self._tabs.currentIndex())
            not in (PLUGINS_TAB, DECODING_TAB, PRIVACY_TAB, "Recording")
        )
        tall = min(640, max(200, self._available_height() - 220))
        for page in (
            self._recording_scroll,
            self._motion_scroll,
            self._decoding_scroll,
            self._privacy_scroll,
        ):
            page.setMinimumHeight(tall if self._tabs.currentWidget() is page else 0)
        if (
            self._tabs.currentWidget() is self._privacy_scroll
            and self.isVisible()
            and not self._privacy_picture_asked
        ):
            # The camera's picture to draw on, taken the first time it shows.
            self._privacy_picture_asked = True
            self._privacy.load_snapshot()
        if self._on_usb_tab() and self.isVisible():
            self._usb_name.setText(self._name.text() if self._chosen_usb() else "")
            self._load_usb_list()
        self._sync_add_button()
        on_motion = self._tabs.tabText(self._tabs.currentIndex()) == PLUGINS_TAB
        if on_motion and self.isVisible():
            self._load_motion_status()
        if self.isVisible():
            # Its size changes with the panel: fit the screen again, centred.
            self.fit_to_screen()
            QTimer.singleShot(0, self._recentre)

    def _recentre(self) -> None:
        if not positions_windows() or card_overlay(self) is not None:
            return  # Wayland's card overlay centres the card itself
        parent = self.parentWidget()
        area = parent.window().frameGeometry() if parent is not None else None
        screen = screen_of(self) if area is None else None
        if screen is not None:
            area = screen.availableGeometry()
        if area is not None:
            frame = self.frameGeometry()
            frame.moveCenter(area.center())
            self.move(frame.topLeft())

    def _sync_add_button(self) -> None:
        """On the Search tab the dialog's button adds the ticked cameras; on
        the USB Camera tab it needs one chosen, with a name."""
        if self._is_edit:
            return
        busy = self._batch_worker is not None
        on_search = self._search_tab is not None and self._tabs.currentWidget() is self._search_tab
        if not on_search:
            self._ok_btn.setText("Add Camera")
            self._ok_btn.setEnabled(
                not self._on_usb_tab()
                or (self._chosen_usb() is not None and bool(self._usb_name.text().strip()))
            )
            return
        count = len(self._ticked_candidates())
        if busy:
            self._ok_btn.setText("Adding…" if self._batch_adds else "Checking…")
        elif count:
            self._ok_btn.setText(f"Add {count} Camera{'s' if count != 1 else ''}")
        else:
            self._ok_btn.setText("Add Cameras")
        self._ok_btn.setEnabled(bool(count) and not busy)
        self._check_btn.setEnabled(bool(count) and not busy)

    def _run_batch(self, *, add: bool) -> None:
        """Sign in to every ticked camera with the login entered; ``add``
        also adds each one that signs in."""
        ticked = self._ticked_candidates()
        if not ticked or self._batch_worker is not None:
            return
        taken = set(self._camera_names)
        names = bulk_add.camera_names([(c.candidate_id, c.title, c.address) for c in ticked], taken)
        self._batch_ids = [c.candidate_id for c in ticked]
        self._batch_adds = add
        for c in ticked:
            self._progress[c.candidate_id] = bulk_add.RowProgress(bulk_add.CHECKING)
        worker = _BatchWorker(
            self._endpoint,
            [(c.candidate_id, names[c.candidate_id]) for c in ticked],
            self._bulk_user.text().strip(),
            self._bulk_pass.text(),
            add=add,
            record=self._bulk_record.isChecked(),
        )
        worker.row.connect(self._on_batch_row)
        worker.finished.connect(self._on_batch_done)
        worker.finished.connect(worker.deleteLater)
        self._batch_worker = worker
        set_status_tone(self._search_status, "info")
        self._search_status.setText(
            f"{'Adding' if add else 'Checking'} {len(ticked)} camera"
            f"{'s' if len(ticked) != 1 else ''}…"
        )
        self._search_status.setVisible(True)
        self._refresh_statuses()
        self._sync_add_button()
        worker.start()

    def _on_batch_row(self, candidate_id: str, phase: str, detail: str, camera: object) -> None:
        self._progress[candidate_id] = bulk_add.RowProgress(phase, detail)
        if phase == bulk_add.ADDED and isinstance(camera, dict):
            self._added.append(camera)
            self._ticked[candidate_id] = False
            name = camera.get("name")
            if isinstance(name, str):
                self._camera_names.add(name)
        self._refresh_statuses()

    def _refresh_statuses(self) -> None:
        self._results_table.blockSignals(True)
        for row, candidate in self._rows():
            status = self._results_table.item(row, 2)
            if status is not None:
                self._paint_status(status, candidate)
            progress = self._progress.get(candidate.candidate_id)
            title = self._results_table.item(row, 0)
            if title is not None and progress and progress.phase == bulk_add.ADDED:
                title.setFlags(title.flags() & ~Qt.ItemFlag.ItemIsUserCheckable)
                title.setData(Qt.ItemDataRole.CheckStateRole, None)
        self._results_table.blockSignals(False)

    def _on_batch_done(self) -> None:
        self._batch_worker = None
        ids = self._batch_ids
        summary = bulk_add.BatchSummary.of(self._progress, ids)
        text, tone = summary.message(len(ids), self._batch_adds)
        set_status_tone(self._search_status, tone)
        self._search_status.setText(text)
        self._search_status.setVisible(True)
        self._sync_add_button()
        if self._batch_adds and summary.added == len(ids):
            self.accept()  # every ticked camera was added

    def added_cameras(self) -> list[dict]:
        """Cameras this dialog added itself (the Search tab), as the backend
        returned them; the caller adds nothing more for them."""
        return list(self._added)

    def _on_scan_progress(self, results: object) -> None:
        if not isinstance(results, dict):
            return
        found = self._show_results(results)
        if results.get("status") == "running":
            total = int(results.get("total") or 0)
            probed = int(results.get("probed") or 0)
            share = f" {round(probed * 100 / total)}%" if total else ""
            self._search_status.setText(
                f"Searching {results.get('scope', '')}…{share} · {len(found)} found"
            )

    def _on_scan_done(self, result: object) -> None:
        self._scan_worker = None
        self._sync_fix_button()
        self._search_btn.setText("Search")
        self._search_btn.setEnabled(True)
        self._sync_search_button()
        if isinstance(result, BackendOfflineError):
            self._search_failed("The recorder's backend is offline, so nothing was searched.")
            return
        if isinstance(result, IpcError):
            self._search_failed(result.message)
            return
        if isinstance(result, Exception) or not isinstance(result, dict):
            self._search_failed(f"Search failed: {result}")
            return
        found = self._show_results(result)
        scope = result.get("scope", "")
        if result.get("status") == "failed":
            self._search_failed(str(result.get("error") or "The search failed."))
        elif result.get("status") == "cancelled":
            set_status_tone(self._search_status, "warning")
            self._search_status.setText(f"Search stopped · {len(found)} found on {scope}.")
            self._set_results_state("idle")
        elif found:
            set_status_tone(self._search_status, "success")
            addable = sum(1 for c in found if c.can_add)
            self._search_status.setText(
                f"Found {len(found)} device{'s' if len(found) != 1 else ''} on {scope}. "
                + (
                    "Tick the cameras to add, enter their login, then click Add."
                    if addable
                    else "Hover over a device to see why it cannot be added yet."
                )
            )
            self._set_results_state("found")
            if any(c.wrong_subnet for c in found):
                wrong = sum(1 for c in found if c.wrong_subnet)
                self._search_status.setText(
                    self._search_status.text()
                    + f" {wrong} {'is' if wrong == 1 else 'are'} on the wrong subnet: select "
                    + ("it" if wrong == 1 else "one")
                    + " to see how to move it onto this recorder's network."
                )
        else:
            message = (
                f"No cameras answered on {scope}. Their discovery may be off, or the network "
                "may filter it."
            )
            set_status_tone(self._search_status, "warning")
            self._search_status.setText(message)
            self._set_results_state(
                "none",
                f"Nothing on {scope} answered ONVIF, the Hikvision, Dahua or Xiongmai "
                "discovery, or the RTSP port check. Check that the camera is powered and on "
                "the same switch, look a camera up by its address, or enter its stream URL.",
            )
        if self._fixed_mac:
            self._offer_fixed_camera(found)
        elif self._new_password_mac:
            self._tick_only_new_camera(found)

    def _search_failed(self, message: str) -> None:
        set_status_tone(self._search_status, "error")
        self._search_status.setText(message)
        self._set_results_state("failed", message)

    def _selected_candidate(self) -> Candidate | None:
        rows = self._results_table.selectionModel().selectedRows() if self._results_table else []
        if not rows:
            return None
        item = self._results_table.item(rows[0].row(), 0)
        data = item.data(Qt.ItemDataRole.UserRole) if item else None
        return data if isinstance(data, Candidate) else None

    def _on_result_selected(self) -> None:
        candidate = self._selected_candidate()
        self._use_btn.setEnabled(bool(candidate and candidate.can_set_up))
        self._first_password_btn.setVisible(needs_first_password(candidate) and may("admin"))
        self._sync_fix_button()
        if self._fix_worker is None and self._fix_plan_worker is None:
            hint = candidate.ip_fix_hint if candidate else None
            if hint and candidate:
                self._show_fix_status(
                    "info" if candidate.can_fix_ip else "warning",
                    f"{candidate.wrong_subnet_text}. {hint}",
                )
                self._fix_status_is_hint = True
            elif self._fix_status_is_hint:
                # Another device: its hint goes (a Fix IP result stays).
                self._show_fix_status("muted", "")

    # -- A new camera without a password -----------------------------------

    def _on_first_password(self) -> None:
        candidate = self._selected_candidate()
        if candidate is None or not needs_first_password(candidate):
            return
        dialog = FirstPasswordDialog(candidate, self._endpoint, self)
        run_dialog(dialog)
        if dialog.outcome == SET:
            # Found again with its password, it is added as any other.
            self._bulk_user.setText(FIRST_USERNAME)
            self._bulk_pass.setText(dialog.password())
            self._new_password_mac = candidate.mac
            self._show_fix_status("success", "The camera has its password. Searching again…")
            QTimer.singleShot(self.RESCAN_DELAY_MS, self._rescan_after_first_password)
        elif dialog.outcome is not None:
            self._sign_in_with_label_code(candidate)

    def _rescan_after_first_password(self) -> None:
        if self._scan_worker is None and self._new_password_mac and self.isVisible():
            self._start_scan(dict(self._net_combo.currentData() or {"scope": "current"}))

    def _tick_only_new_camera(self, found: list[Candidate]) -> None:
        """Its password is in the login row: no other camera may get it."""
        mac = self._new_password_mac
        ready = away = False
        for row, candidate in self._rows():
            title = self._results_table.item(row, 0)
            new = same_mac(candidate.mac, mac)
            if new and candidate.can_fix_ip:
                away = True
                self._results_table.selectRow(row)
            if title is None or not title.flags() & Qt.ItemFlag.ItemIsUserCheckable:
                continue
            title.setCheckState(Qt.CheckState.Checked if new else Qt.CheckState.Unchecked)
            if new:
                ready = True
                self._results_table.selectRow(row)
        if ready:
            self._new_password_mac = None
            self._show_fix_status(
                "success", "The camera has its password and is ticked. Click Add to add it."
            )
        elif away:
            self._new_password_mac = None
            self._show_fix_status(
                "success",
                "The camera has its password. Its address is on another network: press Fix IP "
                "and use the password you just set.",
            )
        else:
            self._show_fix_status(
                "warning",
                "The camera has its password but has not answered yet. It may be restarting: "
                "search again in a minute.",
            )

    def _sign_in_with_label_code(self, candidate: Candidate) -> None:
        """The Camera tab with its address and user: only the code is missing."""
        self._candidate = None
        self._search_pick = None
        self._show_stream_choices([], None, None)
        self._clear_guidance()
        found = camera_brands.guide_for_name(candidate.model)
        self._set_detected_brand(found.brand_id if found else None)
        self._s_host.setText(candidate.address)
        if not self._name.text().strip():
            self._name.setText(candidate.title)
        self._user.setText(FIRST_USERNAME)
        self._show_camera_tab("onvif")
        set_status_tone(self._discover_status, "info")
        self._discover_status.setText(
            "Type the code from the camera's label as the password, then Load Streams."
        )
        self._pass.setFocus()

    # -- Fix IP: a camera on another subnet ------------------------------

    #: How long after a change the search runs again (the camera applies it).
    RESCAN_DELAY_MS = 3000

    def _sync_fix_button(self) -> None:
        candidate = self._selected_candidate()
        if self._fix_worker is not None:
            self._fix_btn.setText("Stop Fix")
            self._fix_btn.setEnabled(True)
            return
        self._fix_btn.setText("Fix IP…")
        self._fix_btn.setEnabled(
            bool(candidate and candidate.can_fix_ip)
            and self._scan_worker is None
            and self._fix_plan_worker is None
        )
        self._fix_btn.setToolTip(
            (candidate.ip_fix_hint if candidate else None)
            or "Move the selected camera from another subnet onto this recorder's network"
        )

    def _show_fix_status(self, tone: str, text: str) -> None:
        self._fix_status_is_hint = False
        set_status_tone(self._fix_status, tone)
        self._fix_status.setText(text)
        self._fix_status.setVisible(bool(text))

    def _on_fix_ip(self) -> None:
        if self._fix_worker is not None:
            self._fix_worker.stop()
            self._fix_btn.setEnabled(False)
            self._show_fix_status("info", "Stopping…")
            return
        candidate = self._selected_candidate()
        if candidate is None or not candidate.can_fix_ip or self._fix_plan_worker is not None:
            return
        self._show_fix_status("info", "Preparing the address change…")
        worker = _RpcWorker(
            self._endpoint, "camera.discovery.ip_fix_plan", {"candidate_id": candidate.candidate_id}
        )
        worker.done.connect(lambda result, c=candidate: self._on_fix_plan(c, result))
        worker.finished.connect(worker.deleteLater)
        self._fix_plan_worker = worker
        self._sync_fix_button()
        worker.start()

    def _on_fix_plan(self, candidate: Candidate, result: object) -> None:
        self._fix_plan_worker = None
        self._sync_fix_button()
        if isinstance(result, IpcError):
            self._show_fix_status("error", result.message)
            return
        if isinstance(result, Exception) or not isinstance(result, dict):
            self._show_fix_status("error", f"The address change could not be prepared: {result}")
            return
        plan = IpFixPlan.from_dict(result)
        answer = self._ask_ip_fix(plan, candidate)
        if answer is None:
            self._show_fix_status("muted", "Nothing was sent to the camera.")
            return
        params, password = answer
        self._start_ip_fix(plan, params, password)

    def _ask_ip_fix(self, plan: IpFixPlan, candidate: Candidate) -> tuple[dict, str] | None:
        """The confirmed change and the camera's password, or None."""
        dialog = IpFixDialog(plan, candidate, self)
        if run_dialog(dialog) != QDialog.DialogCode.Accepted:
            return None
        return dialog.request(), dialog.password()

    def _start_ip_fix(self, plan: IpFixPlan, params: dict, password: str) -> None:
        self._fix_plan = plan
        target = params.get("address") or "an address from DHCP"
        self._show_fix_status("info", f"Changing the camera (MAC {plan.mac}) to {target}…")
        worker = _IpFixWorker(self._endpoint, params, password)
        worker.progress.connect(self._on_fix_progress)
        worker.done.connect(self._on_fix_done)
        worker.finished.connect(worker.deleteLater)
        self._fix_worker = worker
        self._sync_fix_button()
        worker.start()

    def _on_fix_progress(self, result: object) -> None:
        if isinstance(result, dict) and self._fix_worker is not None:
            status = IpFixStatus.from_dict(result)
            if status.running and status.message:
                self._show_fix_status("info", status.message)

    def _on_fix_done(self, result: object) -> None:
        self._fix_worker = None
        self._sync_fix_button()
        if isinstance(result, BackendOfflineError):
            self._show_fix_status("error", "The recorder's backend is offline; nothing was sent.")
            return
        if isinstance(result, IpcError):
            self._show_fix_status("error", result.message)
            return
        if isinstance(result, Exception) or not isinstance(result, dict):
            self._show_fix_status("error", f"The address change failed: {result}")
            return
        status = IpFixStatus.from_dict(result)
        if status.running:
            self._show_fix_status(
                "warning", "The recorder did not report the end of the change. Search again."
            )
            return
        if status.state != "succeeded":
            self._show_fix_status(status.tone, status.message)
            return
        self._fixed_mac = status.mac
        self._show_fix_status("success", f"{status.message} Searching again to find it…")
        QTimer.singleShot(self.RESCAN_DELAY_MS, self._rescan_after_fix)

    def _rescan_scope(self) -> dict:
        """Where to look for the camera after its change: the network chosen
        above, or the recorder's own network when a range was typed (the
        camera has left it)."""
        scope = dict(self._net_combo.currentData() or {"scope": "current"})
        if scope.get("scope") != "cidr":
            return scope
        network = self._fix_plan.recorder_network if self._fix_plan else ""
        if network and check_range(network) is None:
            return {"scope": "cidr", "cidr": network}
        return {"scope": "current"}

    def _rescan_after_fix(self) -> None:
        if self._scan_worker is not None or not self._fixed_mac or not self.isVisible():
            return
        self._start_scan(self._rescan_scope())

    def _offer_fixed_camera(self, found: list[Candidate]) -> None:
        """After Fix IP: select the moved camera at its new address and offer
        to add it."""
        mac, self._fixed_mac = self._fixed_mac, None
        moved = next((c for c in found if same_mac(c.mac, mac) and not c.wrong_subnet), None)
        if moved is None:
            self._show_fix_status(
                "warning",
                f"The camera (MAC {mac}) took the change but has not answered on this "
                "network yet. It may be restarting: search again in a minute.",
            )
            return
        for row, candidate in self._rows():
            if candidate.candidate_id == moved.candidate_id:
                self._results_table.selectRow(row)
                title = self._results_table.item(row, 0)
                if title is not None and moved.can_add:
                    title.setCheckState(Qt.CheckState.Checked)
                break
        if moved.can_add:
            self._show_fix_status(
                "success",
                f"The camera (MAC {mac}) is now at {moved.address} and ticked. Enter its "
                "login, then click Add.",
            )
            self._bulk_user.setFocus()
        else:
            self._show_fix_status(
                "success",
                f"The camera (MAC {mac}) is now at {moved.address}: {moved.status_text}.",
            )

    def _use_selected(self) -> None:
        candidate = self._selected_candidate()
        if candidate is None or not candidate.can_set_up:
            return
        if not candidate.can_add:
            self._set_up_by_url(candidate)
            return
        self._candidate = candidate
        self._search_pick = candidate
        self._show_stream_choices([], None, None)
        self._clear_guidance()
        found = camera_brands.guide_for_name(
            f"{candidate.manufacturer or ''} {candidate.model or ''}"
        )
        self._set_detected_brand(found.brand_id if found else None)
        self._s_host.setText(candidate.address)
        if candidate.title != "ONVIF device":
            self._name.setText(candidate.title)
        self._show_camera_tab("onvif")
        tone = "warning" if candidate.state == "possible_match" else "info"
        set_status_tone(self._discover_status, tone)
        prefix = (
            f"{candidate.status_text}: add it only if it is another camera or channel. "
            if candidate.state == "possible_match"
            else ""
        )
        self._discover_status.setText(
            f"{prefix}Enter the username and password of {candidate.title}, then Load Streams."
        )
        self._pass.setFocus()

    def _set_up_by_url(self, candidate: Candidate) -> None:
        """A device that answers RTSP only: its stream URL is typed by hand,
        starting from its address."""
        self._candidate = None
        self._search_pick = None
        if not self._name.text().strip():
            self._name.setText(f"Camera {candidate.address}")
        self._show_camera_tab("urls")
        if not self._a_url.text().strip() or self._a_url.text().startswith("rtsp://"):
            self._a_url.setText(f"rtsp://{candidate.address}:554/")
        set_status_tone(self._status_label, "info")
        self._status_label.setText(
            f"{candidate.address} answers RTSP but not ONVIF. Complete its stream path "
            "(from the camera's manual or web page), enter its login, then Test Connection."
        )
        self._a_url.setFocus()
        self._a_url.end(False)

    # ------------------------------------------------------------------
    # USB Camera tab: pick a camera plugged into this computer
    # ------------------------------------------------------------------

    def _build_usb_tab(self) -> QWidget:
        w = QWidget()
        vl = QVBoxLayout(w)
        vl.setSpacing(8)
        top = QHBoxLayout()
        hint = QLabel(
            "The cameras plugged into this computer, its own webcam included. Choose one, "
            "check its picture, then Add Camera."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        top.addWidget(hint, stretch=1)
        self._usb_refresh_btn = QPushButton("Look Again")
        set_button_variant(self._usb_refresh_btn, "secondary")
        self._usb_refresh_btn.clicked.connect(self._load_usb_list)
        top.addWidget(self._usb_refresh_btn, alignment=Qt.AlignmentFlag.AlignTop)
        vl.addLayout(top)

        self._usb_list = QListWidget()
        self._usb_list.setAccessibleName("USB cameras")
        self._usb_list.setMinimumHeight(110)
        self._usb_list.itemSelectionChanged.connect(self._on_usb_chosen)
        vl.addWidget(self._usb_list, stretch=1)
        self._usb_status = QLabel()
        self._usb_status.setWordWrap(True)
        vl.addWidget(self._usb_status)

        form = QFormLayout()
        form.setLabelAlignment(Qt.AlignmentFlag.AlignRight)
        self._usb_name = QLineEdit()
        self._usb_name.setPlaceholderText("Front Desk")
        self._usb_name.setMaxLength(64)
        self._usb_name.setEnabled(False)
        self._usb_name.textEdited.connect(self._name_usb_camera)
        form.addRow("Name:", self._usb_name)
        self._usb_record = QCheckBox("Record this camera")
        self._usb_record.setToolTip(
            "A USB camera can be watched in the web portal only while recorded"
        )
        self._usb_record.setEnabled(False)
        self._usb_record.toggled.connect(self._record_usb_camera)
        form.addRow("", self._usb_record)
        vl.addLayout(form)
        return w

    def _show_usb_tab(self) -> None:
        if self._usb_tab is not None:
            self._tabs.setCurrentWidget(self._usb_tab)

    def _on_usb_tab(self) -> bool:
        return self._usb_tab is not None and self._tabs.currentWidget() is self._usb_tab

    def _load_usb_list(self) -> None:
        """List the plugged-in cameras again (off the main thread)."""
        if self._usb_list_worker is not None:
            return
        self._usb_refresh_btn.setEnabled(False)
        set_status_tone(self._usb_status, "info")
        self._usb_status.setText("Looking for USB cameras…")
        worker = _RpcWorker(self._endpoint, "camera.local_devices")
        worker.done.connect(self._on_usb_list)
        worker.finished.connect(worker.deleteLater)
        self._usb_list_worker = worker
        worker.start()

    def _on_usb_list(self, result: object) -> None:
        self._usb_list_worker = None
        self._usb_refresh_btn.setEnabled(True)
        chosen = self._chosen_usb()
        self._usb_list.blockSignals(True)
        self._usb_list.clear()
        self._usb_list.blockSignals(False)
        problem = ""
        if isinstance(result, BackendOfflineError):
            problem = "The recorder's backend is offline."
        elif isinstance(result, IpcError) and result.code == _METHOD_NOT_FOUND:
            problem = "This recorder's version cannot list USB cameras. Update NeuroWatch."
        elif isinstance(result, Exception):
            message = result.message if isinstance(result, IpcError) else str(result)
            problem = message or "Could not look for USB cameras."
        devices = result.get("devices", []) if isinstance(result, dict) else []
        for device in devices:
            if not isinstance(device, dict) or not device.get("url"):
                continue
            name = str(device.get("name") or "USB camera")
            used = bool(device.get("camera_id"))
            item = QListWidgetItem(f"{name} (already added)" if used else name)
            item.setData(Qt.ItemDataRole.UserRole, (name, str(device["url"])))
            if used:
                item.setFlags(Qt.ItemFlag.NoItemFlags)
            self._usb_list.addItem(item)
        free = [
            self._usb_list.item(row)
            for row in range(self._usb_list.count())
            if self._usb_list.item(row).flags() & Qt.ItemFlag.ItemIsSelectable
        ]
        if problem:
            set_status_tone(self._usb_status, "error")
        elif not self._usb_list.count():
            problem = "No USB camera found. Plug it in, then Look Again."
            set_status_tone(self._usb_status, "warning")
        elif not free:
            problem = "Every USB camera here is already added."
            set_status_tone(self._usb_status, "info")
        self._usb_status.setText(problem)
        self._usb_status.setVisible(bool(problem))
        # The one chosen before stays chosen; a camera is never turned on
        # (for its picture) before it is picked.
        for item in free:
            if chosen is not None and item.data(Qt.ItemDataRole.UserRole)[1] == chosen[1]:
                self._usb_list.setCurrentItem(item)
        self._on_usb_chosen()

    def _chosen_usb(self) -> tuple[str, str] | None:
        """The name and address of the camera chosen in the list."""
        item = self._usb_list.currentItem()
        if item is None or not item.flags() & Qt.ItemFlag.ItemIsSelectable:
            return None
        name, url = item.data(Qt.ItemDataRole.UserRole)
        return name, url

    def _on_usb_chosen(self) -> None:
        """Set the camera up as the one chosen, and show its picture."""
        chosen = self._chosen_usb()
        self._usb_name.setEnabled(chosen is not None)
        self._usb_record.setEnabled(chosen is not None and not self._records_all)
        self._usb_record.setChecked(self._local_enabled.isChecked())
        self._sync_add_button()
        if chosen is None:
            return
        name, url = chosen
        if self._usb_address != url:
            # A name typed for another camera is not this one's.
            self._name.clear()
            self._set_mode("urls")
            self._use_usb_camera(name, url)
        self._usb_name.setText(self._name.text())
        self._sync_add_button()
        if self._usb_tested != url:
            self._usb_tested = url
            self._on_test()

    def _name_usb_camera(self, text: str) -> None:
        self._name.setText(text)
        self._sync_add_button()

    def _record_usb_camera(self, on: bool) -> None:
        if self._local_enabled.isEnabled():
            self._local_enabled.setChecked(on)

    def _show_camera_tab(self, mode: str) -> None:
        self._set_mode(mode)
        self._tabs.setCurrentWidget(self._camera_tab)

    # ------------------------------------------------------------------
    # Camera tab: name, credentials, and where the streams come from
    # ------------------------------------------------------------------

    def _build_camera_tab(self) -> QWidget:
        w = QWidget()
        vl = QVBoxLayout(w)
        vl.setSpacing(8)

        form = QFormLayout()
        form.setLabelAlignment(Qt.AlignmentFlag.AlignRight)
        self._name = QLineEdit()
        self._name.setPlaceholderText("Front Door")
        form.addRow("Name:", self._name)
        self._user = QLineEdit()
        self._user.setPlaceholderText("admin")
        form.addRow("Username:", self._user)
        self._pass = QLineEdit()
        self._pass.setEchoMode(QLineEdit.EchoMode.Password)
        self._pass.setPlaceholderText("••••••••")
        form.addRow("Password:", self._pass)
        self._allow_password_text = QCheckBox(
            "Allow sending the password unencrypted (for older cameras on plain HTTP)"
        )
        self._allow_password_text.setToolTip(
            "Only for cameras that reject every other way of signing in. Anyone on the "
            "network between this computer and the camera could read the password.\n\n"
            "Thumbnail snapshots follow this setting too: for a web portal (NeuroWatch "
            "Cloud) thumbnail, NeuroWatch can ask the camera for its own JPEG snapshot, "
            "and sends the password unencrypted over plain HTTP for it only when this is "
            "on. Otherwise the thumbnail comes from the camera's video stream."
        )
        form.addRow("", self._allow_password_text)

        mode_row = QWidget()
        mode_layout = QHBoxLayout(mode_row)
        mode_layout.setContentsMargins(0, 0, 0, 0)
        self._mode_onvif = QRadioButton("Automatic")
        self._mode_onvif.setToolTip(
            "Asks the camera over ONVIF; if ONVIF is off, tries the usual RTSP addresses"
        )
        self._mode_urls = QRadioButton("Stream URLs")
        self._mode_urls.setToolTip("Type the camera's RTSP (or other) addresses yourself")
        self._mode_group = QButtonGroup(self)
        self._mode_group.addButton(self._mode_onvif)
        self._mode_group.addButton(self._mode_urls)
        mode_layout.addWidget(self._mode_onvif)
        mode_layout.addWidget(self._mode_urls)
        mode_layout.addStretch()
        form.addRow("Streams:", mode_row)
        vl.addLayout(form)

        self._simple_tab = self._build_simple_tab()
        self._advanced_tab = self._build_advanced_tab()
        self._source_stack = QStackedWidget()
        self._source_stack.addWidget(self._simple_tab)
        self._source_stack.addWidget(self._advanced_tab)
        vl.addWidget(self._source_stack)
        vl.addWidget(self._build_certificate_section())

        notes_form = QFormLayout()
        notes_form.setLabelAlignment(Qt.AlignmentFlag.AlignRight)
        self._notes = QLineEdit()
        self._notes.setPlaceholderText("Optional")
        self._auto_follow = QCheckBox(AUTO_FOLLOW_TEXT)
        self._auto_follow.setObjectName("cameraAutoFollowIp")
        self._auto_follow.setToolTip(AUTO_FOLLOW_TIP)
        # Beside the notes: a row of its own makes the dialog taller than a
        # 600 px screen.
        notes_row = QHBoxLayout()
        notes_row.setSpacing(12)
        notes_row.addWidget(self._notes, stretch=1)
        notes_row.addWidget(self._auto_follow)
        notes_form.addRow("Notes:", notes_row)
        vl.addLayout(notes_form)
        # Kept: a layout does not hold on to a Python item.
        self._source_gap = PageGap(self._source_stack)
        vl.addItem(self._source_gap)
        cert_form = self._cert_box.layout()
        assert isinstance(cert_form, QFormLayout)
        align_labels(form, self._simple_form, self._advanced_form, cert_form, notes_form)

        self._mode_onvif.setChecked(True)
        self._mode_onvif.toggled.connect(self._on_mode_toggled)
        return w

    def _build_certificate_section(self) -> QWidget:
        """How the camera's certificate is trusted; shown for rtsps:// only."""
        self._cert_box = QWidget()
        form = QFormLayout(self._cert_box)
        form.setContentsMargins(0, 0, 0, 0)
        form.setLabelAlignment(Qt.AlignmentFlag.AlignRight)
        selectable = Qt.TextInteractionFlag.TextSelectableByMouse
        self._cert_label = QLabel()
        self._cert_label.setWordWrap(True)
        self._cert_label.setTextInteractionFlags(selectable)
        self._cert_label.setAccessibleName("Camera certificate")
        form.addRow("Certificate:", self._cert_label)
        self._cert_changed = QLabel()
        self._cert_changed.setWordWrap(True)
        self._cert_changed.setTextInteractionFlags(selectable)
        set_status_tone(self._cert_changed, "error")
        form.addRow("", self._cert_changed)
        actions = QWidget()
        actions_layout = QHBoxLayout(actions)
        actions_layout.setContentsMargins(0, 0, 0, 0)
        self._cert_accept_btn = QPushButton("Accept New Certificate")
        set_button_variant(self._cert_accept_btn, "secondary")
        self._cert_accept_btn.clicked.connect(self._on_accept_certificate)
        self._cert_reset_btn = QPushButton("Reset Pinned Certificate")
        set_button_variant(self._cert_reset_btn, "secondary")
        self._cert_reset_btn.setToolTip(
            "Forget the pinned certificate: the next connection trusts and pins the one "
            "the camera presents then."
        )
        self._cert_reset_btn.clicked.connect(self._on_reset_certificate)
        actions_layout.addWidget(self._cert_accept_btn)
        actions_layout.addWidget(self._cert_reset_btn)
        actions_layout.addStretch()
        form.addRow("", actions)
        self._cert_status = QLabel()
        self._cert_status.setWordWrap(True)
        form.addRow("", self._cert_status)
        self._skip_check = QCheckBox(SKIP_CHECK_TEXT)
        self._skip_check.setToolTip(SKIP_CHECK_DETAIL)
        form.addRow("", self._skip_check)
        skip_hint = QLabel(SKIP_CHECK_DETAIL)
        skip_hint.setWordWrap(True)
        set_label_role(skip_hint, "hint")
        form.addRow("", skip_hint)
        # Follows the main stream, whichever way it is chosen.
        self._a_url.textChanged.connect(self._sync_certificate_section)
        self._s_main_combo.currentIndexChanged.connect(self._sync_certificate_section)
        self._sync_certificate_section()
        return self._cert_box

    def _sync_certificate_section(self) -> None:
        """Certificates exist for rtsps:// streams only: hidden (and the skip
        option off) for any other."""
        rtsps = is_rtsps(self._main_url())
        self._cert_box.setHidden(not rtsps)
        self._skip_check.setEnabled(rtsps)
        self._show_certificate()

    def _show_certificate(self) -> None:
        state = self._cert_state
        self._cert_label.setText(state.pinned_text())
        changed = state.changed_text()
        self._cert_changed.setText(changed)
        self._cert_changed.setHidden(not changed)
        # Reset and accept act on the saved camera, so only when editing one.
        saved = self._is_edit and self._camera_id is not None
        self._cert_accept_btn.setHidden(not (saved and state.rejected))
        self._cert_reset_btn.setHidden(not (saved and state.pinned))
        idle = self._cert_worker is None
        self._cert_accept_btn.setEnabled(idle)
        self._cert_reset_btn.setEnabled(idle)
        self._cert_status.setHidden(not self._cert_status.text())

    def _load_certificate_status(self) -> None:
        if not self._camera_id or self._cert_worker is not None:
            return
        worker = _RpcWorker(self._endpoint, "camera.certificate.status", {"id": self._camera_id})
        worker.done.connect(self._on_certificate_status)
        worker.finished.connect(worker.deleteLater)
        self._cert_worker = worker
        worker.start()

    def _on_certificate_status(self, result: object) -> None:
        # An error (or an older recorder) leaves what the config says.
        self._cert_worker = None
        state = CertificateState.from_reply(result)
        if state is not None:
            self._cert_state = state
        self._show_certificate()

    def _on_reset_certificate(self) -> None:
        if not self._camera_id or self._cert_worker is not None:
            return
        if not confirm_action(
            self,
            "Reset pinned certificate",
            "Forget the certificate pinned for this camera?",
            confirm_text="Reset Certificate",
            destructive=True,
            informative_text="The camera connects again now, and the certificate it presents "
            "then is trusted and pinned.",
        ):
            return
        self._run_certificate_call("camera.certificate.reset", {"id": self._camera_id})

    def _on_accept_certificate(self) -> None:
        rejected = self._cert_state.rejected
        if not self._camera_id or not rejected or self._cert_worker is not None:
            return
        if not confirm_action(
            self,
            "Accept new certificate",
            "Trust the camera's new certificate?",
            confirm_text="Accept Certificate",
            informative_text="Only if you expect this change. If you can, compare this "
            "fingerprint with the one in the camera's own settings:\n"
            + format_fingerprint(rejected),
        ):
            return
        self._run_certificate_call(
            "camera.certificate.accept", {"id": self._camera_id, "sha256": rejected}
        )

    def _run_certificate_call(self, method: str, params: dict) -> None:
        worker = _RpcWorker(self._endpoint, method, params)
        worker.done.connect(self._on_certificate_reply)
        worker.finished.connect(worker.deleteLater)
        self._cert_worker = worker
        set_status_tone(self._cert_status, "info")
        self._cert_status.setText("Saving…")
        self._show_certificate()
        worker.start()

    def _on_certificate_reply(self, result: object) -> None:
        self._cert_worker = None
        state = CertificateState.from_reply(result)
        if state is None:
            if isinstance(result, IpcError):
                reason = result.message
            elif isinstance(result, Exception):
                reason = str(result)
            else:
                reason = "the recorder did not answer as expected"
            set_status_tone(self._cert_status, "error")
            self._cert_status.setText(f"The certificate was not changed: {reason}")
        else:
            self._cert_state = state
            set_status_tone(self._cert_status, "success")
            self._cert_status.setText("Saved. The camera connects again now.")
        self._show_certificate()

    def _mode(self) -> str:
        """``"onvif"`` or ``"urls"``: how this camera's streams are chosen."""
        return "onvif" if self._mode_onvif.isChecked() else "urls"

    def _set_mode(self, mode: str) -> None:
        (self._mode_onvif if mode == "onvif" else self._mode_urls).setChecked(True)
        self._on_mode_toggled()

    def _on_mode_toggled(self, _checked: bool = False) -> None:
        onvif = self._mode() == "onvif"
        self._source_stack.setCurrentWidget(self._simple_tab if onvif else self._advanced_tab)
        if onvif:
            # Start from the address typed as a URL.
            if not self._s_host.text().strip():
                host, _port = _url_host_port(self._a_url.text())
                if host:
                    self._s_host.setText(host)
        elif not self._a_url.text().strip():
            # Start from the streams the camera offered, to adjust them.
            main, sub = self._chosen_streams()
            if main is not None:
                self._a_url.setText(main.url or "")
                self._a_sub_url.setText(sub.url or "" if sub else "")
                rest = [c.url for c in self._discovered if c.url and c not in (main, sub)]
                self._a_more_streams.setPlainText("\n".join(u for u in rest if u))
        self._update_credential_fields()
        self._sync_certificate_section()

    def _chosen_streams(self) -> tuple[StreamChoice | None, StreamChoice | None]:
        """The ONVIF main and grid streams chosen, if any."""
        main_idx = self._s_main_combo.currentData()
        sub_idx = self._s_sub_combo.currentData()
        # While the lists are refilled, an index may outlive its stream.
        found = self._discovered
        main = found[main_idx] if isinstance(main_idx, int) and 0 <= main_idx < len(found) else None
        sub = found[sub_idx] if isinstance(sub_idx, int) and 0 <= sub_idx < len(found) else None
        return main, sub

    def _password(self) -> str:
        """The password typed. The saved one stays with the recorder."""
        return self._pass.text()

    def _saved_camera_id(self) -> str | None:
        """The camera being edited, for checks the recorder runs with its saved
        login (no new password typed): Test Connection and Load Streams."""
        if self._is_edit and self._camera_id and not self._pass.text():
            return self._camera_id
        return None

    def _credentials(self) -> tuple[str, str]:
        """(username, password); none for devices that take no credentials."""
        if self._mode() == "urls" and _is_local_device(self._a_url.text()):
            return "", ""
        user = self._user.text().strip()
        return (user, self._password()) if user else ("", "")

    def _build_simple_tab(self) -> QWidget:
        w = QWidget()
        vl = QVBoxLayout(w)
        vl.setContentsMargins(0, 0, 0, 0)
        vl.setSpacing(8)

        form = QFormLayout()
        self._simple_form = form
        form.setLabelAlignment(Qt.AlignmentFlag.AlignRight)

        address_row = QWidget()
        address_layout = QHBoxLayout(address_row)
        address_layout.setContentsMargins(0, 0, 0, 0)
        address_layout.setSpacing(6)
        self._s_host = QLineEdit()
        self._s_host.setPlaceholderText("192.168.1.100")
        self._s_host.setMinimumWidth(140)
        address_layout.addWidget(self._s_host, stretch=1)
        address_layout.addWidget(QLabel("Port:"))
        self._s_port = QSpinBox()
        self._s_port.setRange(1, 65535)
        self._s_port.setValue(80)
        self._s_port.setToolTip(
            "Optional: the camera's ONVIF or RTSP port if it is not a usual one"
        )
        self._s_port.setMaximumWidth(90)
        address_layout.addWidget(self._s_port)
        self._discover_btn = QPushButton("Load Streams")
        set_button_variant(self._discover_btn, "secondary")
        self._discover_btn.setToolTip(
            "Ask the camera for its streams: over ONVIF, else at the usual RTSP addresses"
        )
        self._discover_btn.clicked.connect(self._on_discover)
        address_layout.addWidget(self._discover_btn)
        form.addRow("Address:", address_row)

        self._brand_combo = QComboBox()
        self._brand_combo.addItem("Identify automatically", "")
        for brand_id, label in camera_brands.choices():
            self._brand_combo.addItem(label, brand_id)
        self._brand_combo.setToolTip(
            "Optional: the camera's maker, for the right password hint and set-up steps"
        )
        self._brand_combo.currentIndexChanged.connect(self._sync_brand_hint)
        form.addRow("Brand:", self._brand_combo)
        self._brand_hint = QLabel()
        self._brand_hint.setWordWrap(True)
        self._brand_hint.setTextFormat(Qt.TextFormat.PlainText)
        self._brand_hint.setVisible(False)
        form.addRow("", self._brand_hint)

        self._discover_status = StatusLine()
        form.addRow("", self._discover_status)
        self._setup_progress = SetupProgress()
        form.addRow("", self._setup_progress)
        auto_row = QWidget()
        auto_layout = QHBoxLayout(auto_row)
        auto_layout.setContentsMargins(0, 0, 0, 0)
        self._auto_enable_btn = QPushButton()
        set_button_variant(self._auto_enable_btn, "primary")
        self._auto_enable_btn.clicked.connect(self._on_auto_enable)
        auto_layout.addWidget(self._auto_enable_btn)
        auto_layout.addStretch(1)
        self._auto_enable_row = auto_row
        auto_row.setVisible(False)
        form.addRow("", auto_row)
        self._next_steps = QLabel()
        self._next_steps.setWordWrap(True)
        self._next_steps.setTextFormat(Qt.TextFormat.PlainText)
        self._next_steps.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        set_label_role(self._next_steps, "hint")
        self._next_steps.setVisible(False)
        form.addRow("", self._next_steps)

        self._s_main_combo = QComboBox()
        self._s_main_combo.setToolTip(
            "Recorded, and shown in single view. Usually the highest resolution."
        )
        form.addRow("Main stream:", self._s_main_combo)
        self._s_main_url = self._stream_url_label()
        form.addRow("", self._s_main_url)

        self._s_sub_combo = QComboBox()
        self._s_sub_combo.setToolTip(
            "Shown in multi-camera grids. Usually the lowest resolution. "
            "Any stream can also be picked per view from a tile's right-click menu."
        )
        form.addRow("Grid stream:", self._s_sub_combo)
        self._s_sub_url = self._stream_url_label()
        form.addRow("", self._s_sub_url)
        self._media_info = self._stream_url_label()
        self._media_info.setToolTip(
            "The main stream's audio, and whether the camera can pan and tilt"
        )
        form.addRow("", self._media_info)
        self._s_main_combo.currentIndexChanged.connect(self._sync_stream_urls)
        self._s_sub_combo.currentIndexChanged.connect(self._sync_stream_urls)

        vl.addLayout(form)
        self._show_stream_choices([], None, None)
        return w

    @staticmethod
    def _stream_url_label() -> QLabel:
        """The chosen stream's address under its list (never with credentials)."""
        label = QLabel()
        label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        label.setWordWrap(True)
        set_label_role(label, "hint")
        label.setVisible(False)
        return label

    def _sync_stream_urls(self, _index: int = 0) -> None:
        main, sub = self._chosen_streams()
        for label, stream in ((self._s_main_url, main), (self._s_sub_url, sub)):
            url = _split_credentials(stream.url or "")[0] if stream else ""
            label.setText(url)
            label.setVisible(bool(url))
        media = ""
        if self._media_known and main is not None:
            ptz = self._candidate.ptz_supported if self._candidate else None
            media = media_summary(main, ptz)
        self._media_info.setText(media)
        self._media_info.setVisible(bool(media))

    def _show_stream_choices(
        self, choices: list[StreamChoice], main_url: str | None, sub_url: str | None
    ) -> None:
        """Fill the stream lists; preselect the streams with these URLs."""
        self._discovered = list(choices)
        if not choices:
            self._media_known = False
        self._s_main_combo.clear()
        self._s_sub_combo.clear()
        if not choices:
            self._s_main_combo.addItem("Load the camera's streams first", None)
            self._s_sub_combo.addItem("Load the camera's streams first", None)
            self._s_main_combo.setEnabled(False)
            self._s_sub_combo.setEnabled(False)
            self._sync_stream_urls()
            return
        self._s_main_combo.setEnabled(True)
        self._s_sub_combo.setEnabled(True)
        self._s_sub_combo.addItem("Same as main stream", None)
        for i, choice in enumerate(choices):
            self._s_main_combo.addItem(choice.label or f"Stream {i + 1}", i)
            self._s_sub_combo.addItem(choice.label or f"Stream {i + 1}", i)
        urls = [c.url for c in choices]
        if main_url in urls:
            self._s_main_combo.setCurrentIndex(urls.index(main_url))
        if sub_url and sub_url in urls:
            self._s_sub_combo.setCurrentIndex(urls.index(sub_url) + 1)  # 0: same as main
        self._sync_stream_urls()

    def _build_advanced_tab(self) -> QWidget:
        w = QWidget()
        vl = QVBoxLayout(w)
        vl.setContentsMargins(0, 0, 0, 0)
        vl.setSpacing(8)

        form = QFormLayout()
        self._advanced_form = form
        form.setLabelAlignment(Qt.AlignmentFlag.AlignRight)

        self._a_url = QLineEdit()
        self._a_url.setPlaceholderText("rtsp://192.168.1.100:554/stream1")
        self._a_url.setToolTip("Recorded, and shown in single view. Leave the password out.")
        main_row = QWidget()
        main_layout = QHBoxLayout(main_row)
        main_layout.setContentsMargins(0, 0, 0, 0)
        main_layout.setSpacing(6)
        main_layout.addWidget(self._a_url, stretch=1)
        self._usb_btn = QPushButton("USB camera…")
        self._usb_btn.setAccessibleName("Choose a USB camera")
        self._usb_btn.setToolTip("Use a USB camera plugged into this computer")
        set_button_variant(self._usb_btn, "secondary")
        self._usb_btn.clicked.connect(self._on_usb_cameras)
        main_layout.addWidget(self._usb_btn)
        form.addRow("Main URL:", main_row)

        self._a_sub_url = QLineEdit()
        self._a_sub_url.setPlaceholderText("rtsp://…  (optional: a smaller stream for grids)")
        form.addRow("Grid URL:", self._a_sub_url)

        self._a_more_streams = QPlainTextEdit()
        self._a_more_streams.setFixedHeight(52)
        self._a_more_streams.setPlaceholderText("rtsp://…/stream3  (optional, one URL per line)")
        self._a_more_streams.setToolTip(
            "Further streams (e.g. a third stream), selectable per view from a "
            "tile's right-click menu."
        )
        form.addRow("More streams:", self._a_more_streams)
        self._a_url.textChanged.connect(self._update_credential_fields)

        self._a_protocol = QComboBox()
        for p in ("Auto", "RTSP", "RTMP", "MJPEG", "V4L2", "File"):
            self._a_protocol.addItem(p)
        form.addRow("Protocol:", self._a_protocol)

        options = QWidget()
        options_layout = QHBoxLayout(options)
        options_layout.setContentsMargins(0, 0, 0, 0)
        self._a_tcp = QRadioButton("TCP (recommended)")
        self._a_udp = QRadioButton("UDP")
        self._a_tcp.setChecked(True)
        transport = QButtonGroup(self)
        transport.addButton(self._a_tcp)
        transport.addButton(self._a_udp)
        options_layout.addWidget(self._a_tcp)
        options_layout.addWidget(self._a_udp)
        options_layout.addStretch()
        form.addRow("Transport:", options)

        vl.addLayout(form)
        return w

    def _update_credential_fields(self) -> None:
        enabled = not (self._mode() == "urls" and _is_local_device(self._a_url.text()))
        self._user.setEnabled(enabled)
        self._pass.setEnabled(enabled)

    def _on_usb_cameras(self) -> None:
        """Ask the backend for the USB cameras plugged into this computer."""
        if self._usb_worker is not None:
            return
        self._usb_btn.setEnabled(False)
        worker = _RpcWorker(self._endpoint, "camera.local_devices")
        worker.done.connect(self._on_usb_devices)
        worker.finished.connect(worker.deleteLater)
        self._usb_worker = worker
        worker.start()

    def _on_usb_devices(self, result: object) -> None:
        """Offer the cameras found; those another camera uses cannot be chosen."""
        self._usb_worker = None
        self._usb_btn.setEnabled(True)
        menu = themed_menu(self._usb_btn)
        # One menu per answer: it goes once it hides (after a choice is made,
        # the choice runs first), so clicks do not pile menus on the button.
        menu.aboutToHide.connect(menu.deleteLater)
        if isinstance(result, BackendOfflineError):
            menu.addAction("The recorder's backend is offline").setEnabled(False)
        elif isinstance(result, Exception):
            message = result.message if isinstance(result, IpcError) else str(result)
            menu.addAction(message or "Could not look for USB cameras").setEnabled(False)
        else:
            devices = result.get("devices", []) if isinstance(result, dict) else []
            devices = [d for d in devices if isinstance(d, dict) and d.get("url")]
            if not devices:
                menu.addAction("No USB cameras found").setEnabled(False)
            for device in devices:
                name = str(device.get("name") or "USB camera")
                url = str(device["url"])
                used_by = device.get("camera_id")
                if used_by and used_by != self._camera_id:
                    menu.addAction(f"{name} (already added)").setEnabled(False)
                    continue
                action = menu.addAction(name)
                action.setToolTip(url)
                action.triggered.connect(
                    lambda _checked=False, n=name, u=url: self._use_usb_camera(n, u)
                )
        self._usb_menu = menu
        menu.popup(self._usb_btn.mapToGlobal(self._usb_btn.rect().bottomLeft()))

    def _use_usb_camera(self, name: str, url: str) -> None:
        """Fill the stream URLs for a USB camera: one stream, no login."""
        self._usb_address = url.strip()
        self._a_url.setText(url)
        self._a_sub_url.clear()
        self._a_more_streams.clear()
        self._a_protocol.setCurrentIndex(0)  # Auto: the address says what it is
        if not self._name.text().strip():
            self._name.setText(name)

    # ------------------------------------------------------------------
    # Recording tab
    # ------------------------------------------------------------------

    def _build_recording_tab(self) -> QWidget:
        from neurowatch.widgets.form_parts import settings_card

        w = QWidget()
        w.setObjectName("cameraRecordingPage")
        vl = QVBoxLayout(w)
        vl.setContentsMargins(4, 4, 8, 4)
        vl.setSpacing(14)

        # ── Recording on or off, what it does now, and the default mode ──
        card, body, heading = settings_card("Recording")
        self._rec_start_btn = QPushButton("Start Now")
        self._rec_start_btn.setToolTip("Record now, whatever the schedule says")
        set_button_variant(self._rec_start_btn, "secondary")
        self._rec_start_btn.setEnabled(self._is_edit)
        self._rec_start_btn.clicked.connect(self._on_rec_start)
        heading.addWidget(self._rec_start_btn)
        self._rec_stop_btn = QPushButton("Stop Now")
        self._rec_stop_btn.setToolTip("Stop recording now, whatever the schedule says")
        set_button_variant(self._rec_stop_btn, "danger")
        self._rec_stop_btn.setEnabled(self._is_edit)
        self._rec_stop_btn.clicked.connect(self._on_rec_stop)
        heading.addWidget(self._rec_stop_btn)
        self._local_enabled = QCheckBox("Record this camera")
        self._local_enabled.setToolTip("Save this camera's video on this computer")
        self._local_enabled.setChecked(not self._is_edit)
        body.addWidget(self._local_enabled)
        self._records_all_lbl = QLabel(
            "Enabled globally: Settings → Recording → Enable local recording for all "
            "cameras is on. Turn it off there to choose cameras one by one."
        )
        self._records_all_lbl.setWordWrap(True)
        set_label_role(self._records_all_lbl, "hint")
        body.addWidget(self._records_all_lbl)
        self._records_all_lbl.setVisible(self._records_all)
        if self._records_all:
            self._local_enabled.setChecked(True)
            self._local_enabled.setEnabled(False)
        self._policy_status_lbl = StatusLine()
        set_label_role(self._policy_status_lbl, "hint")
        body.addWidget(self._policy_status_lbl)
        self._rec_status_lbl = QLabel()
        set_label_role(self._rec_status_lbl, "hint")
        self._rec_status_lbl.setWordWrap(True)
        body.addWidget(self._rec_status_lbl)
        self._rec_status_lbl.hide()
        vl.addWidget(card)

        # Preserve the unused legacy string without advertising cron as an
        # enforced schedule. All new schedules use explicit weekly windows.
        self._rec_schedule = QLineEdit()
        self._rec_schedule.hide()
        self._policy_editor = RecordingPolicyEditor(self._recording_policy, mode_host=body)
        self._policy_editor.copy_button.setEnabled(self._is_edit)
        self._policy_editor.copy_requested.connect(self._copy_recording_policy)
        vl.addWidget(self._policy_editor)

        # ── Where recordings go ────────────────────────────────────────
        card, body, _ = settings_card(
            "Storage", "Where this camera's recordings go, and how much space they may use."
        )
        storage = QGridLayout()
        storage.setHorizontalSpacing(14)
        storage.setVerticalSpacing(8)
        storage.setColumnStretch(1, 1)
        local_storage_row = QHBoxLayout()
        local_storage_row.setSpacing(6)
        self._local_storage = QLineEdit()
        self._local_storage.setPlaceholderText("Default folder (Settings)")
        local_storage_row.addWidget(self._local_storage, 1)
        local_browse_btn = QPushButton("Browse…")
        local_browse_btn.setAccessibleName("Browse local storage path")
        set_button_variant(local_browse_btn, "secondary")
        local_browse_btn.clicked.connect(self._browse_local_storage)
        local_storage_row.addWidget(local_browse_btn)
        storage.addWidget(QLabel("Folder"), 0, 0)
        storage.addLayout(local_storage_row, 0, 1)
        self._local_quota = QSpinBox()
        self._local_quota.setRange(0, 100000)
        self._local_quota.setSuffix(" GB")
        self._local_quota.setSpecialValueText("No limit")
        self._local_quota.setValue(0)
        self._local_quota.setMinimumWidth(140)
        self._local_quota.setToolTip(
            "When this camera's recordings reach this size, the oldest are deleted"
        )
        storage.addWidget(QLabel("Space limit"), 1, 0)
        storage.addWidget(self._local_quota, 1, 1, Qt.AlignmentFlag.AlignLeft)
        body.addLayout(storage)
        vl.addWidget(card)

        # ── Export watermark ───────────────────────────────────────────
        card, body, _ = settings_card(
            "Export watermark",
            "Burned into this camera's exported clips and snapshots (not its recordings).",
        )
        self._watermark_combo = QComboBox()
        self._watermark_combo.setAccessibleName("Export watermark")
        for mode in watermark.CAMERA_MODES:
            self._watermark_combo.addItem(
                watermark.camera_mode_label(mode, self._watermark_default), mode
            )
        self._watermark_combo.setCurrentIndex(
            max(0, self._watermark_combo.findData(self._watermark_mode))
        )
        body.addWidget(self._watermark_combo)
        vl.addWidget(card)
        vl.addStretch()
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QFrame.Shape.NoFrame)
        scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        scroll.setWidget(w)
        self._recording_scroll = scroll
        return scroll

    def _show_rec_status(self, text: str) -> None:
        self._rec_status_lbl.setText(text)
        self._rec_status_lbl.setVisible(bool(text))

    def _copy_recording_policy(self) -> None:
        from neurowatch.dialogs.copy_recording_policy_dialog import CopyRecordingPolicyDialog

        if not self._camera_id:
            return
        policy = self._policy_editor.policy()
        problem = policy_problem(policy)
        if problem:
            self._show_rec_status(problem)
            return
        self._copy_policy_dialog = CopyRecordingPolicyDialog(
            self._endpoint, self._camera_id, policy, self
        )
        self._copy_policy_dialog.copied.connect(self.recording_policy_copied)
        self._copy_policy_dialog.open()

    def _build_motion_tab(self) -> QWidget:
        from neurowatch.widgets.camera_plugins import CameraPlugins
        from neurowatch.widgets.form_parts import OptionCard, settings_card

        w = QWidget()
        w.setObjectName("cameraMotionPage")
        vl = QVBoxLayout(w)
        vl.setContentsMargins(4, 4, 8, 4)
        vl.setSpacing(14)

        # ── Analytics plugins ───────────────────────────────────────────
        card, body, _ = settings_card(
            "Plugins",
            "Find people, vehicles, animals or motion in this camera's picture. Changes "
            "made here are saved at once, not with the rest of this window.",
        )
        self._plugins = CameraPlugins(self._camera_id, self._endpoint)
        body.addWidget(self._plugins)
        vl.addWidget(card)

        # ── The camera's own events ─────────────────────────────────────
        card, body, _ = settings_card(
            "Camera's own events",
            "Cameras that detect motion and other events themselves report them to "
            "NeuroWatch over ONVIF.",
        )
        camera_card = OptionCard(
            "Use the camera's events",
            "The camera reports motion over ONVIF, at no cost to this computer. Cameras "
            "with analytics also report intrusion, line crossing, tampering and alarm "
            "inputs. Set its areas and sensitivity in the camera's web settings.",
        )
        self._camera_events = camera_card.checkbox
        self._camera_events.setChecked(uses_camera_events(self._motion))
        self._motion_status_lbl = camera_card.status
        body.addWidget(camera_card)

        vl.addWidget(card)

        # A stretch factor: the box with the option would share the free height.
        vl.addStretch(1)
        self._motion_scroll = _page_scroll(w)
        return self._motion_scroll

    def _build_decoding_tab(self) -> QWidget:
        """Decoding on this recorder all the time, for plugins (``always_decode``)."""
        from neurowatch.widgets.form_parts import settings_card

        w = QWidget()
        w.setObjectName("cameraDecodingPage")
        vl = QVBoxLayout(w)
        vl.setContentsMargins(4, 4, 8, 4)
        vl.setSpacing(14)
        card, body, _ = settings_card(
            "Decode on this recorder all the time",
            "Analytics plugins use NeuroWatch's decoded pictures instead of decoding the "
            "camera again. Without this they get them only while a video wall shows the "
            "camera. Each ticked stream is decoded all the time, which uses the processor "
            "or graphics card even when nobody watches.",
        )
        self._always_main = QCheckBox("Main stream")
        self._always_main.setChecked("main" in self._always_decode)
        self._always_sub = QCheckBox("Sub stream")
        self._always_sub.setChecked("sub" in self._always_decode)
        decode_row = QHBoxLayout()
        decode_row.addWidget(self._always_main)
        decode_row.addWidget(self._always_sub)
        decode_row.addStretch(1)
        body.addLayout(decode_row)
        hint = QLabel(
            "Leave both off unless a plugin needs pictures while no wall shows the camera: "
            "a plugin can also decode the camera itself (Plugins → the camera → Settings → "
            "Decoding)."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        body.addWidget(hint)
        vl.addWidget(card)
        vl.addStretch()
        self._decoding_scroll = _page_scroll(w)
        return self._decoding_scroll

    def _build_privacy_tab(self, camera: CameraConfig | None) -> QWidget:
        """Areas blacked out of the camera's picture (``privacy_masks``)."""
        from neurowatch.widgets.form_parts import settings_card

        w = QWidget()
        w.setObjectName("cameraPrivacyPage")
        vl = QVBoxLayout(w)
        vl.setContentsMargins(4, 4, 8, 4)
        vl.setSpacing(14)
        card, body, _ = settings_card(
            "Privacy masks",
            "Black out parts of the picture, such as a neighbour's window. NeuroWatch "
            "blacks them out before anything else sees the video: live view, recordings, "
            "exports, snapshots, the web portal and analytics plugins. Recordings made "
            "before a mask was added are not changed.",
        )
        self._privacy: PrivacyMaskEditor = PrivacyMaskEditor(
            list(camera.privacy_masks) if camera else [],
            endpoint=self._endpoint,
            camera_id=self._camera_id,
            editable=may("admin"),
        )
        body.addWidget(self._privacy)
        self._privacy_status = QLabel()
        self._privacy_status.setWordWrap(True)
        self._privacy_status.setVisible(False)
        body.addWidget(self._privacy_status)
        hint = QLabel(
            "A camera with masks is decoded and encoded again by this recorder, which needs a "
            "hardware video encoder (graphics card or processor graphics); without one that "
            "works the camera is not shown or recorded. Check the masks again after the "
            "camera is moved or re-aimed."
            if may("admin")
            else "Only administrators can change privacy masks."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        body.addWidget(hint)
        vl.addWidget(card)
        vl.addStretch()
        self._privacy_scroll: QScrollArea = _page_scroll(w)
        return self._privacy_scroll

    def _privacy_problem(self) -> str | None:
        """Why the masks cannot be saved as they are, or None."""
        if self._privacy.drawing():
            return "Finish the polygon (click its first corner) or press Escape to drop it."
        if not self._privacy.edited():
            return None
        problem = masks_problem(self._privacy.masks())
        return problem[0].upper() + problem[1:] + "." if problem else None

    def _load_motion_status(self) -> None:
        """Show the camera's event subscription and the plugins analysing it
        (edit mode, off the UI thread)."""
        if not self._camera_id or self._motion_worker is not None:
            return
        worker = _RpcWorker(self._endpoint, "motion.status", {"camera_id": self._camera_id})
        worker.done.connect(self._on_motion_status)
        worker.finished.connect(worker.deleteLater)
        self._motion_worker = worker
        worker.start()
        self._plugins.refresh()

    def _poll_motion_if_visible(self) -> None:
        if self.isVisible() and self._tabs.tabText(self._tabs.currentIndex()) == PLUGINS_TAB:
            self._load_motion_status()
        elif self.isVisible() and self._tabs.tabText(self._tabs.currentIndex()) == "Recording":
            self._load_policy_status()

    def _load_policy_status(self) -> None:
        if (
            not self._camera_id
            or self._policy_worker is not None
            or self._record_action_worker is not None
        ):
            return
        worker = _RpcWorker(self._endpoint, "recording.policy_status")
        worker.done.connect(self._on_policy_status)
        worker.finished.connect(worker.deleteLater)
        self._policy_worker = worker
        worker.start()

    def _on_policy_status(self, result: object) -> None:
        self._policy_worker = None
        if not isinstance(result, dict) or not self._camera_id:
            return
        status = result.get(self._camera_id)
        if not isinstance(status, dict):
            return
        if not self._local_enabled.isChecked():
            self._policy_status_lbl.setText("Not recording: turn on Record this camera.")
            return
        names = {"continuous": "continuously", "events": "events only", "off": "nothing"}
        mode = str(status.get("active_mode"))
        text = f"Recording {names[mode]} now" if mode in names else "Recording policy"
        if status.get("manual_override"):
            text += " (started or stopped by hand)"
        detail = str(status.get("detail") or "").strip()
        if detail:
            text += f" · {detail}"
        change = status.get("next_change_wall_minutes")
        if type(change) is int and change > 0:
            hours, minutes = divmod(change, 60)
            when = f"{hours} h {minutes} min" if hours else f"{minutes} min"
            text += f" Next scheduled change in {when}."
        self._policy_status_lbl.setText(text)

    def _on_motion_status(self, result: object) -> None:
        self._motion_worker = None
        if not isinstance(result, dict) or not self._camera_id:
            return
        if self._camera_events.isChecked() and uses_camera_events(self._motion):
            text, tone = camera_events_status(result, self._camera_id)
            self._camera_card_status(text, tone)
        elif self._camera_events.isChecked():
            self._camera_card_status("Starts when you save.", "info")
        else:
            self._camera_card_status("", "muted")
        topics = camera_event_topics(result, self._camera_id)
        self._motion_status_lbl.setToolTip(
            "The camera's names for them:\n" + "\n".join(topics) if topics else ""
        )

    def _camera_card_status(self, text: str, tone: str) -> None:
        from neurowatch.widgets.form_parts import OptionCard

        card = self._camera_events.parentWidget()
        if isinstance(card, OptionCard):
            card.set_status(text, tone)

    def _browse_local_storage(self) -> None:
        path = QFileDialog.getExistingDirectory(self, "Select Local Storage Directory")
        if path:
            self._local_storage.setText(path)

    def _on_rec_start(self) -> None:
        self._request_recording_action("start")

    def _on_rec_stop(self) -> None:
        self._request_recording_action("stop")

    def _request_recording_action(self, action: str) -> None:
        if not self._camera_id or self._record_action_worker is not None:
            return
        self._record_action = action
        self._rec_start_btn.setEnabled(False)
        self._rec_stop_btn.setEnabled(False)
        self._show_rec_status("Requesting manual recording change…")
        worker = _RpcWorker(self._endpoint, f"recording.{action}", {"id": self._camera_id})
        worker.done.connect(self._on_recording_action)
        worker.finished.connect(worker.deleteLater)
        self._record_action_worker = worker
        worker.start()

    def _on_recording_action(self, result: object) -> None:
        self._record_action_worker = None
        self._rec_start_btn.setEnabled(self._is_edit)
        self._rec_stop_btn.setEnabled(self._is_edit)
        if not isinstance(result, dict) or result.get("ok") is False:
            set_status_tone(self._rec_status_lbl, "error")
            self._show_rec_status("Recording change failed. Check the recorder and try again.")
        else:
            set_status_tone(self._rec_status_lbl, "success")
            self._show_rec_status(
                "Manual recording requested."
                if self._record_action == "start"
                else "Manual recording stopped."
            )
            self._load_policy_status()

    # ------------------------------------------------------------------
    # Pre-fill for edit mode
    # ------------------------------------------------------------------

    def _fill(self, cam: CameraConfig) -> None:
        self._name.setText(cam.name)
        url, url_user, url_password = _split_credentials(cam.url)
        self._user.setText(cam.username or url_user)
        if self._has_password:
            # Never shown: kept unless a new one is typed.
            self._pass.setPlaceholderText("Saved — type a new one to change it")
        elif url_password and not cam.username:
            # A login typed into the URL (the recorder never sends a saved
            # one): shown as a field.
            self._pass.setText(url_password)
        self._notes.setText(cam.notes)
        self._auto_follow.setChecked(cam.auto_follow_ip)
        self._a_url.setText(url)
        self._a_sub_url.setText(_split_credentials(cam.sub_url or "")[0])
        extra = [
            _split_credentials(s.url)[0] for s in cam.streams if s.url not in {cam.url, cam.sub_url}
        ]
        self._a_more_streams.setPlainText("\n".join(extra))
        self._a_tcp.setChecked(cam.transport != "udp")
        self._a_udp.setChecked(cam.transport == "udp")
        proto = (cam.protocol or "auto").capitalize()
        if proto.lower() == "auto":
            proto = "Auto"
        idx = self._a_protocol.findText(proto, Qt.MatchFlag.MatchFixedString)
        if idx >= 0:
            self._a_protocol.setCurrentIndex(idx)
        host, _port = _url_host_port(url)
        self._s_host.setText(host)
        self._allow_password_text.setChecked(bool((cam.onvif or {}).get("allow_password_text")))
        self._skip_check.setChecked(cam.tls.get("skip_check") is True)
        onvif_url = (cam.onvif or {}).get("device_url")
        onvif_port = _url_host_port(onvif_url)[1] if isinstance(onvif_url, str) else None
        if onvif_port:
            self._s_port.setValue(onvif_port)
        # A camera whose streams came from ONVIF opens with them to choose from.
        from_onvif = cam.discovery is not None or cam.onvif is not None
        choices = _saved_stream_choices(cam) if from_onvif else []
        if choices:
            self._show_stream_choices(choices, url, _split_credentials(cam.sub_url or "")[0])
            set_status_tone(self._discover_status, "info")
            self._discover_status.setText(
                "These are the streams saved with this camera. Load Streams asks the camera again."
            )
            self._set_mode("onvif")
        else:
            self._set_mode("urls")
        # Recording tab
        rec = cam.recording
        self._rec_schedule.setText(rec.schedule or "")
        # The saved choice, not whether it records now: a camera recorded by
        # the "all cameras" setting or started by hand would otherwise open
        # ticked, and Save would store that.
        self._saved_local_enabled = rec.local.enabled
        if not self._records_all:
            self._local_enabled.setChecked(rec.local.enabled)
        self._local_storage.setText(rec.local.storage_path or "")
        self._local_quota.setValue(rec.local.quota_gb or 0)

    # ------------------------------------------------------------------
    # ONVIF discovery
    # ------------------------------------------------------------------

    def _on_discover(self) -> None:
        if self._setup_worker is not None:
            return  # Load Streams runs again by itself once RTSP is on
        if self._detect_worker is not None:
            # The button reads Stop while a typed address is being checked.
            self._detect_worker.stop()
            self._discover_btn.setEnabled(False)
            set_status_tone(self._discover_status, "muted")
            self._discover_status.setText("Stopping…")
            return
        host = self._s_host.text().strip()
        if not host:
            set_status_tone(self._discover_status, "warning")
            self._discover_status.setText("Enter a camera IP address first.")
            return
        self._stop_streams_worker()
        main_before, sub_before = self._chosen_streams()
        self._keep_choice = (
            main_before.url if main_before else None,
            sub_before.url if sub_before else None,
        )
        self._show_stream_choices([], None, None)
        self._clear_guidance()

        port = self._s_port.value()
        # A device from a search is asked by its result id over ONVIF (and,
        # if ONVIF does not answer, checked at the usual RTSP stream
        # addresses); a typed address is checked over ONVIF, then at the
        # usual RTSP stream addresses.
        self._detected = None
        pick = self._search_pick
        if pick is not None and pick.address == host:
            self._pick_fallback = (host, port)
            self._load_onvif_streams(host, port, pick.candidate_id)
            return
        self._start_detect(host, port)

    def _start_detect(self, host: str, port: int) -> None:
        set_status_tone(self._discover_status, "info")
        self._discover_status.setText("Checking ONVIF…")
        logger.info("Camera detection started: host=%s, port=%d", host, port)
        worker = _DetectWorker(
            self._endpoint,
            host,
            port,
            *self._onvif_credentials(),
            self._allow_password_text.isChecked(),
            self._saved_camera_id(),
        )
        worker.progress.connect(self._on_detect_progress)
        worker.done.connect(self._on_detect_done)
        worker.finished.connect(worker.deleteLater)
        self._detect_worker = worker
        self._discover_btn.setText("Stop")
        self._discover_btn.setToolTip("Stop looking for this camera's streams")
        worker.start()

    def _load_onvif_streams(self, host: str, port: int, candidate_id: str | None) -> None:
        """Ask a device over ONVIF only: one from a search (by its result id),
        or a typed address (looked up first) when the recorder cannot check
        RTSP addresses."""
        self._discover_btn.setEnabled(False)
        set_status_tone(self._discover_status, "info")
        self._discover_status.setText("Asking the camera for its streams…")
        logger.info("ONVIF discovery started: host=%s, port=%d", host, port)
        worker = _StreamsWorker(
            self._endpoint,
            candidate_id,
            host,
            port,
            *self._onvif_credentials(),
            self._allow_password_text.isChecked(),
            self._saved_camera_id(),
        )
        worker.done.connect(self._on_discover_done)
        worker.finished.connect(worker.deleteLater)
        worker.start()
        self._streams_worker = worker

    def _onvif_credentials(self) -> tuple[str, str]:
        user = self._user.text().strip()
        return (user, self._password()) if user else ("", "")

    def _end_detect(self) -> None:
        self._detect_worker = None
        self._discover_btn.setText("Load Streams")
        self._discover_btn.setToolTip(
            "Ask the camera for its streams: over ONVIF, else at the usual RTSP addresses"
        )
        self._discover_btn.setEnabled(True)

    def _on_detect_progress(self, result: object) -> None:
        if not isinstance(result, dict):
            return
        status = DetectStatus.from_dict(result)
        if self._detect_worker is not None:
            self._setup_progress.set_steps(status.steps)
            if status.brand_id:
                self._set_detected_brand(status.brand_id)
        if status.running and status.message and self._detect_worker is not None:
            if self._discover_status.text() != "Stopping…":
                set_status_tone(self._discover_status, "info")
                self._discover_status.setText(status.message)

    def _on_detect_done(self, result: object) -> None:
        host, port = self._s_host.text().strip(), self._s_port.value()
        self._end_detect()
        if isinstance(result, IpcError) and result.code == _METHOD_NOT_FOUND:
            # An older recorder: ONVIF only, as before.
            self._load_onvif_streams(host, port, None)
            return
        if isinstance(result, IpcError):
            # The recorder's own words (e.g. another check is running).
            logger.warning("Camera detection refused: %s", result.message)
            set_status_tone(self._discover_status, "error")
            self._discover_status.setText(result.message)
            self._restore_saved_choices()
            return
        if not isinstance(result, dict):
            self._on_discover_done(result)
            return
        status = DetectStatus.from_dict(result)
        logger.info(
            "Camera detection finished: outcome=%s, method=%s", status.outcome, status.method
        )
        self._setup_progress.set_steps(status.steps)
        if status.brand_id:
            self._set_detected_brand(status.brand_id)
        found = [c for c in status.streams if c.url]
        if status.outcome != "found" or not found:
            if status.onvif_rejected:
                # No ONVIF set up with a password ONVIF refused.
                self._detected = (host, None, True)
            tone, text = detect_outcome_text(status)
            set_status_tone(self._discover_status, tone)
            self._discover_status.setText(text)
            self._restore_saved_choices()
            if status.outcome != "cancelled":
                self._offer_auto_enable(status)
                self._show_next_steps(status.outcome)
            return
        if status.candidate is not None:
            self._detected = (
                status.candidate.address or host,
                status.onvif_device_url,
                status.onvif_rejected,
            )
        self._on_discover_done(
            {
                "candidate": result.get("candidate"),
                "streams": result.get("streams"),
                "main_stream_id": status.main_stream_id,
                "sub_stream_id": status.sub_stream_id,
            }
        )
        tone, text = detect_outcome_text(status)
        set_status_tone(self._discover_status, tone)
        self._discover_status.setText(text)

    def _stop_detect_worker(self) -> None:
        w = self._detect_worker
        if w is None:
            return
        for signal, slot in (
            (w.progress, self._on_detect_progress),
            (w.done, self._on_detect_done),
        ):
            try:
                signal.disconnect(slot)
            except Exception:
                pass
        w.stop()  # it cancels the check; the backend also ends it when unpolled
        retire(w)  # still running: kept until it finishes, never destroyed running
        self._detect_worker = None

    def _on_discover_done(self, result: object) -> None:
        self._discover_btn.setEnabled(True)
        self._streams_worker = None

        if isinstance(result, BackendOfflineError):
            set_status_tone(self._discover_status, "error")
            self._discover_status.setText("Backend offline — cannot reach cameras.")
            return
        fallback, self._pick_fallback = self._pick_fallback, None
        if isinstance(result, Exception) or not isinstance(result, dict):
            message = result.message if isinstance(result, IpcError) else str(result)
            logger.warning("ONVIF discovery failed: %s", message)
            if (
                fallback is not None
                and fallback[0] == self._s_host.text().strip()
                and onvif_failure_may_fall_back(message)
            ):
                # A search result whose ONVIF does not answer may still
                # stream at the usual RTSP addresses.
                self._start_detect(*fallback)
                return
            set_status_tone(self._discover_status, "error")
            self._discover_status.setText(
                f"The camera's streams could not be read: {message}. "
                "Check the address and password, or choose Enter stream URLs."
            )
            self._restore_saved_choices()
            return

        candidate_raw = result.get("candidate")
        if isinstance(candidate_raw, dict):
            self._candidate = Candidate.from_dict(candidate_raw)
        choices = [
            StreamChoice.from_dict(s) for s in result.get("streams", []) if isinstance(s, dict)
        ]
        choices = [c for c in choices if c.url]
        if not choices:
            logger.warning("ONVIF discovery returned no streams")
            set_status_tone(self._discover_status, "warning")
            self._discover_status.setText(
                "The camera offered no streams. Choose Enter stream URLs instead."
            )
            self._restore_saved_choices()
            return

        logger.info("ONVIF discovery found %d stream(s)", len(choices))
        self._media_known = True
        # Highest resolution first, so Stream 1 is the main stream as on most NVRs.
        self._discovered = sorted(choices, key=lambda c: -c.pixels)
        candidate = self._candidate
        found = "Found 1 stream." if len(choices) == 1 else f"Found {len(choices)} streams."
        if candidate and candidate.state == "already_added":
            set_status_tone(self._discover_status, "warning")
            self._discover_status.setText(f"{found} {candidate.status_text}.")
        else:
            set_status_tone(self._discover_status, "success")
            self._discover_status.setText(found)

        if not self._name.text():
            title = candidate.title if candidate else ""
            self._name.setText(title if title and title != "ONVIF device" else self._s_host.text())
        # Keep the streams chosen before, else take the backend's suggestion:
        # main the largest, grid the smallest.
        by_id = {c.stream_id: c.url for c in self._discovered}
        kept_main, kept_sub = self._keep_choice
        urls = [c.url for c in self._discovered]
        main_url = kept_main if kept_main in urls else by_id.get(str(result.get("main_stream_id")))
        if kept_main in urls:
            sub_url = kept_sub if kept_sub in urls else None
        else:
            sub_url = by_id.get(str(result.get("sub_stream_id")))
            if sub_url is None and len(urls) >= 2:
                sub_url = urls[-1]
        self._show_stream_choices(self._discovered, main_url, sub_url)

    # ------------------------------------------------------------------
    # Brand help and turning RTSP on
    # ------------------------------------------------------------------

    def _active_guide(self) -> camera_brands.BrandGuide | None:
        """The maker picked by hand, else the one identified."""
        picked = self._brand_combo.currentData()
        return camera_brands.guide(picked or self._detected_brand)

    def _set_detected_brand(self, brand_id: str | None) -> None:
        if brand_id != self._detected_brand:
            self._detected_brand = brand_id
            self._sync_brand_hint()

    def _sync_brand_hint(self, _index: int = 0) -> None:
        guide = self._active_guide()
        if guide is None:
            self._brand_hint.setText("")
            self._brand_hint.setVisible(False)
            return
        lines = []
        if not self._brand_combo.currentData():
            lines.append(f"Identified as {guide.label}.")
        if guide.summary:
            lines.append(f"{guide.summary}.")
        if guide.notice:
            lines.append(guide.notice)
        self._brand_hint.setText(" ".join(lines))
        # Cloud-only makers are said up front, as a warning.
        set_status_tone(self._brand_hint, "warning" if guide.tier == 3 else "muted")
        self._brand_hint.setVisible(True)

    def _clear_guidance(self) -> None:
        """A new check: no steps, offer or next steps from the last one."""
        self._setup_progress.clear()
        self._auto_enable_offer = None
        self._auto_enable_row.setVisible(False)
        self._next_steps.setText("")
        self._next_steps.setVisible(False)
        self._pick_fallback = None

    def _show_next_steps(self, outcome: str | None) -> None:
        tips = camera_brands.troubleshooting_for(self._active_guide(), outcome)
        self._next_steps.setText("\n".join(f"• {tip}" for tip in tips))
        self._next_steps.setVisible(bool(tips))

    def _offer_auto_enable(self, status: DetectStatus) -> None:
        """After no RTSP port answered: offer to turn a Reolink or EZVIZ
        camera's RTSP on (the operator confirms before anything changes)."""
        if status.outcome not in AUTO_ENABLE_OUTCOMES:
            return
        offer = status.auto_enable
        guide = self._active_guide()
        if offer is None and guide is not None and guide.auto_enable:
            # Picked by hand: the recorder checks it is that maker before
            # it sends the password.
            offer = AutoEnableOffer(brand=guide.brand_id, label=guide.label)
        if offer is None:
            return
        self._auto_enable_offer = offer
        self._auto_enable_btn.setText(self._auto_enable_text(offer))
        self._auto_enable_btn.setToolTip(
            "Signs in to the camera on this network and turns on only its local "
            "streaming switches, after you confirm"
        )
        self._auto_enable_btn.setEnabled(True)
        self._auto_enable_row.setVisible(True)

    @staticmethod
    def _auto_enable_text(offer: AutoEnableOffer) -> str:
        what = "RTSP/ONVIF" if offer.brand == "reolink" else "RTSP"
        return f"Enable {what} on this {offer.label} camera"

    @staticmethod
    def _auto_enable_question(offer: AutoEnableOffer, host: str) -> str:
        if offer.brand == "reolink":
            return (
                f"This will sign in to your Reolink camera at {host} and turn on its local "
                "RTSP and ONVIF ports. Other camera settings will not be changed."
            )
        return (
            f"This will sign in to your EZVIZ camera at {host} (port 8000) and turn on its "
            "local RTSP service. Other camera settings will not be changed."
        )

    def _on_auto_enable(self) -> None:
        if self._setup_worker is not None:
            # The button reads Stop while the camera is being set up.
            self._setup_worker.stop()
            self._auto_enable_btn.setEnabled(False)
            set_status_tone(self._discover_status, "muted")
            self._discover_status.setText("Stopping…")
            return
        offer = self._auto_enable_offer
        host = self._s_host.text().strip()
        if offer is None or not host or self._detect_worker is not None:
            return
        user, password = self._onvif_credentials()
        camera_id = self._saved_camera_id()
        if not user and not camera_id:
            guide = camera_brands.guide(offer.brand)
            set_status_tone(self._discover_status, "warning")
            self._discover_status.setText(
                "Enter the camera's username and password first"
                + (f" ({guide.summary})." if guide and guide.summary else ".")
            )
            self._user.setFocus()
            return
        if not confirm_action(
            self,
            f"Turn on {offer.label} streaming",
            self._auto_enable_question(offer, host),
            confirm_text="Turn On",
            informative_text=(
                "NeuroWatch sends the password at most twice, counted with the stream "
                "checks, so the camera does not lock the account."
            ),
        ):
            return
        logger.info("Camera RTSP setup started: host=%s, brand=%s", host, offer.brand)
        self._setup_progress.clear()
        self._next_steps.setVisible(False)
        set_status_tone(self._discover_status, "info")
        self._discover_status.setText(f"Turning on the {offer.label} camera's streaming…")
        worker = _SetupWorker(
            self._endpoint,
            host,
            offer.brand,
            user,
            password,
            self._allow_password_text.isChecked(),
            camera_id,
        )
        worker.progress.connect(self._on_setup_progress)
        worker.done.connect(self._on_setup_done)
        worker.finished.connect(worker.deleteLater)
        self._setup_worker = worker
        self._discover_btn.setEnabled(False)
        self._auto_enable_btn.setText("Stop")
        worker.start()

    def _on_setup_progress(self, result: object) -> None:
        if not isinstance(result, dict) or self._setup_worker is None:
            return
        status = SetupStatus.from_dict(result)
        self._setup_progress.set_steps(status.steps)
        if status.running and status.message and self._discover_status.text() != "Stopping…":
            set_status_tone(self._discover_status, "info")
            self._discover_status.setText(status.message)

    def _end_setup(self) -> None:
        self._setup_worker = None
        self._discover_btn.setEnabled(True)
        offer = self._auto_enable_offer
        self._auto_enable_btn.setEnabled(True)
        if offer is not None:
            self._auto_enable_btn.setText(self._auto_enable_text(offer))

    def _on_setup_done(self, result: object) -> None:
        self._end_setup()
        if isinstance(result, BackendOfflineError):
            set_status_tone(self._discover_status, "error")
            self._discover_status.setText("Backend offline — cannot reach cameras.")
            return
        if isinstance(result, Exception) or not isinstance(result, dict):
            message = result.message if isinstance(result, IpcError) else str(result)
            logger.warning("Camera RTSP setup refused: %s", message)
            set_status_tone(self._discover_status, "error")
            self._discover_status.setText(message)
            return
        status = SetupStatus.from_dict(result)
        logger.info("Camera RTSP setup finished: outcome=%s", status.outcome)
        self._setup_progress.set_steps(status.steps)
        tone, text = setup_outcome_text(status)
        set_status_tone(self._discover_status, tone)
        self._discover_status.setText(text)
        if status.turned_on:
            self._auto_enable_offer = None
            self._auto_enable_row.setVisible(False)
            if status.outcome != "enabled_not_ready":
                # RTSP is on: look for the streams again, with progress.
                self._on_discover()
            return
        if status.outcome != "cancelled":
            self._show_next_steps(status.outcome)

    def _stop_setup_worker(self) -> None:
        w = self._setup_worker
        if w is None:
            return
        for signal, slot in (
            (w.progress, self._on_setup_progress),
            (w.done, self._on_setup_done),
        ):
            try:
                signal.disconnect(slot)
            except Exception:
                pass
        w.stop()  # it cancels the setup; the backend also ends it when unpolled
        retire(w)  # still running: kept until it finishes, never destroyed running
        self._setup_worker = None

    def _restore_saved_choices(self) -> None:
        """A failed reload of an edited camera leaves its saved streams to choose from."""
        if self._is_edit and self._original_streams:
            kept_main, kept_sub = self._keep_choice
            choices = [
                StreamChoice(
                    stream_id=s.id,
                    name=s.name,
                    width=s.width,
                    height=s.height,
                    url=_split_credentials(s.url)[0],
                )
                for s in self._original_streams
                if s.url
            ]
            self._media_known = False
            self._show_stream_choices(choices, kept_main, kept_sub)

    def _stop_streams_worker(self) -> None:
        w = self._streams_worker
        if w is None:
            return
        try:
            w.done.disconnect(self._on_discover_done)
        except Exception:
            pass
        if w.isRunning():
            w.wait(2000)
        retire(w)  # still running: kept until it finishes, never destroyed running
        self._streams_worker = None

    def _stop_background_work(self) -> None:
        self._motion_timer.stop()
        if self._talk_page is not None:
            self._talk_page.shutdown()
        self._privacy.stop()
        for attribute, callback in (
            ("_policy_worker", self._on_policy_status),
            ("_record_action_worker", self._on_recording_action),
        ):
            worker = getattr(self, attribute)
            if worker is not None:
                try:
                    worker.done.disconnect(callback)
                except Exception:
                    pass
                retire(worker)
                setattr(self, attribute, None)
        self._plugins.stop()
        self._stop_streams_worker()
        self._stop_detect_worker()
        self._stop_setup_worker()
        batch = self._batch_worker
        if batch is not None:
            try:
                batch.row.disconnect(self._on_batch_row)
                batch.finished.disconnect(self._on_batch_done)
            except Exception:
                pass
            batch.requestInterruption()
            if batch.isRunning():
                batch.wait(3000)
            retire(batch)
            self._batch_worker = None
        fix = self._fix_worker
        if fix is not None:
            try:
                fix.progress.disconnect(self._on_fix_progress)
                fix.done.disconnect(self._on_fix_done)
            except Exception:
                pass
            fix.stop()  # the recorder is told to stop the change
            if fix.isRunning():
                fix.wait(3000)
            retire(fix)
            self._fix_worker = None
        plan = self._fix_plan_worker
        if plan is not None:
            try:
                plan.done.disconnect()
            except Exception:
                pass
            if plan.isRunning():
                plan.wait(2000)
            retire(plan)
            self._fix_plan_worker = None
        self._fixed_mac = None
        self._new_password_mac = None
        scan = self._scan_worker
        if scan is not None:
            try:
                scan.progress.disconnect(self._on_scan_progress)
                scan.done.disconnect(self._on_scan_done)
            except Exception:
                pass
            scan.stop()
            if scan.isRunning():
                scan.wait(3000)
            retire(scan)
            self._scan_worker = None
        interfaces = self._interfaces_worker
        if interfaces is not None:
            try:
                interfaces.done.disconnect(self._on_interfaces)
            except Exception:
                pass
            if interfaces.isRunning():
                interfaces.wait(2000)
            retire(interfaces)
            self._interfaces_worker = None
        motion = self._motion_worker
        if motion is not None:
            try:
                motion.done.disconnect(self._on_motion_status)
            except Exception:
                pass
            retire(motion)
            self._motion_worker = None
        listing = self._usb_list_worker
        if listing is not None:
            try:
                listing.done.disconnect(self._on_usb_list)
            except Exception:
                pass
            retire(listing)
            self._usb_list_worker = None
        usb = self._usb_worker
        if usb is not None:
            try:
                usb.done.disconnect(self._on_usb_devices)
            except Exception:
                pass
            retire(usb)
            self._usb_worker = None
        certificate = self._cert_worker
        if certificate is not None:
            try:
                certificate.done.disconnect()
            except Exception:
                pass
            retire(certificate)
            self._cert_worker = None

    # ------------------------------------------------------------------
    # Test connection
    # ------------------------------------------------------------------

    def _on_test(self) -> None:
        url, username, password_b64 = self._effective_url_and_creds()
        if not url:
            set_status_tone(self._status_label, "warning")
            self._status_label.setText(
                "Nothing to test yet: load the camera's streams, or enter its stream URL."
            )
            return
        self._stop_test_worker()
        set_status_tone(self._status_label, "info")
        self._status_label.setText("Testing…")
        self._preview.clear()
        self._preview.setText("No preview")
        self._test_btn.setEnabled(False)

        # Log the test start with the host only: the rest of an address can
        # carry a login or a token (``?password=…``).
        logger.info(
            "Camera test started: host=%s, username=%s",
            _url_host_port(url)[0] or "(local)",
            username or "(none)",
        )
        # An edited camera is named even with a new password typed: an
        # address sent back with a hidden value (``?token=REDACTED``) is
        # tested with the saved one, at the camera's own address only.
        worker = _TestWorker(
            url,
            username,
            password_b64,
            self._endpoint,
            self._camera_id if self._is_edit else None,
        )
        worker.result.connect(self._on_test_result)
        worker.finished.connect(worker.deleteLater)
        worker.start()
        self._test_worker = worker

    def _on_test_result(self, result: object) -> None:
        self._test_btn.setEnabled(True)
        self._test_worker = None

        if isinstance(result, BackendOfflineError):
            logger.warning("Camera test skipped: backend offline")
            set_status_tone(self._status_label, "warning")
            self._status_label.setText(
                "Backend offline — cannot test. Camera will be added anyway."
            )
        elif isinstance(result, IpcError):
            logger.warning("Camera test IPC error: %s", result.message)
            set_status_tone(self._status_label, "error")
            self._status_label.setText(f"Error: {result.message}")
        elif isinstance(result, Exception):
            logger.warning("Camera test failed: %s", result)
            set_status_tone(self._status_label, "error")
            self._status_label.setText(f"Error: {result}")
        elif isinstance(result, dict) and result.get("ok"):
            logger.info(
                "Camera test succeeded: %dx%d @ %s fps",
                result.get("width", 0),
                result.get("height", 0),
                result.get("fps", "?"),
            )
            set_status_tone(self._status_label, "success")
            self._status_label.setText(
                f"Connected — {result.get('width')}×{result.get('height')}"
                f" @ {result.get('fps', '?')} fps"
            )
            thumb = result.get("thumbnail_b64")
            if thumb:
                pixmap = QPixmap()
                if pixmap.loadFromData(base64.b64decode(thumb)):
                    self._preview.setPixmap(
                        pixmap.scaled(
                            320,
                            180,
                            Qt.AspectRatioMode.KeepAspectRatio,
                            Qt.TransformationMode.SmoothTransformation,
                        )
                    )
        else:
            error = (
                result.get("error", "Unknown error")
                if isinstance(result, dict)
                else "Unknown error"
            )
            logger.warning("Camera test returned failure: %s", error)
            set_status_tone(self._status_label, "error")
            self._status_label.setText(f"Failed: {error}")
        # A test of a saved rtsps:// camera may pin its certificate on first
        # use, or be refused for a changed one: show what the recorder holds now.
        if isinstance(result, dict) and self._is_edit and is_rtsps(self._main_url()):
            self._load_certificate_status()

    def _stop_test_worker(self, wait: bool = True) -> None:
        w = self._test_worker
        if w is None:
            return
        try:
            w.result.disconnect(self._on_test_result)
        except Exception:
            pass
        if wait and w.isRunning():
            w.wait(5500)
        retire(w)
        self._test_worker = None

    # ------------------------------------------------------------------
    # Accept / build config
    # ------------------------------------------------------------------

    def _on_accept(self) -> None:
        problem = policy_problem(
            {key: value for key, value in self._policy_editor.policy().items() if value is not None}
        )
        if problem:
            set_status_tone(self._rec_status_lbl, "warning")
            self._show_rec_status(problem)
            for index in range(self._tabs.count()):
                if self._tabs.tabText(index) == "Recording":
                    self._tabs.setCurrentIndex(index)
                    break
            return
        problem = self._privacy_problem()
        if problem:
            set_status_tone(self._privacy_status, "warning")
            self._privacy_status.setText(problem)
            self._privacy_status.setVisible(True)
            self._tabs.setCurrentWidget(self._privacy_scroll)
            return
        if self._search_tab is not None and self._tabs.currentWidget() is self._search_tab:
            self._run_batch(add=True)
            return
        # Shown on its own tab, a USB camera is what is added, even after the
        # Camera tab was tried with another address.
        chosen = self._chosen_usb() if self._on_usb_tab() else None
        if chosen is not None and (
            self._mode() != "urls" or self._a_url.text().strip() != chosen[1]
        ):
            name = self._usb_name.text()
            self._set_mode("urls")
            self._use_usb_camera(*chosen)
            self._name.setText(name)
        # What is checked is how the camera connects, whichever tab is showing.
        problem = self._connection_problem()
        if (
            problem is None
            and not self._is_edit
            and has_hidden_address(self.get_config().to_dict())
        ):
            problem = HIDDEN_VALUE_NOT_SAVED
        if problem is not None:
            self._show_camera_tab(self._mode())
            label = self._discover_status if self._mode() == "onvif" else self._status_label
            set_status_tone(label, "warning")
            label.setText(problem)
            (self._discover_btn if self._mode() == "onvif" else self._a_url).setFocus()
            return
        self.accept()

    def _connection_problem(self) -> str | None:
        """Why the camera cannot be saved as it is, or None."""
        if self._mode() == "onvif":
            if self._chosen_streams()[0] is None:
                return (
                    "Load the camera's streams first (enter its address, username and "
                    "password, then Load Streams), or choose Enter stream URLs."
                )
            return None
        if not self._a_url.text().strip():
            return "Enter the camera's main stream URL."
        return None

    def _main_url(self) -> str:
        """The main stream's URL without credentials, for the chosen method."""
        if self._mode() == "onvif":
            main, _ = self._chosen_streams()
            return main.url or "" if main else ""
        return _split_credentials(self._a_url.text().strip())[0]

    def _onvif_endpoint(self, main_url: str) -> dict | None:
        """Where the camera answers ONVIF, for its events: the address and port
        typed for Load Streams, else what was saved (unless the camera moved).
        Carries the "allow the password unencrypted" choice when it is on, or
        was (so an edit can switch it off: the backend keeps a setting a
        request leaves out)."""
        endpoint = self._located_onvif_endpoint(main_url)
        allow = self._allow_password_text.isChecked()
        if endpoint is None and allow and not self._onvif_refused_here():
            host = _url_host_port(main_url)[0]
            if host:
                endpoint = {"device_url": f"http://{host}/onvif/device_service"}
        if endpoint is None:
            return None
        endpoint = dict(endpoint)
        was_set = isinstance(self._onvif, dict) and "allow_password_text" in self._onvif
        if allow or was_set:
            endpoint["allow_password_text"] = allow
        return endpoint

    def _onvif_refused_here(self) -> bool:
        """The last stream check of the typed address says ONVIF refused the
        password: snapshots, events and PTZ would send it again and again."""
        detected = self._detected
        return (
            self._mode() == "onvif"
            and detected is not None
            and detected[0] == self._s_host.text().strip()
            and detected[2]
        )

    def _located_onvif_endpoint(self, main_url: str) -> dict | None:
        host, port = self._s_host.text().strip(), self._s_port.value()
        saved = self._onvif
        saved_url = saved.get("device_url") if isinstance(saved, dict) else None
        saved_host, saved_port = (
            _url_host_port(saved_url) if isinstance(saved_url, str) else ("", None)
        )
        detected = self._detected if self._detected and self._detected[0] == host else None
        if self._mode() == "onvif" and host and detected is not None:
            # The stream check knows where ONVIF accepted the password, if it
            # did: the typed port may have been an RTSP port. One that
            # refused it is never set up (a camera saved with it is kept).
            device_url = detected[1]
            if device_url and _url_host_port(device_url)[0] == host:
                if saved is not None and saved_url == device_url:
                    return saved
                return {"device_url": device_url}
            if saved is not None and saved_host == host:
                return saved
            return None
        if self._mode() == "onvif" and host:
            if saved is not None and saved_host == host and (saved_port or 80) == port:
                return saved
            authority = host if port == 80 else f"{host}:{port}"
            return {"device_url": f"http://{authority}/onvif/device_service"}
        if saved is not None and saved_host == _url_host_port(main_url)[0]:
            return saved
        return None

    def _effective_url_and_creds(self) -> tuple[str, str, str]:
        """(url, username, password_b64) to test; the backend adds the credentials."""
        url = self._main_url()
        if not url:
            return "", "", ""
        user, password = self._credentials()
        typed_user, typed_password = _split_credentials(self._a_url.text().strip())[1:]
        if self._mode() == "urls" and not user and typed_user:
            user, password = typed_user, typed_password
        return url, user, _password_b64(password)

    def get_config(self) -> CameraConfig:
        """The camera as configured: streams from the chosen method (ONVIF or
        URLs), whichever tab is showing. URLs are kept without credentials:
        the backend adds the username and password when it connects."""
        cam = CameraConfig()
        if self._camera_id:
            cam.id = self._camera_id
        user, password = self._credentials()

        if self._mode() == "onvif":
            main, sub = self._chosen_streams()
            cam.url = main.url or "" if main else ""
            cam.sub_url = sub.url or "" if sub and sub is not main else ""
            cam.streams = discovered_streams(self._discovered)
            # Remembered so later searches show this camera as already added.
            epr = self._candidate.endpoint_reference if self._candidate else None
            if epr and main:
                cam.discovery = DiscoveryIdentity(endpoint_reference=epr, source=main.source)
            else:
                cam.discovery = self._original_discovery
            cam.name = self._name.text().strip() or self._s_host.text().strip() or "Camera"
            cam.protocol = "auto"
        else:
            url, url_user, url_password = _split_credentials(self._a_url.text().strip())
            if not user and url_user:
                # Credentials typed into the URL: kept as fields instead.
                user, password = url_user, url_password
            sub_url = _split_credentials(self._a_sub_url.text().strip())[0]
            extra = [
                _split_credentials(line.strip())[0]
                for line in self._a_more_streams.toPlainText().splitlines()
                if line.strip()
            ]
            cam.streams = _manual_streams(url, sub_url, extra, self._original_streams)
            cam.url = url
            cam.sub_url = sub_url
            # A network camera switched to a USB camera is no longer the one a
            # network search finds.
            usb_chosen = self._usb_address is not None and url == self._usb_address
            cam.discovery = self._original_discovery if self._is_edit and not usb_chosen else None
            cam.name = self._name.text().strip() or url.split("/")[-1] or "Camera"
            cam.protocol = self._a_protocol.currentText().lower()
        cam.transport = "udp" if self._a_udp.isChecked() else "tcp"
        cam.username = user
        # Only a newly typed password is sent; left out, the recorder keeps
        # the saved one (and clears it with the username).
        cam.password_b64 = _password_b64(password) if user else ""
        cam.notes = self._notes.text().strip()
        cam.auto_follow_ip = self._auto_follow.isChecked()
        # A camera added from a search keeps the serial number and MAC address
        # it answered with, so it can be found again if its address changes.
        if not self._is_edit and self._mode() == "onvif" and self._candidate is not None:
            cam.hardware = hardware_identity(
                {
                    "serial": self._candidate.serial,
                    "mac": self._candidate.mac,
                    "manufacturer": self._candidate.manufacturer,
                    "model": self._candidate.model,
                }
            )
        cam.onvif = self._onvif_endpoint(cam.url)
        # rtsps:// only. The pin is the recorder's own (first use, reset,
        # accept) and never sent from here.
        cam.tls = {"skip_check": self._skip_check.isChecked() and is_rtsps(cam.url)}
        cam.watermark = watermark.camera_mode(self._watermark_combo.currentData())
        # Main and Sub from the boxes; any other stream already listed stays.
        cam.always_decode = [
            *(item for item in self._always_decode if item not in ("main", "sub")),
            *(["main"] if self._always_main.isChecked() else []),
            *(["sub"] if self._always_sub.isChecked() else []),
        ]

        # Recording settings (from dedicated tab — applies regardless of which stream tab is active)
        local_quota = self._local_quota.value()
        cam.recording = CameraRecordingConfig(
            **self._policy_editor.policy(),
            schedule=self._rec_schedule.text().strip() or None,
            local=LocalRecordingDest(
                enabled=(
                    self._saved_local_enabled
                    if self._records_all
                    else self._local_enabled.isChecked()
                ),
                storage_path=self._local_storage.text().strip() or None,
                quota_gb=local_quota if local_quota > 0 else None,
            ),
        )

        # Privacy masks: only sent when changed here, so an edit never
        # undoes masks it did not touch.
        cam.privacy_masks = self._privacy.masks()
        cam.privacy_masks_edited = self._privacy.edited()

        # Motion: only send it when it changes, so the backend keeps the rest.
        if self._camera_events.isChecked() != uses_camera_events(self._motion):
            cam.motion = with_camera_events(self._motion, self._camera_events.isChecked())
        else:
            cam.motion = dict(self._motion)

        logger.info(
            "Camera config built: name='%s', protocol=%s, has_sub=%s, streams=%d, local_rec=%s",
            cam.name,
            cam.protocol,
            bool(cam.sub_url),
            len(cam.stream_options()),
            cam.recording.local.enabled,
        )
        return cam

    # ------------------------------------------------------------------

    def reject(self) -> None:
        self._stop_test_worker(wait=True)
        self._stop_background_work()
        super().reject()

    def done(self, result: int) -> None:
        self._stop_test_worker(wait=True)
        self._stop_background_work()
        super().done(result)
