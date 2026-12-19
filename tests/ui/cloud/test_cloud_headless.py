"""NeuroWatch Cloud in the headless commands: status line, linking, unlinking."""

from __future__ import annotations

import io
from typing import Any

import pytest

from neurowatch import headless
from neurowatch.cloud import headless as cloud
from neurowatch.cloud.headless import link
from neurowatch.headless import Snapshot, describe_changes

LINKED = {
    "phase": "linked",
    "cloud_configured": True,
    "cloud_reachable": True,
    "cloud_endpoint": "https://cloud.example.test",
    "last_check_in": "now",
}


def _snap(statuses: dict[str, str], status: dict | None = None, recording=None) -> Snapshot:
    return Snapshot(
        statuses=statuses,
        names={"a": "Front Door", "b": "Lobby"},
        recording=recording or {},
        extras=(cloud.cloud_line(status),),
    )


def test_first_poll_prints_the_cloud_line():
    lines = describe_changes(None, _snap({"a": "streaming", "b": "connecting"}, LINKED))

    assert lines == [
        "Cameras: 1 streaming · 1 connecting (of 2)",
        "Cloud: connected",
    ]


def test_recording_and_cloud_changes_are_reported():
    before = _snap({"a": "streaming"}, {"phase": "unlinked", "cloud_configured": True})
    after = _snap({"a": "streaming"}, LINKED, recording={"a": "recording"})

    assert describe_changes(before, after) == [
        "Recording: 1 cameras",
        "Cloud: connected",
    ]


@pytest.mark.parametrize(
    ("status", "text"),
    [
        (None, "status unavailable"),
        ({"phase": "unlinked", "cloud_configured": False}, "not configured for this backend"),
        ({"phase": "unlinked", "cloud_configured": True}, "not linked"),
        ({**LINKED, "cloud_reachable": False}, "Cloud: linked, but cannot"),
        ({**LINKED, "media_publish": {"sessions": {"s": "publishing"}}}, "sending 1 stream"),
        (
            {"phase": "awaiting_local_confirmation", "cloud_configured": True},
            "run the link command again",
        ),
    ],
)
def test_cloud_line_wording(status, text):
    assert text in cloud.cloud_line(status)


class FakeBackend:
    """Answers RPCs from a dict; a callable value is called with the params."""

    def __init__(self, answers: dict[str, Any]) -> None:
        self.answers = answers
        self.calls: list[str] = []

    def __call__(self, method: str, params: dict[str, Any], timeout: float) -> Any:
        self.calls.append(method)
        answer = self.answers[method]
        if isinstance(answer, Exception):
            raise answer
        return answer(params) if callable(answer) else answer


CODE = "11111111-1111-4111-8111-111111111111.22222222-2222-4222-8222-222222222222.proof-token-1234"


def test_link_links_in_one_step():
    backend = FakeBackend(
        {
            "cloud.status": {"phase": "unlinked", "cloud_configured": True},
            "cloud.begin": lambda params: LINKED,
        }
    )
    said: list[str] = []

    assert link(backend, CODE, "Lab 64", said.append) == 0
    assert backend.calls == ["cloud.status", "cloud.begin"]
    assert said[-1] == "Cloud: connected"


def test_link_finishes_a_link_that_stopped_after_the_claim():
    backend = FakeBackend(
        {
            "cloud.status": {"phase": "awaiting_local_confirmation", "cloud_configured": True},
            "cloud.confirm": LINKED,
        }
    )
    said: list[str] = []

    assert link(backend, CODE, "Lab", said.append) == 0
    assert backend.calls == ["cloud.status", "cloud.confirm"]
    assert said[-1] == "Cloud: connected"


def test_link_rejects_bad_input_before_any_rpc():
    backend = FakeBackend({})
    said: list[str] = []

    assert link(backend, "CODE", "Lab", said.append) == 2
    assert backend.calls == []
    assert "not an enrollment code" in said[0]
    assert "starting 'CODE'" in said[0]
    # Where to get a code, in the project README's words for the portal.
    assert "one-time enrollment code on the Recorders page of NeuroWatch Cloud" in said[0]
    assert "Nodes" not in said[0]
    assert "Create enrollment" not in said[0]

    # A real-looking code with a bad ID never has its secret token echoed.
    said.clear()
    assert link(backend, "tenant.enrollment.secret-proof-9999", "Lab", said.append) == 2
    assert "secret-proof-9999" not in said[0]


@pytest.mark.parametrize(
    ("status", "code", "text"),
    [
        ({"phase": "unlinked", "cloud_configured": False}, 1, "NW_CLOUD_ENDPOINT"),
        (LINKED, 0, "already linked"),
    ],
)
def test_link_explains_when_it_cannot_or_need_not_link(status, code, text):
    backend = FakeBackend({"cloud.status": status})
    said: list[str] = []

    assert link(backend, CODE, "Lab", said.append) == code
    assert backend.calls == ["cloud.status"]
    assert text in said[-1]


@pytest.mark.parametrize(
    ("error", "text"),
    [
        (RuntimeError("HTTP 404"), "The web portal did not accept"),
        (RuntimeError("invalid params: this build is not linked to a cloud"), "not available"),
    ],
)
def test_link_failure_is_reported(error, text):
    backend = FakeBackend(
        {
            "cloud.status": {"phase": "unlinked", "cloud_configured": True},
            "cloud.begin": error,
        }
    )
    said: list[str] = []

    assert link(backend, CODE, "Lab", said.append) == 1
    assert said[-1].startswith("Cloud link failed: ") and text in said[-1]


def _monitor_backend(statuses_seq: list[Any]) -> FakeBackend:
    sequence = iter(statuses_seq)

    def statuses(_params):
        value = next(sequence)
        if isinstance(value, Exception):
            raise value
        return value

    return FakeBackend(
        {
            "camera.status_all": statuses,
            "camera.list": [{"id": "a", "name": "Front Door"}],
            "recording.status_all": {},
            "cloud.status": {"phase": "unlinked", "cloud_configured": True},
            "system.status": {"site_name": "Lab", "video_acceleration": {"kind": "vaapi"}},
            "config.get": {"recording": {"storage_path": "/", "local_all_cameras": True}},
        }
    )


NOT_LINKED = "Cloud: not linked (link with: neurowatch cloud link CODE --name NAME)"


def test_the_status_and_the_monitor_show_the_cloud_line(monkeypatch):
    backend = _monitor_backend([{"a": "streaming"}, {"a": "streaming"}])
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: backend)
    out = io.StringIO()

    assert headless.main(["cloud", "status"], out=out) == 0
    assert out.getvalue().splitlines()[-1].endswith(NOT_LINKED)
    assert headless.poll(backend, {}).extras == (NOT_LINKED,)


def test_headless_link_failure_keeps_the_node_running(monkeypatch):
    backend = _monitor_backend([{"a": "streaming"}] + [ConnectionError("gone")] * 3)
    backend.answers["cloud.begin"] = RuntimeError("HTTP 404")
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: backend)
    out = io.StringIO()

    code = headless.main(["monitor", "--interval", "0", "--link", CODE, "--name", "Lab"], out=out)

    assert code == 1  # the monitor ran on until the backend stopped answering
    assert "cloud.begin" in backend.calls and "camera.status_all" in backend.calls
    assert "Cloud link failed" in out.getvalue()


def test_headless_link_with_a_malformed_code_stops_at_once(monkeypatch):
    backend = FakeBackend({})
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: backend)

    assert headless.main(["monitor", "--link", "CODE"], out=io.StringIO()) == 2
    assert backend.calls == []


def test_a_name_needs_a_link(monkeypatch):
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: FakeBackend({}))
    out = io.StringIO()

    assert headless.main(["monitor", "--name", "Lab"], out=out) == 2
    assert "--name needs --link" in out.getvalue()


def test_cloud_link_command(monkeypatch):
    backend = FakeBackend(
        {
            "cloud.status": {"phase": "unlinked", "cloud_configured": True},
            "cloud.begin": lambda params: LINKED,
        }
    )
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: backend)

    assert headless.main(["cloud", "link", CODE, "--name", "Lab"], out=io.StringIO()) == 0
    assert backend.calls == ["cloud.status", "cloud.begin"]


def test_cloud_link_help_names_the_recorders_page(capsys):
    with pytest.raises(SystemExit):
        headless._parser().parse_args(["cloud", "link", "--help"])
    text = " ".join(capsys.readouterr().out.split())  # argparse wraps the help

    assert "one-time enrollment code from the Recorders page of NeuroWatch Cloud" in text
    assert "Nodes" not in text
    assert "Create enrollment" not in text


def test_unlink_needs_confirmation(monkeypatch):
    backend = FakeBackend({"cloud.unlink": {"unlinked": True}})
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: backend)
    out = io.StringIO()

    assert headless.main(["cloud", "unlink"], out=out) == 2
    assert backend.calls == []
    assert headless.main(["cloud", "unlink", "--yes"], out=out) == 0
    assert backend.calls == ["cloud.unlink"]


@pytest.mark.parametrize(
    ("status", "text"),
    [
        (
            {
                **LINKED,
                "cloud_reachable": False,
                "cloud_problem": "endpoint_unusable",
                "cloud_endpoint": "http://127.0.0.1:8000",
            },
            "NW_CLOUD_DEV_ALLOW_LOOPBACK_HTTP=1",
        ),
        (
            {**LINKED, "cloud_reachable": False, "cloud_problem": "endpoint_unusable"},
            "not usable",
        ),
        (
            {**LINKED, "cloud_reachable": False, "cloud_problem": "link_refused"},
            "refused this node",
        ),
    ],
)
def test_unreachable_cloud_says_why_and_how_to_fix_it(status, text):
    assert text in cloud.cloud_line(status)


def test_cloud_is_a_launch_command():
    from neurowatch.app_launch import parse_launch_args

    launch = parse_launch_args(["neurowatch-ui", "cloud", "link", "CODE", "--name", "Lab"])
    assert launch.mode == "command"
    assert launch.rest == ("cloud", "link", "CODE", "--name", "Lab")


WARNING = "This computer's clock is 5 h 30 min ahead of NeuroWatch Cloud."


def test_the_cloud_line_carries_the_clock_warning():
    assert cloud.cloud_line({**LINKED, "clock_warning": WARNING}) == f"Cloud: connected. {WARNING}"


def test_a_failed_link_prints_the_clock_warning_the_attempt_revealed():
    backend = FakeBackend(
        {
            "cloud.status": {
                "phase": "unlinked",
                "cloud_configured": True,
                "clock_warning": WARNING,
            },
            "cloud.begin": RuntimeError(
                "invalid params: unsafe or invalid cloud configuration: the enrollment code "
                "has expired (codes last five minutes)"
            ),
        }
    )
    said: list[str] = []

    assert link(backend, CODE, "Lab", said.append) == 1
    assert said[-2].startswith("Cloud link failed: The enrollment code has expired")
    assert "time zone" in said[-2]
    assert said[-1] == f"Cloud link: {WARNING}"


# ── Approved browsers and phones ──────────────────────────────────────────

FINGERPRINT = "ABCDE-FGHJK-MNPQR-STVWX"
QR = "██▀▀██\n██▄▄██\n▀▀▀▀▀▀"
PAIR_CODE = {
    "code": "ABCD-EFGH-JKMN-PQRS",
    "qr_url": "https://neurowatch.app/pair#v=2&n=node&k=key&s=secret",
    "qr_svg": "<svg/>",
    "qr_terminal": QR + "\n",
    "role": "owner",
    "kind": "browser",
    "expires_in_secs": 600,
    "fingerprint": FINGERPRINT,
}


def _listed(*devices: dict, problem: str | None = None, pairing: dict | None = None) -> dict:
    return {
        "fingerprint": FINGERPRINT,
        "list": "LIST",
        "seq": len(devices),
        "problem": problem,
        "devices": list(devices),
        "pairing": pairing,
    }


def _device(device_id: str, **fields: Any) -> dict:
    return {
        "device_id": device_id,
        "kind": "browser",
        "role": "viewer",
        "user_id": "user-1",
        "label": "",
        "added_at": 1_766_150_000,
        "added_by": {"origin": "relay"},
        "expires_at": None,
        "expired": False,
        **fields,
    }


class ParamsBackend(FakeBackend):
    """Also remembers each call's params."""

    def __init__(self, answers: dict[str, Any]) -> None:
        super().__init__(answers)
        self.params: list[tuple[str, dict]] = []

    def __call__(self, method: str, params: dict[str, Any], timeout: float) -> Any:
        self.params.append((method, params))
        return super().__call__(method, params, timeout)


def _main(backend: FakeBackend, monkeypatch, *argv: str) -> tuple[int, list[str]]:
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: backend)
    out = io.StringIO()
    code = headless.main(list(argv), out=out)
    return code, out.getvalue().splitlines()


def test_cloud_status_adds_the_fingerprint_and_the_devices(monkeypatch):
    backend = _monitor_backend([{"a": "streaming"}])
    backend.answers["cloud.status"] = {
        **LINKED,
        "fingerprint": FINGERPRINT,
        "devices": {"count": 2, "owners": 1, "problem": None},
    }

    code, lines = _main(backend, monkeypatch, "cloud", "status")

    assert code == 0
    assert lines[-3].endswith("Cloud: connected")
    assert lines[-2].endswith(f"Recorder fingerprint: {FINGERPRINT}")
    assert lines[-1].endswith("Devices: 2 approved devices (1 owner)")


def test_cloud_status_says_how_to_pair_the_first_device(monkeypatch):
    backend = _monitor_backend([{"a": "streaming"}])
    backend.answers["cloud.status"] = {
        **LINKED,
        "fingerprint": FINGERPRINT,
        "devices": {"count": 0, "owners": 0, "problem": None},
    }

    _code, lines = _main(backend, monkeypatch, "cloud", "status")

    assert "neurowatch cloud pair" in lines[-1]


@pytest.mark.parametrize("problem", ["rolled_back", "damaged", "unavailable"])
def test_cloud_status_warns_when_the_list_needs_a_reset(monkeypatch, problem):
    backend = _monitor_backend([{"a": "streaming"}])
    backend.answers["cloud.status"] = {
        **LINKED,
        "fingerprint": FINGERPRINT,
        "devices": {"count": 1, "owners": 1, "problem": problem},
    }

    _code, lines = _main(backend, monkeypatch, "cloud", "status")

    warning = lines[-1]
    assert "Warning:" in warning and "paused" in warning
    assert "neurowatch cloud devices --reset --yes" in warning
    assert "needs a reset" in lines[-2]


def test_the_plain_status_command_is_unchanged(monkeypatch):
    backend = _monitor_backend([{"a": "streaming"}])
    backend.answers["cloud.status"] = {**LINKED, "fingerprint": FINGERPRINT}

    _code, lines = _main(backend, monkeypatch, "status")

    assert lines[-1].endswith("Cloud: connected")
    assert not any(FINGERPRINT in line for line in lines)


def test_device_status_lines_show_only_what_is_reported():
    assert cloud.device_status_lines(None) == []
    assert cloud.device_status_lines({"phase": "unlinked"}) == []
    unlinked = {"phase": "unlinked", "fingerprint": FINGERPRINT, "devices": {"count": 0}}
    assert cloud.device_status_lines(unlinked) == [f"Recorder fingerprint: {FINGERPRINT}"]


def test_pair_prints_the_qr_code_the_code_and_what_it_approves(monkeypatch):
    backend = ParamsBackend({"cloud.devices.pair_code": PAIR_CODE})

    code, lines = _main(backend, monkeypatch, "cloud", "pair")

    assert code == 0
    assert backend.params == [("cloud.devices.pair_code", {"kind": "browser"})], (
        "without --role the recorder chooses"
    )
    text = "\n".join(lines)
    assert QR in text, "the QR code is printed as is, line by line"
    qr_start = lines.index(QR.splitlines()[0])
    assert lines[qr_start : qr_start + 3] == QR.splitlines(), "no time stamps inside the QR code"
    assert any(line.endswith("Pairing code: ABCD-EFGH-JKMN-PQRS") for line in lines)
    assert any(line.endswith(f"Pairing link: {PAIR_CODE['qr_url']}") for line in lines)
    assert any(f"Recorder fingerprint: {FINGERPRINT}" in line for line in lines)
    assert any(line.endswith("Role: owner · Device: browser") for line in lines)
    assert "Valid for 10 minutes" in text
    assert "neurowatch cloud pair --cancel" in text


def test_pair_with_a_role_and_kind_and_cancel(monkeypatch):
    backend = ParamsBackend(
        {
            "cloud.devices.pair_code": {**PAIR_CODE, "role": "admin", "kind": "phone"},
            "cloud.devices.pair_cancel": {"cancelled": True},
        }
    )

    code, lines = _main(backend, monkeypatch, "cloud", "pair", "--role", "admin", "--kind", "phone")
    assert code == 0
    assert backend.params[-1] == ("cloud.devices.pair_code", {"kind": "phone", "role": "admin"})
    assert any(line.endswith("Role: admin · Device: phone") for line in lines)

    code, lines = _main(backend, monkeypatch, "cloud", "pair", "--cancel")
    assert code == 0
    assert backend.params[-1] == ("cloud.devices.pair_cancel", {})
    assert lines[-1].endswith("Pairing code cancelled")

    code, _lines = _main(backend, monkeypatch, "cloud", "pair", "--cancel", "--role", "owner")
    assert code == 2


def test_pair_rejects_an_unknown_role_before_any_call(monkeypatch, capsys):
    backend = ParamsBackend({})
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: backend)
    with pytest.raises(SystemExit):
        headless.main(["cloud", "pair", "--role", "superuser"], out=io.StringIO())
    assert backend.params == []
    assert "invalid choice" in capsys.readouterr().err


@pytest.mark.parametrize(
    ("error", "text"),
    [
        (
            RuntimeError(
                "invalid params: unsafe or invalid cloud configuration: the approved device "
                "list is rolled back; reset it first"
            ),
            "Cannot create a pairing code: The approved device list is rolled back; reset it first",
        ),
        (
            RuntimeError("cloud operation is not permitted in the current state"),
            "not linked to NeuroWatch Cloud",
        ),
    ],
)
def test_pair_failures_are_explained(monkeypatch, error, text):
    backend = ParamsBackend({"cloud.devices.pair_code": error})

    code, lines = _main(backend, monkeypatch, "cloud", "pair")

    assert code == 1
    assert text in lines[-1]


def test_an_older_or_cloudless_recorder_says_so(monkeypatch):
    from neurowatch.ipc.sync_client import IpcError

    backend = ParamsBackend({"cloud.devices.list": IpcError(-32601, "Method not found")})

    code, lines = _main(backend, monkeypatch, "cloud", "devices")

    assert code == 1
    assert "does not offer approved devices" in lines[-1]


def test_devices_lists_each_device_with_the_fingerprint(monkeypatch):
    backend = ParamsBackend(
        {
            "cloud.devices.list": _listed(
                _device("dev-owner", role="owner", label="Office laptop", user_id="ann"),
                _device(
                    "dev-phone",
                    kind="phone",
                    user_id="bob",
                    expires_at=1_766_000_000,
                    expired=True,
                ),
                pairing={"role": "viewer", "kind": "phone", "failures": 0},
            )
        }
    )

    code, lines = _main(backend, monkeypatch, "cloud", "devices")

    assert code == 0
    assert lines[0].endswith(f"Recorder fingerprint: {FINGERPRINT}")
    assert "A pairing code is active (role viewer, phone)" in lines[1]
    header = lines[2].split("  ", 1)[1].split()
    assert header == ["ID", "LABEL", "KIND", "ROLE", "USER", "STATUS"]
    owner = lines[3].split("  ", 1)[1].split()
    assert owner[:7] == ["dev-owner", "Office", "laptop", "browser", "owner", "ann", "active,"]
    assert lines[3].endswith("never expires")
    phone = lines[4].split("  ", 1)[1].split()
    assert phone[:6] == ["dev-phone", "—", "phone", "viewer", "bob", "expired"]
    assert "2025-12-" in phone[6]
    # Columns line up.
    assert lines[3].index(" browser ") == lines[4].index(" phone ") == lines[2].index(" KIND ")


def test_devices_warns_when_the_list_needs_a_reset(monkeypatch):
    backend = ParamsBackend({"cloud.devices.list": _listed(problem="rolled_back")})

    code, lines = _main(backend, monkeypatch, "cloud", "devices")

    assert code == 0
    warning = next(line for line in lines if "Warning:" in line)
    assert "older than the last one it saved" in warning
    for words in ("settings", "camera management", "event", "plugin", "paused"):
        assert words in warning
    assert "neurowatch cloud devices --reset --yes" in warning


def test_devices_with_none_approved_says_how_to_pair(monkeypatch):
    backend = ParamsBackend({"cloud.devices.list": _listed()})

    _code, lines = _main(backend, monkeypatch, "cloud", "devices")

    assert "neurowatch cloud pair" in lines[-1]


def test_resetting_the_list_needs_yes(monkeypatch):
    backend = ParamsBackend({"cloud.devices.reset": {"seq": 0}})

    code, lines = _main(backend, monkeypatch, "cloud", "devices", "--reset")
    assert code == 2
    assert backend.params == []
    assert "paired again" in lines[-1] and "--reset --yes" in lines[-1]

    code, _lines = _main(backend, monkeypatch, "cloud", "devices", "--yes")
    assert code == 2, "--yes alone confirms nothing"
    assert backend.params == []

    code, lines = _main(backend, monkeypatch, "cloud", "devices", "--reset", "--yes")
    assert code == 0
    assert backend.params == [("cloud.devices.reset", {})]
    assert "the list was reset" in lines[-1]


def test_revoke_and_set_role(monkeypatch):
    backend = ParamsBackend(
        {
            "cloud.devices.revoke": {"result": "accept", "device_id": "dev-2"},
            "cloud.devices.set_role": {"result": "accept", "device_id": "dev-2", "role": "admin"},
        }
    )

    code, lines = _main(backend, monkeypatch, "cloud", "revoke", "dev-2")
    assert code == 0
    assert backend.params[-1] == ("cloud.devices.revoke", {"device_id": "dev-2"})
    assert lines[-1].endswith("Device dev-2 removed from the approved devices")

    code, lines = _main(backend, monkeypatch, "cloud", "set-role", "dev-2", "admin")
    assert code == 0
    assert backend.params[-1] == ("cloud.devices.set_role", {"device_id": "dev-2", "role": "admin"})
    assert lines[-1].endswith("Device dev-2 now has the role admin")

    backend.answers["cloud.devices.revoke"] = {"result": "no_change", "device_id": "dev-2"}
    _code, lines = _main(backend, monkeypatch, "cloud", "revoke", "dev-2")
    assert lines[-1].endswith("was already removed")

    backend.answers["cloud.devices.set_role"] = RuntimeError("invalid params: no such device")
    code, lines = _main(backend, monkeypatch, "cloud", "set-role", "dev-9", "viewer")
    assert code == 1
    assert lines[-1].endswith("Cannot change the role of device dev-9: No such device")


def test_the_cloud_help_lists_the_device_commands(capsys):
    with pytest.raises(SystemExit):
        headless._parser().parse_args(["cloud", "--help"])
    text = capsys.readouterr().out
    for command in ("status", "link", "unlink", "pair", "devices", "revoke", "set-role"):
        assert command in text
