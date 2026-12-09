"""Ask the desktop to start NeuroWatch at sign-in from inside a Flatpak sandbox.

A Flatpak app cannot add an XDG autostart entry itself: its
``~/.config/autostart`` is a folder inside the sandbox that the desktop
session never reads. The XDG Background portal
(``org.freedesktop.portal.Background.RequestBackground``) adds or removes the
entry on the host instead, with the command wrapped in ``flatpak run``. The
desktop may ask the user first, so the answer comes later, as the
``Response`` signal of a request object; this waits for it (off the GUI
thread) up to a time limit.
"""

from __future__ import annotations

import secrets
from collections.abc import Sequence

PORTAL_SERVICE = "org.freedesktop.portal.Desktop"
PORTAL_PATH = "/org/freedesktop/portal/desktop"
BACKGROUND_INTERFACE = "org.freedesktop.portal.Background"
REQUEST_INTERFACE = "org.freedesktop.portal.Request"
#: The desktop may show a question first: give the user time to answer it.
ANSWER_TIMEOUT_S = 120.0
#: The call itself returns at once with the request object to wait on.
CALL_TIMEOUT_MS = 25_000
REASON = "Start NeuroWatch when you sign in, so cameras record in the background."


class BackgroundPortalError(RuntimeError):
    """The desktop did not register (or unregister) NeuroWatch to start at
    sign-in; the message says why, in plain words."""


def request_path(unique_name: str, token: str) -> str:
    """The request object a portal call with ``handle_token`` uses
    (``/org/freedesktop/portal/desktop/request/SENDER/TOKEN``)."""
    sender = unique_name.lstrip(":").replace(".", "_")
    return f"{PORTAL_PATH}/request/{sender}/{token}"


def response_problem(code: int, results: dict, autostart: bool) -> str | None:
    """Why a ``Response`` means the request did not do what was asked, or None."""
    if code == 1:
        return "it was refused"
    if code != 0:
        return "the desktop could not complete the request"
    if autostart and not bool(results.get("autostart", False)):
        return "the desktop did not allow it"
    return None


def request_background(
    *,
    autostart: bool,
    commandline: Sequence[str] = (),
    reason: str = REASON,
    timeout: float = ANSWER_TIMEOUT_S,
) -> None:
    """Ask the portal to start ``commandline`` at sign-in (``autostart``) or
    to stop doing so. Returns once the desktop agreed; raises
    ``BackgroundPortalError`` when the portal is missing, fails, refuses or
    does not answer in ``timeout`` seconds."""
    from PySide6.QtCore import SLOT, QCoreApplication, QEventLoop, QObject, QTimer, Slot
    from PySide6.QtDBus import QDBusConnection, QDBusMessage

    if QCoreApplication.instance() is None:
        QCoreApplication([])  # the command line has no Qt application of its own
    bus = QDBusConnection.sessionBus()
    if not bus.isConnected():
        raise BackgroundPortalError("there is no desktop session bus")

    class _Answer(QObject):
        def __init__(self, loop: QEventLoop) -> None:
            super().__init__()
            self.loop = loop
            self.reply: tuple[int, dict] | None = None

        @Slot("uint", "QVariantMap")
        def response(self, code: int, results: dict) -> None:
            self.reply = (int(code), dict(results))
            self.loop.quit()

    loop = QEventLoop()
    answer = _Answer(loop)
    token = "neurowatch_" + secrets.token_hex(8)
    # PySide6 takes the slot's signature as a string (its type hints say bytes).
    slot = SLOT("response(uint,QVariantMap)")

    def listen(path: str) -> None:
        bus.connect(PORTAL_SERVICE, path, REQUEST_INTERFACE, "Response", answer, slot)  # type: ignore[call-overload]

    def ignore(path: str) -> None:
        bus.disconnect(PORTAL_SERVICE, path, REQUEST_INTERFACE, "Response", answer, slot)  # type: ignore[call-overload]

    # Listen before asking, so an answer that comes at once is not missed.
    expected = request_path(bus.baseService(), token)
    listen(expected)
    options: dict[str, object] = {
        "handle_token": token,
        "reason": reason,
        "autostart": autostart,
        "dbus-activatable": False,
    }
    if autostart:
        options["commandline"] = [str(arg) for arg in commandline]
    call = QDBusMessage.createMethodCall(
        PORTAL_SERVICE, PORTAL_PATH, BACKGROUND_INTERFACE, "RequestBackground"
    )
    call.setArguments(["", options])
    paths = [expected]
    try:
        reply = bus.call(call, timeout=CALL_TIMEOUT_MS)
        if reply.type() == QDBusMessage.MessageType.ErrorMessage:
            raise BackgroundPortalError(
                f"the desktop's background portal is not available ({reply.errorMessage()})"
            )
        handle = reply.arguments()[0] if reply.arguments() else expected
        handle = str(getattr(handle, "path", lambda: handle)())
        if handle != expected:  # an older portal ignores handle_token
            listen(handle)
            paths.append(handle)
        if answer.reply is None:
            timer = QTimer(answer)
            timer.setSingleShot(True)
            timer.timeout.connect(loop.quit)
            timer.start(int(timeout * 1000))
            loop.exec(QEventLoop.ProcessEventsFlag.AllEvents)  # an event loop, not a dialog
            timer.stop()
    finally:
        for path in paths:
            ignore(path)
    if answer.reply is None:
        raise BackgroundPortalError("the desktop did not answer")
    problem = response_problem(*answer.reply, autostart)
    if problem:
        raise BackgroundPortalError(problem)
