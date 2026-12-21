"""``neurowatch timezone`` and recorder times in the command line's output,
which follow the recorder's time zone rather than the terminal's ``TZ``."""

from __future__ import annotations

import datetime as dt
import io
import os
import subprocess
import sys
import time
from collections.abc import Iterator
from pathlib import Path

import pytest

from neurowatch import headless
from neurowatch.ipc.sync_client import IpcError
from neurowatch.utils import recorder_time

ROOT = Path(__file__).resolve().parents[2]
TOKYO = {
    "name": "Asia/Tokyo",
    "source": "setting",
    "utc_offset_minutes": 540,
    "abbreviation": "JST",
}


def ms(text: str) -> int:
    return int(dt.datetime.fromisoformat(text).timestamp() * 1000)


def effective(name: str | None, source: str, minutes: int, abbr: str) -> dict:
    return {"name": name, "source": source, "utc_offset_minutes": minutes, "abbreviation": abbr}


class Recorder:
    """A fake backend with the time zone setting, as ``config.get``/``config.set``."""

    def __init__(self, setting: str = "", system: str | None = "Europe/Berlin") -> None:
        self.setting = setting
        self.system = system
        self.calls: list[tuple[str, dict]] = []
        self.refuse: Exception | None = None

    def zone(self) -> dict:
        if self.setting:
            return effective(self.setting, "setting", 540, "JST")
        return effective(self.system, "system", 60, "CET")

    def __call__(self, method: str, params: dict, timeout: float) -> object:
        self.calls.append((method, params))
        if method == "config.set":
            if self.refuse is not None:
                raise self.refuse
            self.setting = params["timezone"]
            return {"ok": True}
        if method == "config.get":
            return {
                "site_name": "Depot",
                "timezone": self.setting,
                "timezone_effective": self.zone(),
            }
        if method == "system.status":
            return {"status": "running", "timezone_effective": self.zone()}
        raise AssertionError(method)


@pytest.fixture
def utc_process() -> Iterator[None]:
    if not hasattr(time, "tzset"):
        pytest.skip("TZ cannot be changed in a running process here")
    saved = os.environ.get("TZ")
    os.environ["TZ"] = "UTC"
    time.tzset()
    yield
    if saved is None:
        os.environ.pop("TZ", None)
    else:
        os.environ["TZ"] = saved
    time.tzset()


def test_timezone_shows_the_setting_and_the_effective_zone() -> None:
    backend = Recorder()
    said: list[str] = []
    assert headless.timezone_command(backend, None, said.append) == 0
    assert backend.calls == [("config.get", {})]
    assert said[0] == "Time zone setting: system default"
    assert (
        said[1] == "Effective time zone: Europe/Berlin (CET, UTC+01:00), from the system time zone"
    )
    assert said[2].startswith("Recorder time now: ")
    assert "neurowatch timezone set ZONE" in said[3]
    assert recorder_time.zone_name() == "Europe/Berlin", "its own output follows it too"


def test_timezone_set_sets_an_iana_zone_at_once() -> None:
    backend = Recorder()
    said: list[str] = []
    assert headless.timezone_command(backend, " Asia/Tokyo ", said.append) == 0
    assert backend.calls == [("config.set", {"timezone": "Asia/Tokyo"}), ("config.get", {})]
    assert said[:3] == [
        "Time zone set to Asia/Tokyo",
        "Time zone setting: Asia/Tokyo",
        "Effective time zone: Asia/Tokyo (JST, UTC+09:00), from the recorder's time zone setting",
    ]
    assert recorder_time.is_override()


@pytest.mark.parametrize("word", ["system", "System", " SYSTEM "])
def test_timezone_set_system_goes_back_to_the_system_zone(word: str) -> None:
    backend = Recorder(setting="Asia/Tokyo")
    said: list[str] = []
    assert headless.timezone_command(backend, word, said.append) == 0
    assert backend.calls[0] == ("config.set", {"timezone": ""})
    assert said[0].startswith("Time zone set to the system default")
    assert said[1] == "Time zone setting: system default"
    assert "Europe/Berlin" in said[2]


@pytest.mark.parametrize(
    ("zone", "reason"),
    [
        ("+09:00", "is a UTC offset, not a time zone"),
        ("UTC+9", "is a UTC offset, not a time zone"),
        ("EST5EDT", "is a POSIX TZ rule"),
        ("JST-9", "is a POSIX TZ rule"),
        ("   ", "blank"),
    ],
)
def test_offsets_and_posix_rules_are_refused_without_asking_the_recorder(zone, reason) -> None:
    backend = Recorder(setting="Asia/Tokyo")
    said: list[str] = []
    assert headless.timezone_command(backend, zone, said.append) == 2
    assert backend.calls == [], "nothing sent, nothing changed"
    assert len(said) == 1 and said[0].startswith("Cannot set the time zone: ")
    assert reason in said[0]


def test_a_zone_the_recorder_does_not_know_is_refused_with_its_reason() -> None:
    backend = Recorder(setting="Asia/Tokyo")
    backend.refuse = IpcError(
        -32603,
        '"Mars/Base" is not a known time zone; use a name such as Asia/Tokyo or Europe/Berlin',
    )
    said: list[str] = []
    assert headless.timezone_command(backend, "Mars/Base", said.append) == 1
    assert said == [
        'Cannot set the time zone: "Mars/Base" is not a known time zone; use a name such as'
        " Asia/Tokyo or Europe/Berlin"
    ]
    assert backend.setting == "Asia/Tokyo"


def test_an_older_or_unreachable_recorder_is_reported() -> None:
    said: list[str] = []

    def older(method: str, params: dict, timeout: float) -> object:
        return {"ok": True} if method == "config.set" else {"site_name": "Depot"}

    assert headless.timezone_command(older, None, said.append) == 1
    assert "older than this command" in said[-1]

    def down(method: str, params: dict, timeout: float) -> object:
        raise ConnectionRefusedError("Backend not reachable: refused")

    said.clear()
    assert headless.timezone_command(down, "Asia/Tokyo", said.append) == 1
    assert said[0].startswith("Backend not reachable")


def test_the_commands_parse_and_reach_the_launcher(monkeypatch) -> None:
    from neurowatch.app_launch import parse_launch_args

    seen: list[str | None] = []
    monkeypatch.setattr(headless, "client_rpc", lambda endpoint: None)
    monkeypatch.setattr(headless, "timezone_command", lambda rpc, zone, say: seen.append(zone) or 0)
    assert headless.main(["timezone"], out=io.StringIO()) == 0
    assert headless.main(["timezone", "set", "Asia/Tokyo"], out=io.StringIO()) == 0
    assert headless.main(["timezone", "set", "system"], out=io.StringIO()) == 0
    assert seen == [None, "Asia/Tokyo", "system"]
    with pytest.raises(SystemExit) as missing:
        headless.main(["timezone", "set"], out=io.StringIO())
    assert missing.value.code != 0
    launch = parse_launch_args(["neurowatch", "timezone", "set", "Asia/Tokyo"])
    assert (launch.mode, launch.rest) == ("command", ("timezone", "set", "Asia/Tokyo"))


def test_timezone_list_finds_names(monkeypatch) -> None:
    out = io.StringIO()
    monkeypatch.setattr(headless, "client_rpc", lambda endpoint: None)
    assert headless.main(["timezone", "list", "tokyo"], out=out) == 0
    assert out.getvalue().rstrip().endswith("Asia/Tokyo")
    assert headless.main(["timezone", "list", "no-such-place"], out=io.StringIO()) == 1


# ---------------------------------------------------------------------------
# Output in the recorder's zone
# ---------------------------------------------------------------------------


def test_events_and_stamps_print_recorder_time_not_the_terminals(utc_process) -> None:
    backend = Recorder(setting="Asia/Tokyo")
    at = ms("2026-12-20T16:05:09+00:00")  # 01:05 on the 21st in Tokyo

    def rpc(method: str, params: dict, timeout: float) -> object:
        if method == "camera.list":
            return [{"id": "cam-1", "name": "Gate"}]
        if method == "events.list":
            return {"events": [{"kind": "motion", "camera_id": "cam-1", "start_ms": at}]}
        return backend(method, params, timeout)

    said: list[str] = []
    assert headless.print_events(rpc, said.append) == 0
    assert said == ["2026-12-21 01:05:09  Motion · Gate  (going on)"]

    out = io.StringIO()
    printer = headless._Printer(out, clock=lambda: at / 1000)
    printer("hello")
    assert out.getvalue() == "2026-12-21 01:05:09  hello\n"
    assert headless._clock_time(at) == "2026-12-21 01:05:09"
    assert headless._clock_time(None) == "?"


def test_the_monitor_follows_the_recorder_zone(utc_process) -> None:
    backend = Recorder(setting="Asia/Tokyo")

    def rpc(method: str, params: dict, timeout: float) -> object:
        answers = {
            "camera.status_all": {},
            "recording.status_all": {},
            "config.get": backend("config.get", {}, timeout),
            "events.wait": {"seq": 1},
        }
        if method in answers:
            return answers[method]
        if method == "system.status":
            return backend(method, params, timeout)
        raise ConnectionError(method)

    said: list[str] = []
    headless.monitor(rpc, said.append, sleep=lambda _s: None, max_polls=1)
    assert recorder_time.zone_name() == "Asia/Tokyo"


@pytest.mark.parametrize("terminal_tz", ["UTC", "America/New_York"])
def test_cli_output_is_the_same_whatever_the_terminals_tz(terminal_tz: str) -> None:
    """A separate process with its own TZ, as `docker exec … neurowatch events`."""
    at = ms("2026-12-20T16:05:09+00:00")
    script = (
        "from neurowatch import headless\n"
        "from neurowatch.utils import recorder_time\n"
        f"recorder_time.update({{'timezone_effective': {TOKYO!r}}})\n"
        f"event = {{'kind': 'motion', 'start_ms': {at}, 'end_ms': None}}\n"
        "print(headless.event_summary(event, {}))\n"
    )
    env = {**os.environ, "TZ": terminal_tz, "PYTHONPATH": str(ROOT / "ui")}
    done = subprocess.run(
        [sys.executable, "-c", script], env=env, capture_output=True, text=True, timeout=60
    )
    assert done.returncode == 0, done.stderr
    assert done.stdout.strip() == "2026-12-21 01:05:09  Motion  (going on)"


def test_headless_does_not_load_qt_for_the_time_zone() -> None:
    script = (
        "import sys\n"
        "from neurowatch import headless\n"
        "from neurowatch.utils import recorder_time\n"
        f"recorder_time.update({{'timezone_effective': {TOKYO!r}}})\n"
        "headless._clock_time(0)\n"
        "print(any(name.startswith('PySide6') for name in sys.modules))\n"
    )
    env = {**os.environ, "PYTHONPATH": str(ROOT / "ui")}
    done = subprocess.run(
        [sys.executable, "-c", script], env=env, capture_output=True, text=True, timeout=60
    )
    assert done.returncode == 0, done.stderr
    assert done.stdout.strip() == "False"
