"""The camera limit in the desktop UI: from the recorder's license at run time."""

from __future__ import annotations

from types import SimpleNamespace

import neurowatch.main as main_mod
import neurowatch.widgets.edition_notice as notice_mod
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.edition import CAMERA_LIMIT_REACHED, Edition, limit_message
from neurowatch.widgets.edition_notice import EditionNotice

HELD_STATUS = {
    "edition": "free",
    "camera_limit": 16,
    "license_status": "free",
    "cameras_over_limit": [{"id": "a", "name": "Gate"}, {"id": "b", "name": "Yard"}],
    "pricing_url": "https://neurowatch.app/pricing",
}


def test_the_status_names_the_cameras_held_back() -> None:
    edition = Edition.from_status(HELD_STATUS)
    assert edition.camera_limit == 16
    assert edition.over_limit == ("Gate", "Yard")
    assert edition.notice == "2 cameras not running (camera limit: 16)"
    assert "Gate, Yard" in edition.notice_detail
    assert "Settings → License" in edition.notice_detail
    assert edition.pricing_url == "https://neurowatch.app/pricing"


def test_the_limit_follows_the_license() -> None:
    licensed = Edition.from_status(
        {"edition": "licensed", "camera_limit": 64, "license_status": "active", "license_tier": 64}
    )
    assert licensed.camera_limit == 64
    assert licensed.license_tier == 64
    assert licensed.notice == ""


def test_a_license_problem_shows_a_notice_that_cameras_keep_running() -> None:
    edition = Edition.from_status(
        {
            "camera_limit": 16,
            "license_status": "invalid",
            "license_warning": "The license signature is not valid.",
        }
    )
    assert edition.notice.startswith("License problem")
    assert "keeps running" in edition.notice_detail


def test_an_ended_trial_shows_a_notice_that_cameras_keep_recording() -> None:
    edition = Edition.from_status(
        {"edition": "free", "camera_limit": 16, "license_status": "expired", "license_tier": None}
    )
    assert edition.notice == "Trial ended: see Settings → License"
    assert "keeps viewing and recording" in edition.notice_detail
    assert "Free tier (16 cameras)" in edition.notice_detail


def test_after_a_trial_the_status_bar_says_how_many_cameras_stop_and_when() -> None:
    status = {
        "camera_limit": 16,
        "license_status": "expired",
        "license_trial_stop": {"cameras": 24, "stops_at": "2027-02-06T00:00:00Z"},
    }
    edition = Edition.from_status(status)
    assert edition.notice == "Trial ended: 24 cameras stop recording on 6 Feb 2027"
    assert "keep them recording" in edition.notice_detail
    later = {**status, "license_trial_stop": {"cameras": 24, "stops_at": "2027-02-06T00:59:00Z"}}
    assert Edition.from_status(later) == edition, "no redraw while the day stays the same"
    assert Edition.from_status({**status, "license_trial_stop": 5}).trial_stop == ""


def test_an_older_recorder_or_odd_values_show_no_notice() -> None:
    assert Edition.from_status({"status": "running"}).notice == ""
    assert Edition.from_status(None).notice == ""
    assert Edition.from_status({"camera_limit": None}).camera_limit == 16
    odd = Edition.from_status({**HELD_STATUS, "pricing_url": "http://evil.example"})
    assert odd.pricing_url == "https://neurowatch.app/pricing"


def test_the_notice_shows_only_while_cameras_are_held_and_opens_the_pricing_page(
    qtbot, monkeypatch
) -> None:
    opened: list[str] = []
    monkeypatch.setattr(notice_mod, "open_pricing", lambda e: opened.append(e.pricing_url))
    notice = EditionNotice()
    qtbot.addWidget(notice)
    notice.set_edition(Edition.from_status(HELD_STATUS))
    assert not notice.isHidden()
    assert notice.text().startswith("2 cameras not running")
    notice.clicked.emit()
    assert opened == ["https://neurowatch.app/pricing"]
    notice.set_edition(Edition())
    assert notice.isHidden()


def test_a_refused_camera_offers_the_license_tiers(monkeypatch) -> None:
    asked: list[str] = []
    buttons: list[str] = []
    opened: list[Edition] = []

    def fake_ask(_p, title, text, **kwargs):
        asked.append(text)
        buttons.append(kwargs.get("yes_text", ""))
        return True

    monkeypatch.setattr(main_mod, "ask", fake_ask)
    monkeypatch.setattr(main_mod, "open_pricing", opened.append)
    window = SimpleNamespace(_edition=Edition.from_status(HELD_STATUS), _cameras=[])
    error = IpcError(CAMERA_LIMIT_REACHED, "limit", {"camera_limit": 32})

    main_mod.MainWindow._on_add_camera_result(window, error, None)  # type: ignore[arg-type]

    assert asked == [limit_message({"camera_limit": 32})]
    assert "up to 32 cameras" in asked[0]
    assert "keep running" in asked[0]
    assert "$99" in asked[0]
    assert buttons == ["See License Tiers"]
    assert opened == [window._edition]
