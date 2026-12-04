"""Why the recorder could not start reaches the user, not only "Stopped"."""

from __future__ import annotations

import json

import pytest

from neurowatch import headless
from neurowatch.service import cli
from neurowatch.service.failure import MAX_AGE_S, failure_path, start_failure, with_reason
from neurowatch.tray import ServiceStatus, TrayApp, read_status

NOW = 1_800_000_000.0
REASON = "The settings file is damaged"


def _write(at_s: float, reason: object = REASON) -> None:
    failure_path().write_text(json.dumps({"reason": reason, "at_ms": int(at_s * 1000)}))


def test_no_file_means_no_reason() -> None:
    assert start_failure(lambda: NOW) is None


def test_bad_json_is_ignored() -> None:
    failure_path().write_text("{not json")
    assert start_failure(lambda: NOW) is None
    failure_path().write_text("[1, 2]")
    assert start_failure(lambda: NOW) is None
    failure_path().write_text(json.dumps({"reason": "", "at_ms": NOW * 1000}))
    assert start_failure(lambda: NOW) is None
    failure_path().write_text(json.dumps({"reason": "x"}))
    assert start_failure(lambda: NOW) is None


def test_a_stale_file_is_ignored_and_a_fresh_one_read() -> None:
    _write(NOW - MAX_AGE_S - 60)
    assert start_failure(lambda: NOW) is None
    _write(NOW - 3600)
    assert start_failure(lambda: NOW) == REASON


def test_with_reason_appends_only_when_there_is_one() -> None:
    assert with_reason("It failed.") == "It failed."
    import time

    _write(time.time())
    assert with_reason("It failed.") == f"It failed. Reason: {REASON}"


def test_the_tray_names_the_reason_for_a_stopped_service(qapp) -> None:
    import time

    _write(time.time())
    status = read_status(lambda *_a, **_k: None)
    assert status.start_failure == REASON
    assert status.lines() == [
        "Stopped — cameras are not recording",
        f"NeuroWatch could not start: {REASON}",
    ]
    app = TrayApp(controller=object(), read=lambda: status, ensure_service=False)  # type: ignore[arg-type]
    try:
        app.show_status(status)
        assert f"NeuroWatch could not start: {REASON}" in app.icon.toolTip()
        calls: list[str] = []
        app.icon.setToolTip = lambda text: calls.append(text)  # type: ignore[method-assign]
        app.show_status(status)
        assert calls == [], "an unchanged tooltip is not set again"
    finally:
        app.shutdown()
    assert ServiceStatus(running=False).lines() == ["Stopped — cameras are not recording"]


def test_service_status_prints_the_reason(capsys) -> None:
    import time

    _write(time.time())
    info = {
        "running": False,
        "endpoint": "unix:/x",
        "manager": "systemd",
        "dev": False,
        "mode": "desktop",
        "starts_at_login": True,
    }
    text = cli._status_text(info)
    assert f"could not start: {REASON}" in text
    assert "could not start" not in cli._status_text({**info, "running": True})


def test_the_headless_status_names_the_reason() -> None:
    import time

    exc = RuntimeError("Backend not reachable: refused")
    assert "could not start" not in headless._unreachable(exc)
    _write(time.time())
    assert f"NeuroWatch could not start: {REASON}" in headless._unreachable(exc)


@pytest.mark.parametrize("command", ["start", "restart"])
def test_cli_start_failure_message_includes_the_reason(command, capsys) -> None:
    import time

    class Stopped:
        endpoint = "unix:/x"

        def stop(self) -> bool:
            return True

        def ensure_running(self, **_kw: object) -> bool:
            return False

    _write(time.time())
    assert cli.main([command], controller=Stopped()) == 1  # type: ignore[arg-type]
    assert f"Reason: {REASON}" in capsys.readouterr().err
