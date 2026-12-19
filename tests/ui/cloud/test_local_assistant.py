"""The AI assistant on this computer: its settings, its device on the
recorder, and ``neurowatch mcp enable|disable|status|policy``."""

from __future__ import annotations

import base64
import io
import json
import os
import re
import stat
from pathlib import Path

import pytest
from assistant_fakes import FakeRecorder

from neurowatch import headless
from neurowatch.cloud import local_assistant
from neurowatch.cloud.local_assistant import (
    ASSISTANT_METHODS,
    PICTURE_METHODS,
    AssistantError,
    AssistantPolicy,
    AssistantStore,
    disable,
    ed25519_public_key,
    enable,
    read_status,
    set_policy,
)

ROOT = Path(__file__).resolve().parents[3]


@pytest.fixture
def store(tmp_path) -> AssistantStore:
    return AssistantStore(tmp_path / "state" / "local-assistant.json")


def _cli(argv, recorder, store, monkeypatch) -> tuple[int, str]:
    monkeypatch.setattr(headless, "client_rpc", lambda _endpoint: recorder)
    monkeypatch.setattr("neurowatch.cloud.mcp_cli.AssistantStore", lambda: store)
    out = io.StringIO()
    code = headless.main(argv, out=out)
    # Drop the time stamps.
    return code, "\n".join(line[21:] for line in out.getvalue().splitlines())


# -- the recorder's lists --------------------------------------------------------


def test_the_method_list_is_the_recorders():
    rust = (ROOT / "crates/nw-backend/src/cloud/mcp_policy.rs").read_text()
    block = rust[rust.index("pub const ASSISTANT_METHODS") :]
    block = block[: block.index("];")]
    assert tuple(re.findall(r'"([a-z_.]+)"', block)) == ASSISTANT_METHODS
    pictures = rust[rust.index("pub const PICTURE_METHODS") :]
    pictures = pictures[: pictures.index(";")]
    assert tuple(re.findall(r'"([a-z_.]+)"', pictures)) == PICTURE_METHODS


def test_the_device_key_is_a_real_ed25519_key():
    # RFC 8032, section 7.1, tests 1 and 2.
    vectors = {
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60": (
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        ),
        "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb": (
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
        ),
    }
    for seed, public in vectors.items():
        assert ed25519_public_key(bytes.fromhex(seed)).hex() == public
    first, second = local_assistant.new_device_key(), local_assistant.new_device_key()
    assert first != second
    assert len(base64.urlsafe_b64decode(first + "=")) == 32


# -- the policy ------------------------------------------------------------------


def test_policy_presets_and_the_recorders_format():
    view = AssistantPolicy.preset("view")
    assert view.to_wire() == {
        "v": 1,
        "methods": ["alerts.get", "camera.list", "events.get", "events.list"],
        "allow_pictures": False,
        "camera_ids": None,
    }
    assert view.access == "view"
    manage = AssistantPolicy.preset("manage", pictures=True, camera_ids=["cam-2", "cam-1"])
    assert manage.methods == frozenset(ASSISTANT_METHODS)
    assert manage.camera_ids == ("cam-1", "cam-2")
    assert manage.access == "manage"
    assert AssistantPolicy.from_wire(manage.to_wire()) == manage
    assert "2 cameras" in manage.describe()
    custom = AssistantPolicy(frozenset({"camera.list", "camera.update"}), False, None)
    assert custom.access == "custom"
    assert custom.with_changes(pictures=True).methods == custom.methods | set(PICTURE_METHODS)
    for bad in (
        {"v": 2, "methods": [], "allow_pictures": False, "camera_ids": None},
        {"v": 1, "methods": ["config.set"], "allow_pictures": False, "camera_ids": None},
        {"v": 1, "methods": [], "allow_pictures": False},
    ):
        with pytest.raises(AssistantError):
            AssistantPolicy.from_wire(bad)
    with pytest.raises(AssistantError):
        AssistantPolicy.preset("view", camera_ids=["../etc"])


def test_without_pictures_no_picture_tool_is_allowed():
    policy = AssistantPolicy(frozenset({"camera.snapshot"}), False, None)
    assert not policy.allows("camera.snapshot")
    assert AssistantPolicy.preset("view", pictures=True).allows("camera.snapshot")


# -- the settings file -----------------------------------------------------------


def test_off_by_default_and_the_settings_file_is_owner_only(store):
    assert not store.load().enabled
    recorder = FakeRecorder()
    enable(recorder, store)
    saved = json.loads(store.path.read_text())
    assert saved["enabled"] is True and saved["device_id"]
    assert set(saved) == {
        "v",
        "enabled",
        "device_id",
        "label",
        "policy",
        "expires_at",
        "revoke_pending",
    }
    if os.name != "nt":
        assert stat.S_IMODE(store.path.stat().st_mode) == 0o600
        assert stat.S_IMODE(store.path.parent.stat().st_mode) == 0o700
    assert not list(store.path.parent.glob(".local-assistant-*")), "no temporary file is left"


@pytest.mark.parametrize(
    "text",
    [
        "{",
        "[]",
        '{"v": 1, "enabled": true, "device_id": "X"}',
        '{"v": 9, "enabled": true}',
        "x" * 100_000,
    ],
)
def test_a_damaged_settings_file_means_off(store, text):
    store.path.parent.mkdir(parents=True)
    store.path.write_text(text)
    state = store.load()
    assert not state.enabled and state.problem


def test_the_default_settings_file_is_in_this_users_state_folder(monkeypatch, tmp_path):
    monkeypatch.setenv("XDG_STATE_HOME", str(tmp_path))
    if os.name != "nt":
        assert AssistantStore().path == tmp_path / "neurowatch" / "local-assistant.json"


# -- enable, disable, policy -----------------------------------------------------


def test_enabling_approves_a_limited_assistant_device(store):
    recorder = FakeRecorder()
    state = enable(recorder, store)
    (call,) = [p for m, p in recorder.calls if m == "cloud.devices.add_assistant"]
    assert call["role"] == "admin"
    assert call["expires_in_days"] == 30
    assert call["policy"] == AssistantPolicy.preset("view").to_wire()
    assert call["label"].startswith("Assistant on ")
    assert set(call) == {"pub", "label", "policy", "expires_in_days", "role"}
    assert state.device_id in recorder.devices
    # Again: the approved device is kept, nothing new is added.
    enable(recorder, store)
    assert recorder.methods().count("cloud.devices.add_assistant") == 1


def test_enabling_with_another_policy_changes_it_on_the_recorder(store):
    recorder = FakeRecorder()
    enable(recorder, store)
    wider = AssistantPolicy.preset("manage")
    enable(recorder, store, policy=wider)
    (device,) = recorder.devices.values()
    assert device["policy"] == wider.to_wire()
    assert "cloud.devices.set_policy" in recorder.methods()


def test_renewing_or_an_expired_device_replaces_it_with_a_new_one(store):
    recorder = FakeRecorder()
    first = enable(recorder, store).device_id
    second = enable(recorder, store, renew=True).device_id
    assert second != first
    assert list(recorder.devices) == [second], "the old device is removed"
    recorder.devices[second]["expires_at"] = 1
    third = enable(recorder, store).device_id
    assert third not in (first, second)
    assert list(recorder.devices) == [third]


def test_an_unlinked_recorder_is_refused_with_a_clear_message(store):
    recorder = FakeRecorder(linked=False)
    with pytest.raises(AssistantError, match="not linked to NeuroWatch Cloud"):
        enable(recorder, store)
    assert not store.load().enabled
    assert recorder.methods() == ["cloud.status"]


def test_disabling_turns_it_off_here_first_then_removes_the_device(store):
    recorder = FakeRecorder()
    enable(recorder, store)
    recorder.offline = True
    with pytest.raises(AssistantError, match="could not remove"):
        disable(recorder, store)
    state = store.load()
    assert not state.enabled and not state.device_id
    assert len(state.revoke_pending) == 1
    recorder.offline = False
    disable(recorder, store)
    assert store.load().revoke_pending == ()
    assert recorder.devices == {}


def test_a_device_gone_with_an_unlink_needs_no_removal(store):
    recorder = FakeRecorder()
    enable(recorder, store)
    recorder.linked = False
    disable(recorder, store)
    assert store.load().revoke_pending == ()


def test_the_policy_is_kept_for_later_while_off(store):
    recorder = FakeRecorder()
    set_policy(recorder, store, AssistantPolicy.preset("manage", pictures=True))
    assert recorder.calls == []
    enable(recorder, store)
    (device,) = recorder.devices.values()
    assert device["policy"]["allow_pictures"] is True


def test_status_says_what_the_recorder_says(store):
    recorder = FakeRecorder()
    assert read_status(recorder, store).lines()[0].startswith("Local assistant server: off")
    enable(recorder, store)
    status = read_status(recorder, store)
    assert status.device_state == "active" and status.serving
    recorder.devices.clear()
    assert read_status(recorder, store).device_state == "missing"
    recorder.linked = False
    lines = read_status(recorder, store).lines()
    assert any("not linked" in line for line in lines)


# -- the command line ------------------------------------------------------------


def test_cli_enable_status_policy_disable(store, monkeypatch):
    recorder = FakeRecorder()
    code, text = _cli(["mcp", "status"], recorder, store, monkeypatch)
    assert code == 0
    assert "Local assistant server: off" in text and "neurowatch mcp enable" in text

    code, text = _cli(
        ["mcp", "enable", "--access", "manage", "--days", "7", "--name", "Desk AI"],
        recorder,
        store,
        monkeypatch,
    )
    assert code == 0, text
    assert "Local assistant server: on" in text
    assert "command: neurowatch mcp" in text
    (device,) = recorder.devices.values()
    assert device["label"] == "Desk AI"
    assert device["expires_at"] == 1_766_200_000 + 7 * 86_400
    assert device["policy"] == AssistantPolicy.preset("manage").to_wire()

    code, text = _cli(["mcp", "status"], recorder, store, monkeypatch)
    assert "Local assistant server: on" in text
    assert "Assistant: Desk AI" in text
    assert "Recorder: approved until" in text

    code, text = _cli(
        ["mcp", "policy", "--pictures", "--camera", "cam-1"], recorder, store, monkeypatch
    )
    assert code == 0, text
    assert device["policy"]["allow_pictures"] is True
    assert device["policy"]["camera_ids"] == ["cam-1"]
    assert "1 camera (cam-1)" in text
    code, text = _cli(["mcp", "policy"], recorder, store, monkeypatch)
    assert code == 0 and "event pictures and snapshots" in text

    code, text = _cli(["mcp", "disable"], recorder, store, monkeypatch)
    assert code == 0 and "off" in text
    assert recorder.devices == {}
    assert not store.load().enabled


def test_cli_refusals_and_bad_input(store, monkeypatch, capsys):
    code, text = _cli(["mcp", "enable"], FakeRecorder(linked=False), store, monkeypatch)
    assert code == 1 and "not linked to NeuroWatch Cloud" in text
    code, text = _cli(["mcp", "enable", "--days", "31"], FakeRecorder(), store, monkeypatch)
    assert code == 1 and "1 to 30 days" in text
    with pytest.raises(SystemExit):
        _cli(["mcp", "enable", "--access", "everything"], FakeRecorder(), store, monkeypatch)
    with pytest.raises(SystemExit):
        _cli(
            ["mcp", "policy", "--camera", "a", "--all-cameras"], FakeRecorder(), store, monkeypatch
        )
    assert not store.load().enabled


def test_every_command_still_parses_next_to_mcp():
    parse = headless._parser().parse_args
    assert parse(["mcp"]).mcp_command is None
    assert parse(["mcp", "serve"]).mcp_command == "serve"
    assert parse(["mcp", "enable", "--no-pictures"]).pictures is False
    assert parse(["cloud", "devices"]).cloud_command == "devices"
    assert parse(["status"]).command == "status"


def test_a_policy_changed_elsewhere_is_kept_when_nothing_else_is_asked(store, monkeypatch):
    recorder = FakeRecorder()
    enable(recorder, store, policy=AssistantPolicy.preset("manage"))
    (device,) = recorder.devices.values()
    narrowed = AssistantPolicy(frozenset({"camera.list"}), False, None).to_wire()
    device["policy"] = narrowed  # e.g. narrowed from an approved browser
    enable(recorder, store)
    assert device["policy"] == narrowed
    assert "cloud.devices.set_policy" not in recorder.methods()
    # An option changes the recorder's policy, not the one kept here.
    code, _text = _cli(["mcp", "policy", "--pictures"], recorder, store, monkeypatch)
    assert code == 0
    assert device["policy"]["methods"] == sorted(["camera.list", *PICTURE_METHODS])
