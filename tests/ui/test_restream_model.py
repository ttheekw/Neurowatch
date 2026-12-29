"""Restreaming settings, addresses and status as the page reads them.

The recorder's own checks are tested in Rust
(``crates/nw-backend/src/restream/config.rs``); these mirror them so a
mistake is shown before anything is sent.
"""

from __future__ import annotations

import pytest

from neurowatch.models.restream import (
    DEFAULT_PORT,
    KEPT_SECRET,
    MAX_STREAMS,
    RESOLUTIONS,
    VIEW_LABELS,
    CameraUrls,
    CombinedStream,
    RestreamSettings,
    RestreamStatus,
    RestreamUrls,
    clients_text,
    free_name,
    free_path,
    generate_password,
    resolution_label,
)
from neurowatch.widgets.performance_page import restream_lines

_GET_CONFIG = {
    "enabled": True,
    "bind_address": "0.0.0.0",
    "port": 9554,
    "advertise_host": "nvr.local",
    "web_picture": "full",
    "access": {"require_login": True, "username": "tv", "password": KEPT_SECRET},
}

_STREAM = {
    "id": "s1",
    "name": "Shop floor",
    "kind": "smart",
    "path": "shop-floor",
    "access": {"mode": "own", "username": "tv", "password": KEPT_SECRET},
    "cameras": ["cam-1", "cam-2"],
    "width": 1920,
    "height": 1080,
    "fps": 15,
    "codec": "h265",
    "inactivity_secs": 60,
    "enlarged": "sub",
    "show_names": False,
    "wall": {"shown": True},
}


def test_settings_read_what_the_recorder_sends_and_send_it_back_unchanged() -> None:
    settings = RestreamSettings.from_json(_GET_CONFIG)
    assert settings.enabled and settings.port == 9554
    assert settings.advertise_host == "nvr.local"
    assert settings.require_login and settings.username == "tv"
    assert settings.password == KEPT_SECRET
    assert settings.to_json() == _GET_CONFIG
    assert RestreamSettings.from_json(settings.to_json()) == settings


def test_bad_or_missing_values_fall_back_to_the_defaults() -> None:
    for raw in (None, "enabled", 5, [], {}):
        assert RestreamSettings.from_json(raw) == RestreamSettings()
    settings = RestreamSettings.from_json(
        {
            "enabled": "yes",
            "port": "abc",
            "advertise_host": None,
            "access": "open",
            "web_picture": "huge",
        }
    )
    assert settings.web_picture == "reduced"
    assert settings.enabled is False, "only true turns it on"
    assert settings.port == DEFAULT_PORT
    assert settings.advertise_host == ""
    assert not settings.require_login and settings.username == ""
    for port in (0, 70000, True):
        assert RestreamSettings.from_json({"port": port}).port == DEFAULT_PORT
    # A viewer's reply has no user name: read as empty.
    viewer = RestreamSettings.from_json({"access": {"require_login": True, "password": ""}})
    assert viewer.username == "" and viewer.require_login


def test_an_empty_host_goes_out_as_none_and_values_are_trimmed() -> None:
    sent = RestreamSettings(
        advertise_host="  ",
        bind_address=" ",
        username=" tv ",
    ).to_json()
    assert sent["advertise_host"] is None
    assert sent["bind_address"] == "0.0.0.0"
    assert sent["access"]["username"] == "tv"
    host = RestreamSettings(advertise_host=" nvr.local ").to_json()["advertise_host"]
    assert host == "nvr.local"


def test_the_defaults_can_be_saved() -> None:
    settings = RestreamSettings()
    assert not settings.enabled and settings.port == 8554
    assert settings.problem() is None
    assert settings.warning() is not None, "the open default is named before switching on"


@pytest.mark.parametrize(
    ("change", "words"),
    [
        ({"port": 0}, "port"),
        ({"port": 65536}, "port"),
        ({"bind_address": "everywhere"}, "listen address"),
        ({"advertise_host": "rtsp://nvr"}, "advertised host"),
        ({"advertise_host": "nvr:8554"}, "advertised host"),
        ({"advertise_host": "nvr/x"}, "advertised host"),
        ({"advertise_host": "[nope]"}, "advertised host"),
        ({"require_login": True, "password": "pw"}, "user name"),
        ({"require_login": True, "username": "tv"}, "password"),
        ({"username": "a:b", "password": "pw"}, "user name"),
        ({"username": 'a"b', "password": "pw"}, "user name"),
        ({"username": "x" * 65, "password": "pw"}, "user name"),
        ({"username": "tv", "password": "x" * 201}, "password"),
        ({"username": "tv", "password": "a\nb"}, "password"),
    ],
)
def test_a_problem_is_named_before_sending(change: dict, words: str) -> None:
    problem = RestreamSettings(**change).problem()
    assert problem is not None and words in problem, problem


def test_good_values_at_the_edges_can_be_saved() -> None:
    for change in (
        {"port": 1},
        {"port": 65535},
        {"advertise_host": "192.168.1.20"},
        {"advertise_host": "nvr.local"},
        {"advertise_host": "[fd00::1]"},
        {"bind_address": "::"},
        {"require_login": True, "username": "tv", "password": KEPT_SECRET},
        {"require_login": True, "username": "tv", "password": "s3cret"},
    ):
        assert RestreamSettings(**change).problem() is None, change


def test_a_kept_password_cannot_follow_a_new_user_name() -> None:
    saved = RestreamSettings(require_login=True, username="tv", password=KEPT_SECRET)
    renamed = RestreamSettings(require_login=True, username="kitchen", password=KEPT_SECRET)
    reason = renamed.password_reentry(saved)
    assert reason is not None and "password again" in reason
    renamed.password = "new"
    assert renamed.password_reentry(saved) is None
    spaced = RestreamSettings(require_login=True, username=" tv ", password=KEPT_SECRET)
    assert spaced.password_reentry(saved) is None
    # Nothing stored: nothing to keep.
    assert renamed.password_reentry(RestreamSettings()) is None


def test_an_open_server_is_flagged() -> None:
    warning = RestreamSettings(enabled=True).warning()
    assert warning is not None and "Anyone on your network" in warning
    before = RestreamSettings(enabled=False).warning()
    assert before is not None and "will be able to watch" in before
    guarded = RestreamSettings(enabled=True, require_login=True, username="tv", password="x")
    assert guarded.warning() is None


def test_a_combined_stream_goes_back_as_it_came() -> None:
    stream = CombinedStream.from_json(_STREAM)
    assert (stream.id, stream.kind, stream.login) == ("s1", "smart", "own")
    assert stream.to_json() == {key: value for key, value in _STREAM.items() if key != "id"}
    every = CombinedStream.from_json({**_STREAM, "cameras": None})
    assert every.cameras is None and every.to_json()["cameras"] is None
    # A user name typed before choosing another login is not sent.
    stream.login = "none"
    assert stream.to_json()["access"] == {"mode": "none", "username": "", "password": ""}


def test_a_combined_stream_with_bad_values_reads_as_the_defaults() -> None:
    assert CombinedStream.from_json(None) == CombinedStream()
    odd = CombinedStream.from_json(
        {"kind": "x", "width": 1000, "height": 720, "fps": 0, "codec": 3, "access": "open"}
    )
    assert odd == CombinedStream()


@pytest.mark.parametrize(
    ("change", "words"),
    [
        ({"name": "  "}, "name"),
        ({"name": "x" * 65}, "at most 64"),
        ({"path": ""}, "address"),
        ({"path": "shop floor"}, "address"),
        ({"path": "shop--floor"}, "address"),
        ({"path": "taken"}, "already uses"),
        ({"cameras": []}, "at least one camera"),
        ({"username": ""}, "user name"),
        ({"username": "a:b"}, "user name"),
        ({"password": ""}, "password"),
        ({"password": "a\nb"}, "password"),
    ],
)
def test_a_combined_streams_problem_is_named(change: dict, words: str) -> None:
    others = [CombinedStream(id="s2", name="Other", path="taken")]
    good = CombinedStream.from_json(_STREAM)
    assert good.problem([good, *others]) is None, "its own address is not taken"
    for key, value in change.items():
        setattr(good, key, value)
    problem = good.problem(others)
    assert problem is not None and words in problem, problem


def test_a_combined_streams_kept_password_cannot_follow_a_new_user_name() -> None:
    saved = CombinedStream.from_json(_STREAM)
    renamed = CombinedStream.from_json(_STREAM)
    assert renamed.password_reentry(saved) is None
    renamed.username = "kitchen"
    assert "password again" in (renamed.password_reentry(saved) or "")
    renamed.login = "page"
    assert renamed.password_reentry(saved) is None


def test_a_new_streams_name_address_and_password() -> None:
    assert free_name("smart", ["SMARTV"]) == "SMARTV 2"
    assert free_name("motion", []) == "Motion View"
    assert free_path("Shop Floor #1", "smart", []) == "shop-floor-1"
    assert free_path("Shop", "smart", ["shop", "shop-2"]) == "shop-3"
    assert free_path("店舗", "smart", []) == "smart", "nothing an address can hold"
    long = free_path("x" * 60, "smart", ["x" * 48])
    assert len(long) <= 48 and long.endswith("-2")
    first, second = generate_password(), generate_password()
    assert len(first) >= 12 and first != second
    assert MAX_STREAMS == 32


def test_addresses_read_every_stream_and_camera() -> None:
    urls = RestreamUrls.from_json(
        {
            "views": [
                {
                    "key": "s1",
                    "label": "Shop floor",
                    "path": "/views/shop-floor",
                    "url": "rtsp://192.168.1.20:8554/views/shop-floor",
                },
                {"key": "s2", "url": "rtsp://192.168.1.20:8554/views/yard"},
                {"key": "", "url": "rtsp://h/x"},
                {"key": "broken"},
                "junk",
            ],
            "cameras": [
                {
                    "camera_id": "cam-1",
                    "name": "Front Door",
                    "slug": "front-door",
                    "main": "rtsp://192.168.1.20:8554/cameras/front-door",
                    "sub": "rtsp://192.168.1.20:8554/cameras/front-door/sub",
                },
                {"camera_id": "cam-2", "main": "rtsp://[fd00::1]:8554/cameras/yard", "sub": None},
                {"camera_id": "cam-3"},
            ],
        }
    )
    assert [v.key for v in urls.views] == ["s1", "s2"]
    assert urls.views[1].path == "/views/yard", "a missing path comes from the address"
    assert urls.base == "rtsp://192.168.1.20:8554"
    front, yard = urls.cameras
    assert front.main_path == "/cameras/front-door"
    assert front.sub_path == "/cameras/front-door/sub"
    assert yard.name == "cam-2" and yard.sub is None and yard.sub_path is None
    assert yard.main_path == "/cameras/yard"
    assert RestreamUrls.from_json(None) == RestreamUrls() and RestreamUrls().base == ""
    assert RestreamUrls.from_json({"views": "x", "cameras": 3}) == RestreamUrls()
    assert CameraUrls("c", "C", "rtsp://h:1/cameras/c/").main_path == "/cameras/c"


def test_view_labels_name_the_three_kinds() -> None:
    assert VIEW_LABELS == {
        "stitched": "Stitched View",
        "motion": "Motion View",
        "smart": "SMARTV",
    }
    assert resolution_label(*RESOLUTIONS[1]) == "1280×720"


def _view(state: str, **more: object) -> dict:
    return {
        "path": f"/views/{state}",
        "kind": "view",
        "id": state,
        "view": "smart",
        "name": state.title(),
        "state": state,
        "cameras": 2,
        **more,
    }


def test_each_combined_streams_state_is_put_in_words() -> None:
    status = RestreamStatus.from_json(
        {
            "state": "running",
            "streams": [
                *(_view(s) for s in ("off", "loading", "ready", "starting", "running")),
                _view("error", path="", view=None, detail="Its settings cannot be read"),
                _view("ready", cameras=40, cameras_left_out=4),
            ],
        }
    )
    assert [(v.state_text, v.tone) for v in status.views] == [
        ("Off", "muted"),
        ("Loading…", "info"),
        ("Ready", "success"),
        ("Starting…", "info"),
        ("Running", "success"),
        ("Error", "error"),
        ("Ready", "success"),
    ]
    *_, broken, full = status.views
    assert broken.note == "Its settings cannot be read." and broken.summary == ""
    assert full.summary == "SMARTV · 40 cameras"
    assert "4 cameras are not shown" in full.note and "room for 36" in full.note
    assert status.views[2].note == ""


def test_status_text_tone_and_client_counts() -> None:
    status = RestreamStatus.from_json(
        {
            "state": "running",
            "detail": None,
            "bind": "0.0.0.0:8554",
            "host": "192.168.1.20",
            "port": 8554,
            "total_clients": 3,
            "streams": [
                _view("running", name="Shop floor", clients=2, encoder="VA-API"),
                _view("ready", clients=0, encoder=None),
                {
                    "path": "/cameras/yard",
                    "kind": "camera",
                    "name": "Yard",
                    "camera_id": "cam-2",
                    "clients": 1,
                },
                {"kind": "camera", "clients": 9},
                "junk",
            ],
        }
    )
    assert status.text == "Running on 0.0.0.0:8554 · 3 clients"
    assert status.tone == "success"
    assert status.clients_for("/views/running") == 2
    assert status.clients_for("/cameras/yard") == 1
    assert status.clients_for("/cameras/gone") == 0
    assert len(status.streams) == 3, "a stream without a path or id is dropped"
    assert status.streams[2].camera_id == "cam-2"
    assert [v.name for v in status.running_views] == ["Shop floor"]
    assert status.encoder_text == "Encoding Shop floor: VA-API."

    web = RestreamStatus.from_json(
        {"streams": [_view("ready", name="Yard", clients=0, encoder=None, web_encoder="CPU (VP8)")]}
    )
    assert [v.name for v in web.running_views] == ["Yard"], "watched on the web only"
    assert web.encoder_text == "Encoding Yard for the web: CPU (VP8)."
    [(name, players, work)] = restream_lines(web, {})
    assert name == "Yard" and players.endswith("on the web")
    assert "for the web with CPU (VP8)" in work and "starting" not in work

    error = RestreamStatus.from_json({"state": "error", "detail": "Port 8554 is in use"})
    assert error.text == "Not running: Port 8554 is in use." and error.tone == "error"
    assert RestreamStatus.from_json({"state": "starting"}).tone == "info"
    off = RestreamStatus.from_json(None)
    assert off.state == "off" and off.tone == "muted" and off.text.startswith("Off.")
    assert "only while a player watches" in off.encoder_text
    bad = RestreamStatus.from_json({"total_clients": -1, "port": "x", "streams": {}})
    assert bad.total_clients == 0 and bad.port == DEFAULT_PORT and bad.streams == ()


def test_client_counts_read_as_words() -> None:
    assert clients_text(0) == "no clients"
    assert clients_text(1) == "1 client"
    assert clients_text(4) == "4 clients"
