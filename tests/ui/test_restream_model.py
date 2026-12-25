"""Restreaming settings, addresses and status as the page reads them.

The recorder's own checks are tested in Rust
(``crates/nw-backend/src/restream/config.rs``); these mirror them so a
mistake is shown before anything is sent.
"""

from __future__ import annotations

import pytest

from neurowatch.models.restream import (
    DEFAULT_FPS,
    DEFAULT_INACTIVITY_SECS,
    DEFAULT_PORT,
    KEPT_SECRET,
    RESOLUTIONS,
    VIEW_LABELS,
    CameraUrls,
    RestreamSettings,
    RestreamStatus,
    RestreamUrls,
    clients_text,
    resolution_label,
)

_GET_CONFIG = {
    "enabled": True,
    "bind_address": "0.0.0.0",
    "port": 9554,
    "advertise_host": "nvr.local",
    "access": {"require_login": True, "username": "tv", "password": KEPT_SECRET},
    "composite": {
        "width": 1920,
        "height": 1080,
        "fps": 15,
        "inactivity_secs": 60,
        "excluded_cameras": ["cam-2"],
    },
}


def test_settings_read_what_the_recorder_sends_and_send_it_back_unchanged() -> None:
    settings = RestreamSettings.from_json(_GET_CONFIG)
    assert settings.enabled and settings.port == 9554
    assert settings.advertise_host == "nvr.local"
    assert settings.require_login and settings.username == "tv"
    assert settings.password == KEPT_SECRET
    assert (settings.width, settings.height) == (1920, 1080)
    assert settings.fps == 15 and settings.inactivity_secs == 60
    assert settings.excluded_cameras == ["cam-2"]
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
            "composite": {
                "width": 1000,
                "height": 720,
                "fps": 0,
                "inactivity_secs": True,
                "excluded_cameras": ["", 3, " ", "cam-1"],
            },
        }
    )
    assert settings.enabled is False, "only true turns it on"
    assert settings.port == DEFAULT_PORT
    assert settings.advertise_host == ""
    assert not settings.require_login and settings.username == ""
    assert (settings.width, settings.height) == (1280, 720)
    assert settings.fps == DEFAULT_FPS
    assert settings.inactivity_secs == DEFAULT_INACTIVITY_SECS
    assert settings.excluded_cameras == ["cam-1"]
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
        excluded_cameras=[" a ", "a", "", "b"],
    ).to_json()
    assert sent["advertise_host"] is None
    assert sent["bind_address"] == "0.0.0.0"
    assert sent["access"]["username"] == "tv"
    assert sent["composite"]["excluded_cameras"] == ["a", "b"]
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
        ({"fps": 0}, "frame rate"),
        ({"fps": 31}, "frame rate"),
        ({"inactivity_secs": 4}, "Motion and Smart"),
        ({"inactivity_secs": 601}, "Motion and Smart"),
        ({"width": 1000}, "size"),
        ({"width": 1920, "height": 720}, "size"),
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
        {"fps": 1},
        {"fps": 30},
        {"inactivity_secs": 5},
        {"inactivity_secs": 600},
        {"advertise_host": "192.168.1.20"},
        {"advertise_host": "nvr.local"},
        {"advertise_host": "[fd00::1]"},
        {"bind_address": "::"},
        {"require_login": True, "username": "tv", "password": KEPT_SECRET},
        {"require_login": True, "username": "tv", "password": "s3cret"},
    ):
        assert RestreamSettings(**change).problem() is None, change
    for width, height in RESOLUTIONS:
        assert RestreamSettings(width=width, height=height).problem() is None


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


def test_addresses_read_every_view_and_camera() -> None:
    urls = RestreamUrls.from_json(
        {
            "views": [
                {
                    "key": "stitched",
                    "label": "Stitched View",
                    "path": "/views/stitched",
                    "url": "rtsp://192.168.1.20:8554/views/stitched",
                },
                {"key": "motion", "url": "rtsp://192.168.1.20:8554/views/motion"},
                {"key": "smart", "label": "Smart View", "url": "rtsp://h:1/views/smart"},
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
    assert [v.key for v in urls.views] == ["stitched", "motion", "smart"]
    assert urls.views[1].label == "Motion View", "a missing label takes the usual name"
    assert urls.views[1].path == "/views/motion", "a missing path comes from the address"
    assert urls.views[2].hint == "every camera, with activity zoomed in"
    front, yard = urls.cameras
    assert front.main_path == "/cameras/front-door"
    assert front.sub_path == "/cameras/front-door/sub"
    assert yard.name == "cam-2" and yard.sub is None and yard.sub_path is None
    assert yard.main_path == "/cameras/yard"
    assert RestreamUrls.from_json(None) == RestreamUrls()
    assert RestreamUrls.from_json({"views": "x", "cameras": 3}) == RestreamUrls()
    assert CameraUrls("c", "C", "rtsp://h:1/cameras/c/").main_path == "/cameras/c"


def test_view_labels_name_the_three_views() -> None:
    assert VIEW_LABELS == {
        "stitched": "Stitched View",
        "motion": "Motion View",
        "smart": "Smart View",
    }
    assert resolution_label(1280, 720) == "1280×720"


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
                {
                    "path": "/views/stitched",
                    "kind": "view",
                    "name": "Stitched View",
                    "clients": 2,
                    "encoder": "VA-API",
                },
                {
                    "path": "/views/motion",
                    "kind": "view",
                    "name": "Motion View",
                    "clients": 0,
                    "encoder": None,
                },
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
    assert status.clients_for("/views/stitched") == 2
    assert status.clients_for("/cameras/yard") == 1
    assert status.clients_for("/cameras/gone") == 0
    assert len(status.streams) == 3, "a stream without a path is dropped"
    assert status.streams[2].camera_id == "cam-2"
    assert status.encoder_text == "Encoding Stitched View: VA-API."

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
