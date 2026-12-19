"""MQTT and Home Assistant settings (``mqtt.get|set|status|test``).

No Qt: the Settings tab uses it, and tests read it directly.
"""

from __future__ import annotations

import string
from dataclasses import asdict, dataclass
from typing import Any

#: Stands for the stored password in ``mqtt.get``; sent back, it keeps it.
KEPT_SECRET = "••••••••"
DEFAULT_PORT = 1883
DEFAULT_TLS_PORT = 8883
DEFAULT_PREFIX = "neurowatch"
DEFAULT_DISCOVERY_PREFIX = "homeassistant"
_SEPARATORS = ": -"


@dataclass
class MqttSettings:
    enabled: bool = False
    host: str = ""
    port: int = DEFAULT_PORT
    tls: bool = False
    #: With TLS: a PEM file holding the broker's certificate authority.
    ca_file: str = ""
    #: With TLS: the SHA-256 fingerprint of the broker's own certificate.
    fingerprint: str = ""
    username: str = ""
    password: str = ""
    topic_prefix: str = DEFAULT_PREFIX
    discovery: bool = True
    discovery_prefix: str = DEFAULT_DISCOVERY_PREFIX

    @classmethod
    def from_json(cls, raw: object) -> MqttSettings:
        data = raw if isinstance(raw, dict) else {}
        defaults = cls()

        def text(name: str) -> str:
            value = data.get(name)
            return value if isinstance(value, str) else str(getattr(defaults, name))

        port = data.get("port")
        return cls(
            enabled=bool(data.get("enabled", False)),
            host=text("host"),
            port=port if isinstance(port, int) and 0 < port < 65536 else DEFAULT_PORT,
            tls=bool(data.get("tls", False)),
            ca_file=text("ca_file"),
            fingerprint=text("fingerprint"),
            username=text("username"),
            password=text("password"),
            topic_prefix=text("topic_prefix") or DEFAULT_PREFIX,
            discovery=bool(data.get("discovery", True)),
            discovery_prefix=text("discovery_prefix") or DEFAULT_DISCOVERY_PREFIX,
        )

    def to_json(self) -> dict[str, Any]:
        return asdict(self)

    def problem(self) -> str | None:
        """What is wrong before sending, in words; ``None`` when it can be saved."""
        if self.enabled and not self.host.strip():
            return "Enter the broker's address."
        host = self.host.strip()
        if "://" in host or (":" in host and not host.startswith("[")):
            return "Enter the broker's address without mqtt:// or a port; the port has its own box."
        if self.ca_file.strip() and self.fingerprint.strip():
            return "Use either a CA certificate file or a certificate fingerprint, not both."
        if self.fingerprint.strip() and not fingerprint_valid(self.fingerprint):
            return (
                "The certificate fingerprint is a SHA-256: 64 hexadecimal digits, colons optional."
            )
        for name, prefix in (
            ("Topic prefix", self.topic_prefix),
            ("Discovery prefix", self.discovery_prefix),
        ):
            if (
                not prefix
                or any(c in prefix for c in "+# ")
                or prefix.startswith("/")
                or prefix.endswith("/")
            ):
                return f"{name}: use letters, digits, _, - and inner /."
        return None

    def password_reentry(self, saved: MqttSettings) -> str | None:
        """Why the saved password must be typed again before sending these
        settings, in words; ``None`` when it may be kept.

        The recorder keeps a saved password only for the address it was
        entered for, and does not reuse it when the connection's trust
        settings change: TLS turned off, or the CA certificate file or the
        certificate fingerprint set, changed or cleared.
        """
        if self.password != KEPT_SECRET or not saved.password:
            return None
        if self.host.strip().lower() != saved.host.strip().lower():
            return "Enter the broker's password again for the new address."
        if saved.tls and not self.tls:
            return "Enter the broker's password again to use it without an encrypted connection."
        if self.ca_file.strip() != saved.ca_file.strip() or _fingerprint_digits(
            self.fingerprint
        ) != _fingerprint_digits(saved.fingerprint):
            return "Enter the broker's password again for the new certificate settings."
        return None

    def warning(self) -> str | None:
        """A note on settings that work but deserve a second look."""
        if self.tls:
            return None
        if self.username or self.password:
            return (
                "The user name and password are sent without encryption. Turn on "
                "Encrypted connection (TLS) if your broker offers it."
            )
        if self.port == DEFAULT_TLS_PORT:
            return (
                f"Port {DEFAULT_TLS_PORT} is the usual port for an encrypted connection: "
                "turn on Encrypted connection (TLS) if your broker expects it."
            )
        return None


@dataclass(frozen=True)
class MqttTestResult:
    """What ``mqtt.test`` answered."""

    ok: bool = False
    error: str = ""
    #: The SHA-256 of a broker certificate that was refused; ``None`` for any
    #: other failure, and from a recorder that does not say.
    certificate: str | None = None

    @classmethod
    def from_json(cls, raw: object) -> MqttTestResult:
        data = raw if isinstance(raw, dict) else {}
        error, certificate = data.get("error"), data.get("certificate_fingerprint")
        known = isinstance(certificate, str) and fingerprint_valid(certificate)
        return cls(
            ok=data.get("ok") is True,
            error=error if isinstance(error, str) and error else "unknown problem",
            certificate=certificate if known else None,
        )


def fingerprint_valid(text: str) -> bool:
    """Whether ``text`` is a SHA-256 written in a usual way (any case, colons optional)."""
    digits = _fingerprint_digits(text)
    return len(digits) == 64 and all(c in string.hexdigits for c in digits)


def _fingerprint_digits(text: str) -> str:
    """A fingerprint's digits alone, upper case: one form for comparing."""
    return "".join(c for c in text.strip() if c not in _SEPARATORS).upper()


@dataclass(frozen=True)
class MqttStatus:
    state: str = "off"
    detail: str | None = None
    broker: str | None = None
    #: The saved settings have a user name or password and TLS is off
    #: (whether MQTT is on or not); false from a recorder that does not say.
    credentials_without_tls: bool = False

    @classmethod
    def from_json(cls, raw: object) -> MqttStatus:
        data = raw if isinstance(raw, dict) else {}
        state = data.get("state")
        detail = data.get("detail")
        broker = data.get("broker")
        return cls(
            state=state if isinstance(state, str) else "off",
            detail=detail if isinstance(detail, str) else None,
            broker=broker if isinstance(broker, str) else None,
            credentials_without_tls=data.get("credentials_without_tls") is True,
        )

    @property
    def text(self) -> str:
        where = f" to {self.broker}" if self.broker else ""
        if self.state == "connected":
            connection = f"Connected{where}."
        elif self.state == "connecting":
            connection = f"Connecting{where}…"
        elif self.state == "error":
            connection = f"Not connected{where}: {self.detail or 'unknown problem'}."
        else:
            connection = "Off. Turn it on and enter your broker to send events."
        note = self.login_note
        return f"{connection} {note}" if note else connection

    @property
    def login_note(self) -> str:
        """The saved login goes to the broker unencrypted; empty when it does not."""
        if not self.credentials_without_tls:
            return ""
        verb = "would be" if self.state == "off" else "are"
        return f"The user name and password {verb} sent to the broker without encryption."

    @property
    def tone(self) -> str:
        return {"connected": "success", "connecting": "info", "error": "error"}.get(
            self.state, "muted"
        )


def topics_help(prefix: str) -> str:
    """The topics, for people writing their own automations."""
    base = prefix or DEFAULT_PREFIX
    return (
        f"{base}/<camera>/motion, …/online and …/plugin_<plugin> (one per plugin that raises "
        "events, with its label in …/attributes): ON or OFF. "
        f"{base}/<camera>/picture: the latest event picture. {base}/problem: the recorder needs "
        f"attention. {base}/events: every event as JSON. {base}/status: online or offline."
    )
