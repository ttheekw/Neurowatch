from __future__ import annotations

from datetime import UTC, timedelta, timezone

import pytest

from neurowatch.cloud.cloud_link import (
    DEVICE_ROLES,
    PAIRING_KINDS,
    ApprovedDevice,
    CloudLinkStatus,
    DeviceList,
    DevicesSummary,
    PairingCode,
    begin_params,
    clock_warning,
    default_pairing_role,
    device_error,
    kind_label,
    list_problem_text,
    local_time,
    operator_error,
    parse_enrollment_code,
    role_label,
    unix_time,
)

TENANT = "6ba7b811-9dad-11d1-80b4-00c04fd430c8"
ENROLLMENT = "6ba7b810-9dad-11d1-80b4-00c04fd430c8"
PROOF = "KFPtAkVSlNOLCOT1Rdp634jsz4foAMaBcKzXXZBPZi0"
CODE = f"{TENANT}.{ENROLLMENT}.{PROOF}"


def test_enrollment_code_from_the_web_portal_becomes_cloud_begin_params():
    code = parse_enrollment_code(f"  {CODE}\n")
    assert begin_params(code, "  Front office  ") == {
        "enrollment_code": CODE,
        "display_label": "Front office",
    }


@pytest.mark.parametrize(
    "text",
    [
        "",
        "not a code",
        f"{TENANT}.{ENROLLMENT}",
        f"{CODE}.extra",
        f"{TENANT.upper()}.{ENROLLMENT}.{PROOF}",
        f"{TENANT}.not-a-uuid.{PROOF}",
        f"{TENANT}.{ENROLLMENT}.",
        f"{TENANT}.{ENROLLMENT}.proof value",
        '{"endpoint": "http://127.0.0.1:5173"}',
    ],
)
def test_malformed_enrollment_codes_are_rejected(text):
    with pytest.raises(ValueError):
        parse_enrollment_code(text)


@pytest.mark.parametrize("label", ["", "   ", "x" * 65, "cam:1", "line\nbreak"])
def test_node_names_the_backend_would_refuse_are_rejected_early(label):
    with pytest.raises(ValueError):
        begin_params(parse_enrollment_code(CODE), label)


def test_status_describes_each_backend_link_phase_and_the_cloud_url():
    unlinked = CloudLinkStatus.from_result(
        {"phase": "unlinked", "cloud_endpoint": "http://127.0.0.1:8000"}
    )
    assert (unlinked.can_begin, unlinked.can_confirm, unlinked.can_unlink) == (True, False, False)
    assert unlinked.cloud_endpoint == "http://127.0.0.1:8000"

    waiting = CloudLinkStatus.from_result(
        {"phase": "awaiting_local_confirmation", "tenant_id": TENANT}
    )
    assert (waiting.can_begin, waiting.can_confirm, waiting.can_unlink) == (False, True, False)

    linked = CloudLinkStatus.from_result(
        {"phase": "linked", "node_id": "n", "last_check_in": "2026-09-20T12:06:00Z"}
    )
    assert (linked.can_begin, linked.can_confirm, linked.can_unlink) == (False, False, True)
    assert "Linked" in linked.summary
    # Shown in this computer's time, not as the raw UTC string.
    assert local_time("2026-09-20T12:06:00Z") in linked.summary
    assert "2026-09-20T12:06:00Z" not in linked.summary


def test_unknown_phase_offers_no_actions():
    status = CloudLinkStatus.from_result({"phase": "something_new"})
    assert (status.can_begin, status.can_confirm, status.can_unlink) == (False, False, False)


def test_a_cloud_that_is_not_configured_is_its_own_state_with_a_plain_explanation():
    status = CloudLinkStatus.from_result(
        {"phase": "unlinked", "cloud_configured": False, "cloud_endpoint": None}
    )

    assert status.cloud_configured is False
    assert (status.can_begin, status.can_confirm, status.can_unlink) == (False, False, False)
    assert "not set up" in status.summary
    assert "not configured" in status.cloud_description.lower()
    for text in (status.summary, status.cloud_description):
        assert "NW_CLOUD" not in text
        assert "environment" not in text.lower()


def test_an_older_backend_without_the_configured_flag_is_read_from_its_endpoint():
    status = CloudLinkStatus.from_result(
        {"phase": "unlinked", "cloud_endpoint": "https://cloud.example.com"}
    )

    assert status.cloud_configured is True
    assert status.can_begin is True
    assert status.cloud_description == "", "the cloud's address is not shown"


def test_an_expired_enrollment_asks_for_a_new_code_instead_of_finishing_it():
    status = CloudLinkStatus.from_result(
        {
            "phase": "awaiting_local_confirmation",
            "pending_expired": True,
            "error": "enrollment_expired",
            "cloud_configured": True,
            "cloud_endpoint": "https://cloud.example.com",
        }
    )

    assert status.pending_expired is True
    assert (status.can_begin, status.can_confirm, status.can_unlink) == (True, False, False)
    assert "new enrollment code" in status.summary


@pytest.mark.parametrize(
    "message",
    [
        "unsafe or invalid cloud configuration: the local development cloud URL "
        "http://127.0.0.1:8000 needs the backend started with "
        "NW_CLOUD_DEV_ALLOW_LOOPBACK_HTTP=1",
        "cloud linking is not configured; set NW_CLOUD_ENDPOINT",
    ],
)
def test_backend_errors_never_show_internal_environment_variable_instructions(message):
    text = operator_error(message)

    assert "NW_CLOUD" not in text
    assert "not set up" in text


def test_ordinary_backend_errors_are_shown_unchanged():
    assert operator_error("cloud request failed: HTTP 503") == "cloud request failed: HTTP 503"


def test_a_refused_enrollment_code_tells_the_operator_what_to_do() -> None:
    text = operator_error("cloud.begin failed: cloud request failed: HTTP 404 Not Found")
    assert "HTTP" not in text
    assert "new enrollment code" in text


COLOMBO = timezone(timedelta(hours=5, minutes=30), "+0530")
TOKYO_NAMED = timezone(timedelta(hours=9), "JST")
WINDOWS_NAMED = timezone(timedelta(hours=5, minutes=30), "Sri Lanka Standard Time")


def test_cloud_times_are_shown_in_local_time_with_the_zone():
    assert local_time("2026-10-25T12:06:00Z", local_zone=TOKYO_NAMED) == "2026-10-25 21:06 JST"
    assert local_time("2026-10-25T12:06:00+00:00", local_zone=COLOMBO) == "2026-10-25 17:36 +0530"
    # Windows' long zone names become an offset.
    assert (
        local_time("2026-10-25T23:50:00Z", local_zone=WINDOWS_NAMED) == "2026-10-26 05:20 UTC+05:30"
    )


def test_text_that_is_not_a_cloud_time_is_shown_unchanged():
    assert local_time("now") == "now"
    assert local_time("2026-10-25T12:06:00") == "2026-10-25T12:06:00"
    assert local_time(None) == ""


def test_the_clock_warning_and_offset_are_read_from_the_status():
    warning = "This computer's clock is 5 h 30 min ahead of NeuroWatch Cloud."
    status = CloudLinkStatus.from_result(
        {"phase": "linked", "clock_offset_sec": -19800, "clock_warning": warning}
    )
    assert status.clock_warning == warning
    assert status.clock_offset_sec == -19800
    assert clock_warning({"clock_warning": warning}) == warning
    assert clock_warning({"clock_warning": ""}) is None
    assert clock_warning(None) is None
    older = CloudLinkStatus.from_result({"phase": "linked", "clock_offset_sec": True})
    assert (older.clock_warning, older.clock_offset_sec) == (None, None)


@pytest.mark.parametrize(
    "message",
    [
        "cloud.begin failed: invalid params: unsafe or invalid cloud configuration: the "
        "enrollment code has expired (codes last five minutes): create a new one",
        # Backends before the cloud clock said only this.
        "cloud.begin failed: unsafe or invalid cloud configuration: cloud timestamp has expired",
    ],
)
def test_an_expired_code_error_mentions_the_clock_and_time_zone(message):
    text = operator_error(message)
    assert "expired" in text
    assert "time zone" in text
    assert "invalid cloud configuration" not in text


# ── The recorder's fingerprint and approved devices ───────────────────────

FINGERPRINT = "ABCDE-FGHJK-MNPQR-STVWX"


def test_status_carries_the_fingerprint_and_the_devices_summary():
    status = CloudLinkStatus.from_result(
        {
            "phase": "linked",
            "fingerprint": FINGERPRINT,
            "devices": {"count": 3, "owners": 1, "problem": None},
        }
    )
    assert status.fingerprint == FINGERPRINT
    assert status.devices == DevicesSummary(count=3, owners=1, problem=None)
    assert status.devices.text == "3 approved devices (1 owner)"
    assert status.devices.problem_text is None

    older = CloudLinkStatus.from_result({"phase": "linked"})
    assert older.fingerprint is None and older.devices is None, "an older backend"

    odd = CloudLinkStatus.from_result(
        {"phase": "linked", "fingerprint": 5, "devices": {"count": "2", "owners": True}}
    )
    assert odd.fingerprint is None
    assert odd.devices == DevicesSummary(count=0, owners=0, problem=None)
    assert DevicesSummary(count=1, owners=2).text == "1 approved device (2 owners)"


@pytest.mark.parametrize("problem", ["rolled_back", "damaged", "unavailable"])
def test_a_list_problem_explains_what_is_paused_and_how_to_recover(problem):
    text = list_problem_text(problem)
    assert text is not None
    for words in ("settings", "camera management", "event", "plugin", "paused", "reset"):
        assert words in text
    assert "paired again" in text
    assert DevicesSummary(count=1, problem=problem).text.endswith("the list needs a reset")
    assert list_problem_text(None) is None
    assert "some new state" in (list_problem_text("some_new_state") or "")


def test_the_suggested_pairing_role():
    assert default_pairing_role(0) == "owner"
    assert default_pairing_role(1) == "viewer"
    assert default_pairing_role(3) == "viewer"


def test_role_and_kind_labels():
    assert [role_label(r) for r in DEVICE_ROLES] == ["Owner", "Admin", "Viewer"]
    assert role_label(None) == "—"
    assert [kind_label(k) for k in PAIRING_KINDS] == ["Browser", "Phone"]
    assert kind_label("recovery") == "Recovery key"
    assert kind_label("mcp") == "AI assistant"
    assert kind_label("new_kind") == "New kind"


def test_the_device_list_from_the_recorder():
    listed = DeviceList.from_result(
        {
            "fingerprint": FINGERPRINT,
            "list": "LIST",
            "seq": 4,
            "problem": None,
            "pairing": {"role": "viewer", "kind": "phone", "failures": 1},
            "devices": [
                {
                    "device_id": "dev-1",
                    "pub": "AAAA",
                    "kind": "browser",
                    "role": "owner",
                    "user_id": "ann",
                    "label": "Office laptop",
                    "added_at": 1_766_150_000,
                    "added_by": {"origin": "local", "device_id": None, "user_id": None},
                    "expires_at": 1_766_160_000,
                    "expired": False,
                },
                {
                    "device_id": "dev-2",
                    "kind": "phone",
                    "role": "owner",
                    "user_id": "bob",
                    "expires_at": 1_766_000_000,
                    "expired": True,
                },
                {"device_id": "dev-3", "kind": "recovery", "role": None, "user_id": "ann"},
                {"device_id": "dev-4", "kind": "browser", "role": "admin", "revoked": True},
                {"kind": "browser"},
                "not a device",
            ],
        }
    )
    assert listed.fingerprint == FINGERPRINT
    assert listed.pairing == {"role": "viewer", "kind": "phone", "failures": 1}
    assert [d.device_id for d in listed.devices] == ["dev-1", "dev-2", "dev-3", "dev-4"]
    assert [d.status for d in listed.devices] == ["active", "expired", "active", "revoked"]
    assert listed.active_owners == 1, "an expired owner does not count"
    first, second, recovery, revoked = listed.devices
    assert first.name == "Office laptop" and second.name == "Phone"
    assert first.added_by == "local"
    assert first.can_change_role and not second.can_change_role
    assert not recovery.can_change_role and not revoked.can_change_role

    assert first.added_text(local_zone=UTC) == "added 2025-12-19 13:13 UTC at the recorder"
    assert second.added_text() == "", "nothing known"
    assert ApprovedDevice("d", added_by="device").added_text() == "added from the web portal"
    assert first.status_text(local_zone=UTC) == "active, expires 2025-12-19 16:00 UTC"
    assert second.status_text(local_zone=UTC) == "expired 2025-12-17 19:33 UTC"
    assert recovery.status_text() == "active, never expires"
    assert revoked.status_text() == "revoked"
    assert unix_time(None) == ""

    assert DeviceList.from_result(None) == DeviceList()
    assert DeviceList.from_result({"devices": "x"}).devices == ()


def test_an_ai_assistant_on_the_device_list():
    listed = DeviceList.from_result(
        {
            "devices": [
                {
                    "device_id": "dev-9",
                    "kind": "mcp",
                    "role": "admin",
                    "user_id": "ann",
                    "label": "Kitchen assistant",
                    "expires_at": 1_766_160_000,
                    "first_added_at": 1_766_150_000,
                    "policy": {
                        "v": 1,
                        "methods": ["camera.list", "events.list", "events.thumbnail"],
                        "allow_pictures": True,
                        "camera_ids": ["front"],
                    },
                },
                {"device_id": "dev-10", "kind": "mcp", "role": "viewer", "policy": "bad"},
            ]
        }
    )
    assistant, broken = listed.devices
    assert assistant.name == "Kitchen assistant"
    assert kind_label(assistant.kind) == "AI assistant"
    assert assistant.first_added_at == 1_766_150_000
    assert assistant.policy_text() == "3 kinds of request, pictures, 1 camera"
    assert not assistant.can_change_role, "an assistant keeps its role"
    assert broken.policy is None and broken.policy_text() == ""
    every = ApprovedDevice(
        "d",
        kind="mcp",
        policy={"methods": ["camera.list"], "allow_pictures": False, "camera_ids": None},
    )
    assert every.policy_text() == "1 kind of request, no pictures, every camera"
    assert ApprovedDevice("b", kind="browser", policy={"methods": []}).policy_text() == ""


def test_a_pairing_code_from_the_recorder():
    code = PairingCode.from_result(
        {
            "code": "ABCD-EFGH-JKMN-PQRS",
            "qr_url": "https://neurowatch.app/pair#v=2",
            "qr_svg": "<svg/>",
            "qr_terminal": "██",
            "role": "admin",
            "kind": "phone",
            "expires_in_secs": 600,
            "fingerprint": FINGERPRINT,
        }
    )
    assert code is not None
    assert (code.code, code.role, code.kind, code.fingerprint) == (
        "ABCD-EFGH-JKMN-PQRS",
        "admin",
        "phone",
        FINGERPRINT,
    )
    assert code.terminal == "██" and code.svg == "<svg/>"
    assert code.expiry_text == "Valid for 10 minutes, for one device"
    assert PairingCode.from_result({"code": "X", "expires_in_secs": 60}).expiry_text.startswith(
        "Valid for 1 minute,"
    )
    assert PairingCode.from_result({"code": "X"}).expires_in_s == 600
    assert PairingCode.from_result({"qr_svg": "<svg/>"}) is None
    assert PairingCode.from_result(None) is None


@pytest.mark.parametrize(
    ("error", "text"),
    [
        (
            RuntimeError(
                "invalid params: unsafe or invalid cloud configuration: the approved device "
                "list is damaged; reset it first"
            ),
            "The approved device list is damaged; reset it first",
        ),
        (
            RuntimeError("cloud operation is not permitted in the current state"),
            "This recorder is not linked to NeuroWatch Cloud; link it first.",
        ),
        (RuntimeError("cloud linking is not configured; set NW_CLOUD_ENDPOINT"), "not set up"),
        (RuntimeError(""), "Unknown error"),
    ],
)
def test_device_errors_in_plain_words(error, text):
    assert text in device_error(error)
    assert "NW_CLOUD" not in device_error(error)


def test_a_recorder_without_device_methods():
    from neurowatch.ipc.sync_client import IpcError

    assert "does not offer approved devices" in device_error(IpcError(-32601, "Method not found"))
