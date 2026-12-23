"""NeuroWatch's own plugins on the Plugins page: how ``plugins.official.list``,
``plugins.official.job`` and ``plugins.official.check_update`` become each
card's words and buttons (no Qt), and the first-run checklist's plugin row."""

from __future__ import annotations

from typing import Any

import pytest

from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.first_run import Inputs, steps
from neurowatch.models.official_plugins import (
    ERROR_TEXT,
    GENERIC_ERROR,
    STEP_TEXT,
    JobProgress,
    OfficialPlugin,
    UpdateCheck,
    card_for,
    error_text,
    needs_attention,
    parse_list,
    rpc_error,
    size_text,
    uninstall_question,
    unknown_method,
)


def plugin(**changes: Any) -> OfficialPlugin:
    raw: dict[str, Any] = {
        "id": "nw.motion",
        "name": "NeuroWatch Motion",
        "summary": "Finds movement in your cameras' video and reports motion events.",
        "repository": "example/nw-motion",
        "supported": True,
        "running": False,
        "state": "not_installed",
    }
    raw.update(changes)
    parsed = OfficialPlugin.from_dict(raw)
    assert parsed is not None
    return parsed


def job(step: str, action: str = "install", **changes: Any) -> dict[str, Any]:
    return {"job": "j1", "plugin": "nw.motion", "action": action, "step": step, **changes}


def keys(card: Any) -> list[tuple[str, str]]:
    return [(a.key, a.text) for a in card.actions]


MANAGED = {"version": "0.2.3", "path": "/data/nw-motion/0.2.3/bin/nw-motion", "changed": False}


# ── The list ─────────────────────────────────────────────────────────────


def test_the_list_is_read_whatever_the_recorder_sends() -> None:
    assert parse_list(None) == []
    assert parse_list({"plugins": "x"}) == []
    parsed = parse_list(
        {
            "plugins": [
                {"id": "nw.motion", "name": "NeuroWatch Motion", "state": "approved"},
                {"name": "no id"},
                "nonsense",
                {
                    "id": "nw.detect",
                    "installed": {"source": "linux_package", "path": "/opt/nw-detect"},
                    "job": job("downloading", progress={"done": 5, "total": 10}),
                    "managed": {"version": "0.1.1", "path": "/p", "changed": True},
                    "update_available": "yes",
                },
            ]
        }
    )
    assert [p.id for p in parsed] == ["nw.motion", "nw.detect"]
    detect = parsed[1]
    assert detect.name == "nw.detect", "the id when there is no name"
    assert detect.state == "not_installed"
    assert detect.installed is not None and detect.installed.source == "linux_package"
    assert detect.job is not None and detect.job.percent == 50
    assert detect.managed is not None and detect.managed.changed
    assert detect.update_available is None
    assert detect.version == "0.1.1", "NeuroWatch's copy first"


# ── Each state ───────────────────────────────────────────────────────────


def test_not_installed_offers_install_and_enable() -> None:
    card = card_for(plugin())
    assert card.title == "NeuroWatch Motion"
    assert card.status == "Not installed"
    assert card.detail.startswith("Finds movement")
    assert keys(card) == [("install", "Install and Enable")]
    assert card.actions[0].variant == "primary"
    assert not card.settled and not card.busy


@pytest.mark.parametrize(
    ("source", "words", "upkeep"),
    [
        ("linux_package", "Installed by its Linux package", "package manager"),
        ("windows_installer", "In the Windows install folder", "its own installer"),
    ],
)
def test_an_installed_copy_offers_enable_and_says_who_updates_it(
    source: str, words: str, upkeep: str
) -> None:
    card = card_for(
        plugin(state="installed", installed={"source": source, "path": "/x", "version": "0.2.4"})
    )
    assert card.status == "Installed"
    assert card.detail.startswith(f"{words} (version 0.2.4). Enable adds it")
    assert upkeep in card.detail
    assert keys(card) == [("enable", "Enable")], "no Update or Uninstall for this copy"


def test_only_the_package_copy_is_said_to_be_approved_once_its_checks_pass() -> None:
    package = card_for(
        plugin(state="installed", installed={"source": "linux_package", "path": "/opt/x"})
    )
    assert "approves it once its checks pass" in package.detail
    # A copy in the Windows install folder that does not match NeuroWatch's
    # receipt (installed with its own installer, or changed since NeuroWatch
    # installed it) is never approved automatically.
    windows = card_for(
        plugin(state="installed", installed={"source": "windows_installer", "path": "C:/x"})
    )
    assert "approves it once its checks pass" not in windows.detail
    assert "cannot confirm this is the copy it installed" in windows.detail
    assert "approve it yourself on its page" in windows.detail
    assert "did not install" not in windows.detail
    assert windows.detail.startswith("In the Windows install folder.")
    assert "Installed with its own installer" not in windows.detail
    assert keys(windows) == [("enable", "Enable")]


def test_waiting_for_approval_offers_enable() -> None:
    card = card_for(plugin(state="added_pending", server_id="nw.motion", running=True))
    assert card.status == "Waiting for approval"
    assert "waiting for approval" in card.detail
    assert "Enable checks it and approves it" in card.detail
    assert keys(card) == [("enable", "Enable")]
    assert not card.settled


def test_a_windows_installer_copy_waiting_for_approval_asks_for_it() -> None:
    card = card_for(
        plugin(
            state="added_pending",
            server_id="nw.motion",
            running=True,
            installed={"source": "windows_installer", "path": "C:/x", "version": "0.2.4"},
        )
    )
    assert card.status == "Waiting for approval"
    assert "waiting for approval" in card.detail
    assert "Enable checks it and approves it" not in card.detail
    assert "cannot confirm this is the copy it installed" in card.detail
    assert "approve it yourself on its page" in card.detail
    assert "did not install" not in card.detail
    assert "Update it with its own installer." in card.detail
    assert keys(card) == [("enable", "Enable")]
    # NeuroWatch's own copy in that folder is listed as NeuroWatch's.
    managed = card_for(
        plugin(
            state="added_pending",
            server_id="nw.motion",
            running=True,
            installed={"source": "recorder_managed", "path": "C:/x"},
            managed=MANAGED,
        )
    )
    assert "Enable checks it and approves it" in managed.detail


def test_approved_from_a_package_is_settled_with_no_buttons() -> None:
    card = card_for(
        plugin(
            state="approved",
            running=True,
            installed={"source": "linux_package", "path": "/opt/x", "version": "0.2.3"},
        )
    )
    assert card.status == "On"
    assert card.detail.startswith("Added and approved. Installed by its Linux package")
    assert keys(card) == []
    assert card.settled


def test_neurowatchs_own_copy_offers_check_and_uninstall() -> None:
    card = card_for(
        plugin(
            state="approved",
            installed={"source": "recorder_managed", "path": "/p", "version": "0.2.3"},
            managed=MANAGED,
        )
    )
    assert keys(card) == [("check_update", "Check for Update"), ("uninstall", "Uninstall…")]
    assert card.settled


def test_a_managed_copy_not_added_offers_enable_not_install() -> None:
    card = card_for(plugin(state="not_installed", managed=MANAGED))
    assert keys(card)[0] == ("enable", "Enable")
    assert ("uninstall", "Uninstall…") in keys(card)


def test_a_known_update_offers_update_to_that_version() -> None:
    card = card_for(
        plugin(state="approved", managed=MANAGED, latest="0.3.0", update_available=True)
    )
    assert keys(card) == [("update", "Update to 0.3.0"), ("uninstall", "Uninstall…")]
    assert card.actions[0].variant == "primary"
    assert card.outcome == "Version 0.3.0 is available."
    # A list that knows the latest release but no newer one: Check for Update.
    card = card_for(plugin(state="approved", managed=MANAGED, latest="0.2.3"))
    assert keys(card)[0] == ("check_update", "Check for Update")


def test_an_update_check_from_this_page() -> None:
    managed = plugin(state="approved", managed=MANAGED)
    newer = UpdateCheck.from_dict({"latest": "0.3.0", "installed": "0.2.3", "newer": True})
    card = card_for(managed, check=newer)
    assert keys(card)[0] == ("update", "Update to 0.3.0")
    same = UpdateCheck.from_dict({"latest": "0.2.3", "installed": "0.2.3", "newer": False})
    card = card_for(managed, check=same)
    assert card.outcome == "Up to date: 0.2.3 is the latest release."
    assert card.outcome_tone == "success"
    assert keys(card)[0] == ("check_update", "Check for Update")
    card = card_for(managed, check_error="NeuroWatch could not reach GitHub")
    assert card.error == "Could not check for an update: NeuroWatch could not reach GitHub."
    assert not card.settled, "an error asks for attention"
    assert UpdateCheck.from_dict({"newer": True}) is None


def test_a_changed_copy_says_so_and_offers_reinstall() -> None:
    card = card_for(
        plugin(state="added_pending", managed={**MANAGED, "changed": True}, server_id="nw.motion")
    )
    assert "changed since NeuroWatch installed it" in card.note
    assert ("install", "Reinstall") in keys(card)
    assert keys(card)[0] == ("enable", "Enable")


def test_two_copies_installed_shows_the_recorders_notice() -> None:
    notice = (
        "NeuroWatch Motion is installed twice: by its Linux package and by NeuroWatch. "
        "NeuroWatch's copy is the one its service runs; choose Uninstall to remove it "
        "and use the package's"
    )
    card = card_for(
        plugin(
            state="approved",
            installed={"source": "linux_package", "path": "/opt/x"},
            managed=MANAGED,
            notice=notice,
        )
    )
    assert card.note == notice + "."
    assert ("uninstall", "Uninstall…") in keys(card)


def test_added_from_another_computer_offers_nothing() -> None:
    card = card_for(plugin(state="other_computer", server_id="motion-remote", managed=MANAGED))
    assert card.status == "On another computer"
    assert "another computer" in card.detail
    assert keys(card) == []
    assert card.settled


def test_an_unsupported_computer_says_why_and_offers_nothing() -> None:
    reason = (
        "NeuroWatch Motion is published for Windows on 64-bit PCs and for Linux on 64-bit "
        "PCs and ARM, not for this computer"
    )
    card = card_for(plugin(supported=False, unsupported_reason=reason))
    assert card.status == "Not available here"
    assert card.detail == reason + "."
    assert keys(card) == []
    assert card.settled, "nothing to do: not kept at the top of the page"
    assert card_for(plugin(supported=False)).detail == "Not available for this computer."
    # Approved but stopped on a computer without user services: still On.
    stopped = card_for(plugin(supported=False, state="approved", unsupported_reason=reason))
    assert stopped.status == "On" and keys(stopped) == []


@pytest.mark.parametrize(
    ("changes", "brief"),
    [
        ({}, ""),
        (
            {
                "state": "approved",
                "installed": {"source": "recorder_managed", "path": "/p", "version": "0.2.3"},
                "managed": MANAGED,
            },
            "Version 0.2.3 · Installed by NeuroWatch",
        ),
        ({"state": "not_installed", "managed": MANAGED}, "Version 0.2.3 · Installed by NeuroWatch"),
        (
            {
                "state": "approved",
                "installed": {"source": "linux_package", "path": "/opt/x", "version": "0.2.4"},
            },
            "Version 0.2.4 · Linux package",
        ),
        (
            {"state": "installed", "installed": {"source": "windows_installer", "path": "C:/x"}},
            "Windows install folder",
        ),
        ({"state": "added_pending", "running": True}, ""),
        ({"state": "other_computer", "managed": MANAGED}, "Managed on another computer"),
    ],
)
def test_the_compact_row_says_which_copy_in_a_few_words(
    changes: dict[str, Any], brief: str
) -> None:
    assert card_for(plugin(**changes)).brief == brief
    # A running job keeps it.
    running = card_for(plugin(**changes), job=JobProgress.starting("nw.motion", "update"))
    assert running.brief == brief


def test_an_unknown_state_is_shown_without_buttons_that_could_be_wrong() -> None:
    card = card_for(plugin(state="something_new"))
    assert card.status == ""
    assert keys(card) == []


# ── Jobs ─────────────────────────────────────────────────────────────────


@pytest.mark.parametrize("step", sorted(STEP_TEXT))
def test_every_step_reads_as_words(step: str) -> None:
    progress = JobProgress.from_dict(job(step))
    assert progress is not None
    assert STEP_TEXT[step] in progress.progress_text("NeuroWatch Motion")


def test_a_running_job_shows_progress_and_disables_the_rest() -> None:
    running = plugin(job=job("downloading", version="0.3.0", progress={"done": 4_200_000}))
    card = card_for(running)
    assert card.busy
    assert card.progress == "Installing NeuroWatch Motion 0.3.0: Downloading 4.2 MB…"
    assert card.percent is None, "no size known: a busy bar"
    sized = card_for(
        plugin(job=job("downloading", progress={"done": 4_200_000, "total": 10_000_000}))
    )
    assert sized.progress == "Installing NeuroWatch Motion: Downloading 4.2 MB of 10.0 MB (42%)…"
    assert sized.percent == 42
    assert keys(sized) == [("cancel", "Cancel")]
    assert needs_attention([sized])


@pytest.mark.parametrize(
    ("action", "step", "cancel"),
    [
        ("install", "resolving", True),
        ("install", "downloading", True),
        ("update", "verifying", True),
        ("install", "installing", False),
        ("install", "starting", False),
        ("update", "approving", False),
        ("enable", "starting", True),
        ("enable", "checking", True),
        ("enable", "approving", True),
        ("uninstall", "removing", False),
    ],
)
def test_cancel_is_offered_only_while_the_recorder_honours_it(
    action: str, step: str, cancel: bool
) -> None:
    card = card_for(plugin(job=job(step, action)))
    assert (keys(card) == [("cancel", "Cancel")]) is cancel
    assert card.busy


def test_cancelling_shows_and_keeps_the_button_until_the_job_ends() -> None:
    card = card_for(plugin(job=job("downloading")), cancelling=True)
    assert keys(card) == [("cancel", "Cancelling…")]
    card = card_for(plugin(job=job("installing")), cancelling=True)
    assert keys(card) == [("cancel", "Cancelling…")]


def test_a_job_page_view_fresher_than_the_list_wins() -> None:
    listed = plugin(job=job("resolving"))
    card = card_for(listed, job=JobProgress.from_dict(job("verifying")))
    assert "signed checksum" in card.progress


@pytest.mark.parametrize(
    ("action", "done", "words"),
    [
        ("install", {"approved": True, "version": "0.3.0"}, "NeuroWatch Motion 0.3.0 is on."),
        ("enable", {"approved": True}, "NeuroWatch Motion is on."),
        ("update", {"approved": True, "version": "0.3.0"}, "Updated to 0.3.0; it is on."),
        ("uninstall", {}, "NeuroWatch Motion was uninstalled."),
    ],
)
def test_a_finished_job_says_how_it_ended(action: str, done: dict[str, Any], words: str) -> None:
    card = card_for(plugin(state="approved", job=job("done", action, **done)))
    assert (card.outcome, card.outcome_tone) == (words, "success")
    assert not card.busy and card.error == ""


def test_added_but_not_approved_says_why() -> None:
    card = card_for(
        plugin(
            state="added_pending",
            job=job(
                "done",
                "enable",
                approved=False,
                reason="It asks for permissions NeuroWatch Motion does not need",
            ),
        )
    )
    assert card.outcome.startswith("Added, but not approved automatically. It asks for")
    assert card.outcome_tone == "warning"
    assert keys(card) == [("enable", "Enable")]


@pytest.mark.parametrize(
    "ended",
    [
        job("done", "enable", approved=False, reason="This copy was not installed by NeuroWatch"),
        job("failed", "enable", error={"code": "approve_failed", "message": "Not saved"}),
    ],
)
def test_approving_it_yourself_clears_the_warning(ended: dict[str, Any]) -> None:
    waiting = card_for(plugin(state="added_pending", job=ended))
    assert waiting.outcome or waiting.error
    approved = card_for(plugin(state="approved", job=ended))
    assert (approved.outcome, approved.error) == ("", "")
    assert approved.settled and approved.status == "On"


def test_a_cancelled_job_says_so_and_offers_the_usual_buttons() -> None:
    card = card_for(
        plugin(job=job("cancelled", error={"code": "cancelled", "message": "Cancelled"}))
    )
    assert card.outcome == "Cancelled."
    assert card.error == ""
    assert keys(card) == [("install", "Install and Enable")]


def test_a_failure_shows_the_recorders_words_and_retry() -> None:
    message = (
        "NeuroWatch could not reach GitHub to download NeuroWatch Motion; check the "
        "connection (or HTTPS_PROXY)"
    )
    card = card_for(plugin(job=job("failed", error={"code": "offline", "message": message})))
    assert card.error == message + "."
    assert keys(card) == [("install", "Retry")], "Retry stands in for Install"
    assert not card.settled


@pytest.mark.parametrize("code", ["not_managed", "already_installed", "up_to_date"])
def test_a_failure_retry_cannot_fix_offers_no_retry(code: str) -> None:
    card = card_for(
        plugin(
            state="approved",
            managed=MANAGED,
            job=job("failed", "update", error={"code": code, "message": "Words"}),
        )
    )
    assert card.error == "Words."
    assert ("update", "Retry") not in keys(card)
    assert keys(card)[0] == ("check_update", "Check for Update")


@pytest.mark.parametrize("code", sorted(ERROR_TEXT))
def test_every_error_code_has_words_when_the_message_is_missing(code: str) -> None:
    assert error_text(code, "") == ERROR_TEXT[code]
    assert error_text(code, " Plain words ") == "Plain words."


def test_an_unknown_error_code_falls_back_to_plain_words() -> None:
    assert error_text("something_new", "") == GENERIC_ERROR
    assert error_text("something_new", "It broke!") == "It broke!"
    refused = JobProgress.refused("nw.motion", "install", "busy", "")
    assert refused.finished and refused.error_text() == ERROR_TEXT["busy"]


def test_rpc_errors_carry_their_code() -> None:
    error = IpcError(-32602, "NeuroWatch is already working", {"code": "busy"})
    assert rpc_error(error) == ("busy", "NeuroWatch is already working")
    assert rpc_error(RuntimeError("offline")) == ("", "offline")
    assert unknown_method(IpcError(-32601, "Method not found"))
    assert not unknown_method(error)


def test_sizes_read_as_people_expect() -> None:
    assert size_text(512) == "512 bytes"
    assert size_text(12_345) == "12 kB"
    assert size_text(4_200_000) == "4.2 MB"
    assert size_text(1_500_000_000) == "1.5 GB"


def test_the_uninstall_question_names_what_stays() -> None:
    title, text = uninstall_question(plugin(state="approved", managed=MANAGED))
    assert title == "Uninstall NeuroWatch Motion"
    assert "removed from this recorder too" in text and "Events already recorded stay" in text
    _, text = uninstall_question(
        plugin(
            state="approved",
            managed=MANAGED,
            installed={"source": "linux_package", "path": "/opt/x"},
            notice="Installed twice",
        )
    )
    assert "Linux package stays" in text


def test_only_unfinished_business_asks_for_attention() -> None:
    settled = card_for(plugin(state="approved"))
    other = card_for(plugin(state="other_computer"))
    assert not needs_attention([settled, other])
    assert needs_attention([settled, card_for(plugin())])


# ── First run ────────────────────────────────────────────────────────────


def test_the_first_run_plugin_row_offers_one_click_setup() -> None:
    inputs = Inputs(
        camera_count=0,
        recording_states={},
        free_bytes=None,
        cloud_linked=None,
        plugin_cameras=0,
    )
    row = next(step for step in steps(inputs) if step.key == "plugin")
    assert row.detail == "Install Motion or object detection with one click."
    assert row.button == "Open Plugins"
