"""Linux desktop notifications with a click action for each alert.

The tray runs this object on a separate Qt thread. The typed D-Bus method
call can wait for the notification service, while the tray stays responsive.
"""

from __future__ import annotations

import html
import logging

from PySide6.QtCore import Q_ARG, Q_RETURN_ARG, SLOT, QMetaObject, QObject, Qt, Signal, Slot
from PySide6.QtDBus import QDBusConnection, QDBusInterface, QDBusMessage

logger = logging.getLogger(__name__)

SERVICE = "org.freedesktop.Notifications"
PATH = "/org/freedesktop/Notifications"
MAX_TRACKED = 128
CALL_TIMEOUT_MS = 2000


class LinuxNotifications(QObject):
    opened = Signal(object)  # the alert associated with the clicked notification
    sending = Signal()
    unavailable = Signal(object, bool)  # alert, whether Qt clicks can be used

    def __init__(self) -> None:
        super().__init__()
        self._bus: QDBusConnection | None = None
        self._owner = ""
        self._evicted = False
        # A restarted notification service can reuse IDs. Scope them to the
        # unique D-Bus sender, as well as the ID returned by Notify.
        self._alerts: dict[tuple[str, int], dict | None] = {}

    def _connect(self) -> QDBusConnection | None:
        if self._bus is not None and self._bus.isConnected():
            return self._bus
        bus = QDBusConnection.sessionBus()
        if not bus.isConnected():
            self._set_owner("")
            return None
        action = SLOT("_action_invoked(uint,QString,QDBusMessage)")
        closed = SLOT("_notification_closed(uint,uint,QDBusMessage)")
        # Listen before sending any notification. The signal includes its
        # sender so IDs from a different notification service cannot collide.
        if not bus.connect(SERVICE, PATH, SERVICE, "ActionInvoked", self, action):  # type: ignore[call-overload]
            return None
        if not bus.connect(SERVICE, PATH, SERVICE, "NotificationClosed", self, closed):  # type: ignore[call-overload]
            bus.disconnect(SERVICE, PATH, SERVICE, "ActionInvoked", self, action)  # type: ignore[call-overload]
            return None
        self._bus = bus
        self._alerts.clear()
        self._owner = ""
        self._evicted = False
        return bus

    @Slot(object)
    def show_alert(self, alert: dict) -> None:
        try:
            if self._notify(alert):
                return
        except (RuntimeError, TypeError, ValueError):
            logger.debug("Desktop notification dispatch failed", exc_info=True)
        # Qt's Linux tray backend also reacts to broadcast ActionInvoked
        # signals. While native notifications may still be visible, its
        # argument-free signal could refer to a native or Qt notification.
        # Keep displaying fallbacks, but avoid opening an unrelated clip.
        self.unavailable.emit(alert, not self._alerts and not self._evicted)

    def _notify(self, alert: dict) -> bool:
        bus = self._connect()
        if bus is None:
            return False
        call = QDBusMessage.createMethodCall(
            "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "GetNameOwner"
        )
        call.setArguments([SERVICE])
        reply = bus.call(call, timeout=CALL_TIMEOUT_MS)
        if reply.type() != QDBusMessage.MessageType.ReplyMessage or reply.signature() != "s":
            if reply.errorName() == "org.freedesktop.DBus.Error.NameHasNoOwner":
                self._set_owner("")
            return False
        owner = reply.arguments()[0]
        self._set_owner(owner)
        call = QDBusMessage.createMethodCall(owner, PATH, SERVICE, "GetCapabilities")
        reply = bus.call(call, timeout=CALL_TIMEOUT_MS)
        if reply.type() != QDBusMessage.MessageType.ReplyMessage or reply.signature() != "as":
            return False
        capabilities = reply.arguments()[0]
        if "actions" not in capabilities:
            return False

        # Address the server that advertised actions, even if it loses its
        # well-known name before Notify. Q_ARG supplies the exact D-Bus types:
        # passing a Python 0 to QDBusMessage would send int32 instead of uint32.
        interface = QDBusInterface(owner, PATH, SERVICE, bus)
        if not interface.isValid():
            return False
        interface.setTimeout(CALL_TIMEOUT_MS)
        body = str(alert.get("message") or "")
        if "body-markup" in capabilities:
            body = html.escape(body, quote=False)
        # The Qt tray may see a broadcast action as soon as the server shows
        # this notification. Disarm its old click handler before sending.
        self.sending.emit()
        notification_id = QMetaObject.invokeMethod(  # type: ignore[call-overload]
            interface,
            "Notify",
            Qt.ConnectionType.DirectConnection,
            Q_RETURN_ARG("uint"),
            Q_ARG("QString", "NeuroWatch"),
            Q_ARG("uint", 0),  # each alert is a new notification
            Q_ARG("QString", "dialog-warning" if alert.get("warning") else "dialog-information"),
            Q_ARG("QString", str(alert.get("title") or "NeuroWatch alert")),
            Q_ARG("QString", body),
            Q_ARG("QStringList", ["default", "Open"]),
            Q_ARG("QVariantMap", {}),
            Q_ARG("int", 10_000),
        )
        if interface.lastError().isValid() or not isinstance(notification_id, int):
            return False
        if not 0 < notification_id <= 0xFFFFFFFF:
            return False
        key = (owner, notification_id)
        self._alerts.pop(key, None)
        self._alerts[key] = alert
        while len(self._alerts) > MAX_TRACKED:
            del self._alerts[next(iter(self._alerts))]
            self._evicted = True  # an evicted notification may still be visible
        return True

    def _set_owner(self, owner: str) -> None:
        if owner != self._owner:
            self._owner = owner
            self._evicted = False
            self._alerts.clear()

    @Slot("uint", str, QDBusMessage)
    def _action_invoked(self, notification_id: int, action: str, message: QDBusMessage) -> None:
        if action == "default":
            key = (message.service(), notification_id)
            alert = self._alerts.get(key)
            if alert is not None:
                # Consume the clip association. Keep the ID until the daemon
                # closes it, since it may still be visible and emit actions.
                self._alerts[key] = None
                self.opened.emit(alert)

    @Slot("uint", "uint", QDBusMessage)
    def _notification_closed(
        self, notification_id: int, reason: int, message: QDBusMessage
    ) -> None:
        self._alerts.pop((message.service(), notification_id), None)
