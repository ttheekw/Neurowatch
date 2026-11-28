"""Plugin connection failures remain visible until recovery or deliberate disablement."""

from __future__ import annotations

from neurowatch.models.plugins import (
    PluginBinding,
    PluginConnectionNotice,
    PluginsConfig,
    PluginServer,
    ServerStatus,
    connection_notices,
)


def test_connection_failure_retry_and_recovery() -> None:
    config = PluginsConfig(servers=[PluginServer("motion", "unix:/motion")])
    notices = connection_notices(config, {"motion": ServerStatus("motion", "connecting")})
    assert notices == []
    notices = connection_notices(config, {"motion": ServerStatus("motion", "connected")}, notices)
    assert notices == [PluginConnectionNotice("motion", "motion connected.", "success")]
    notices = connection_notices(
        config,
        {"motion": ServerStatus("motion", "error", "The plugin closed the session")},
        notices,
    )
    assert notices[0].tone == "error"
    assert "disconnected" in notices[0].text
    assert "The plugin closed the session" in notices[0].text
    retry = connection_notices(config, {"motion": ServerStatus("motion", "connecting")}, notices)
    assert retry == notices
    recovered = connection_notices(config, {"motion": ServerStatus("motion", "connected")}, retry)
    assert recovered == [PluginConnectionNotice("motion", "motion reconnected.", "success")]
    assert (
        connection_notices(config, {"motion": ServerStatus("motion", "connected")}, recovered)
        == recovered
    )


def test_initial_failure_disable_removal_and_approval() -> None:
    config = PluginsConfig(servers=[PluginServer("motion", "unix:/motion")])
    status = {"motion": ServerStatus("motion", "error", "Connection refused")}
    notices = connection_notices(config, status)
    assert "unavailable" in notices[0].text and "Connection refused" in notices[0].text
    assert connection_notices(config.with_server_enabled("motion", False), status, notices) == []
    assert connection_notices(config.without_server("motion"), status, notices) == []
    assert (
        connection_notices(config, {"motion": ServerStatus("motion", "pending_approval")}, notices)
        == []
    )


def test_a_retry_seen_between_polls_reports_connection_loss() -> None:
    config = PluginsConfig(servers=[PluginServer("motion", "unix:/motion")])
    connected = connection_notices(config, {"motion": ServerStatus("motion", "connected")})
    retry = connection_notices(config, {"motion": ServerStatus("motion", "authorizing")}, connected)
    assert retry[0].tone == "error" and "disconnected" in retry[0].text


def test_plugins_page_displays_connection_changes_and_status_read_failures(qtbot) -> None:
    from neurowatch.dialogs.plugin_dialogs import Snapshot
    from neurowatch.widgets.plugins_view import PluginsView

    view = PluginsView(None, rpc=lambda *_: None)
    qtbot.addWidget(view)
    view._on_loaded(
        Snapshot(
            PluginsConfig(servers=[PluginServer("motion", "unix:/motion")]),
            [],
            {"motion": ServerStatus("motion", "connected")},
        )
    )
    assert view.connection_messages["motion"].text() == "motion connected."
    view._on_status({"motion": ServerStatus("motion", "error", "Connection refused")})
    assert "Connection refused" in view.connection_messages["motion"].text()
    view._on_status(RuntimeError("Recorder offline"))
    assert "Recorder offline" in view.connection_problem.text()
    assert "Connection refused" in view.connection_messages["motion"].text()
    view._on_status({"motion": ServerStatus("motion", "connected")})
    assert view.connection_messages["motion"].text() == "motion reconnected."
    assert view.connection_problem.isHidden()
    view._on_loaded(
        Snapshot(
            view._snapshot.config.with_server_enabled("motion", False),
            [],
            {"motion": ServerStatus("motion", "connected")},
        )
    )
    assert view.connection_messages == {}


def test_many_plugin_messages_leave_room_for_the_selected_page(qtbot) -> None:
    from neurowatch.dialogs.plugin_dialogs import Snapshot
    from neurowatch.widgets.plugins_view import PluginsView

    view = PluginsView(None, rpc=lambda *_: None)
    qtbot.addWidget(view)
    servers = [PluginServer(f"plugin{i}", "unix:/test") for i in range(32)]
    view._on_loaded(
        Snapshot(
            PluginsConfig(servers=servers),
            [],
            {server.id: ServerStatus(server.id, "connected") for server in servers},
        )
    )
    view.resize(1100, 700)
    view.show()
    assert view.height() <= 700
    assert view.pages.height() >= 300


def _hosted_server() -> PluginServer:
    return PluginServer(
        "hosted.nw.counter",
        "quic:v1.example.test:443",
        managed={"service": "nw.counter", "instance": "v1.example.test"},
    )


def test_a_hosted_plugin_never_asks_the_customer_to_run_it() -> None:
    from neurowatch.models.plugins import HOSTED_TEXT, parse_status, server_text

    server = _hosted_server()
    for reason, words in HOSTED_TEXT.items():
        status = ServerStatus(server.id, "error", "Connection refused", hosted=reason)
        text, tone = server_text(server, status)
        assert text == words
        assert "Is the plugin running" not in text and "keeps trying" not in text
        assert tone in ("info", "warning")
    assert HOSTED_TEXT["waiting"] == "Waiting for NeuroWatch Cloud"
    assert HOSTED_TEXT["portal_unreachable"] == (
        "NeuroWatch Cloud can't be reached. Retrying; we're on it"
    )
    assert HOSTED_TEXT["instance"] == "Being set up on NeuroWatch's side; we're on it"
    # An ordinary plugin keeps its wording, and a hosted one that connected says so.
    plain = ServerStatus("motion", "error", "Connection refused")
    assert "Is the plugin running?" in server_text(PluginServer("motion", "unix:/m"), plain)[0]
    assert server_text(server, ServerStatus(server.id, "connected"))[1] == "success"
    # The backend's reason is read from plugins.status.
    parsed = parse_status(
        {"plugins": [{"id": server.id, "state": "error", "hosted": "portal_unreachable"}]}
    )
    assert parsed[server.id].hosted == "portal_unreachable"
    assert parse_status({"plugins": [{"id": "m", "state": "error"}]})["m"].hosted == ""


def test_a_hosted_plugin_that_cannot_be_reached_is_a_calm_note_not_an_error() -> None:
    config = PluginsConfig(servers=[_hosted_server()])
    status = {
        "hosted.nw.counter": ServerStatus(
            "hosted.nw.counter", "error", "Connection refused", hosted="instance"
        )
    }
    notices = connection_notices(config, status)
    assert len(notices) == 1
    assert notices[0].tone == "warning"
    assert "we're on it" in notices[0].text
    assert "keeps trying" not in notices[0].text
    # It stays one note as it retries, and recovers like any other plugin.
    again = connection_notices(config, status, notices)
    assert again == notices
    up = {"hosted.nw.counter": ServerStatus("hosted.nw.counter", "connected")}
    assert connection_notices(config, up, again)[0].tone == "success"


def _pool_config() -> PluginsConfig:

    managed = {"service": "nw.counter", "instance": "pool", "label": "Vehicle counting"}
    return PluginsConfig(
        servers=[
            PluginServer("hosted.nw.counter", "quic:a:443", managed=managed),
            PluginServer("hosted.nw.counter.1", "quic:b:443", managed=managed),
            PluginServer("motion", "unix:/motion"),
        ],
        bindings=[
            PluginBinding("hosted.nw.counter", "cam-1"),
            PluginBinding("hosted.nw.counter.1", "cam-2", config={"lane": 3}),
        ],
    )


def test_a_pools_parts_are_one_plugin_with_all_their_cameras() -> None:
    config = _pool_config()
    assert [s.id for s in config.shown_servers()] == ["hosted.nw.counter", "motion"]
    assert {b.camera_id for b in config.bindings_of("hosted.nw.counter")} == {"cam-1", "cam-2"}
    moved = config.binding("hosted.nw.counter", "cam-2")
    assert moved is not None and moved.server == "hosted.nw.counter.1"
    # An ordinary plugin is never taken for a part, even with a numeric tail.
    odd = PluginsConfig(servers=[PluginServer("hosted.x.1", "unix:/x")])
    assert odd.primary_of("hosted.x.1") == "hosted.x.1"
    # Changing a part's camera replaces that camera's own binding.
    changed = config.with_binding(PluginBinding("hosted.nw.counter.1", "cam-2", config={"lane": 4}))
    assert len(changed.bindings) == 2


def test_a_pools_status_is_the_worst_of_its_parts() -> None:
    from neurowatch.models.plugins import group_status

    config = _pool_config()
    status = {
        "hosted.nw.counter": ServerStatus("hosted.nw.counter", "connected"),
        "hosted.nw.counter.1": ServerStatus(
            "hosted.nw.counter.1", "error", "refused", hosted="instance"
        ),
    }
    grouped = group_status(config, status)
    assert grouped["hosted.nw.counter"].state == "error"
    assert grouped["hosted.nw.counter"].hosted == "instance"
    notices = connection_notices(config, grouped)
    assert len(notices) == 1 and "Vehicle counting" in notices[0].text
    assert "we're on it" in notices[0].text
    # Everything connected: connected, and nothing changes for other plugins.
    status["hosted.nw.counter.1"] = ServerStatus("hosted.nw.counter.1", "connected")
    assert group_status(config, status)["hosted.nw.counter"].state == "connected"
    assert group_status(PluginsConfig([PluginServer("m", "unix:/m")]), {}) == {}
