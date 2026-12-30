"""R5: the cloud misbehaves while recording runs.

A recorder is linked (the real enrollment flow) to a fake cloud (``nwcore/fakecloud.py``).
In turn the cloud answers 401 to a few requests, has its clock three minutes ahead and
then behind, refuses the inventory (422), answers 500, hangs past the node's timeouts,
closes the socket, offers a list of operations without one the recorder uses, and stops
listening. Each time:

* recording is uninterrupted: the same backend process, every camera still ``recording``,
  its newest file written to in the last seconds, and (at the end) no gap above 2 s;
* the link is back within 60 s of the cloud behaving (connected, inventory accepted);
* ``link_refused`` is raised only by the one thing that means it: a 4401 close.
"""

from __future__ import annotations

import time

from nwcore import fakecloud, recordings
from nwcore.fakecloud import abort, close, hang, status
from nwcore.harness import IDS, Harness
from nwcore.sandbox import camera_entry, wait_for


def test_r5_recording_and_the_link_survive_a_misbehaving_cloud(
    make_sandbox, make_camera, fake_cloud, record_property
):
    cloud = fake_cloud
    box = make_sandbox(
        extra_env={"NW_CLOUD_ENDPOINT": cloud.url, "NW_CLOUD_DEV_ALLOW_LOOPBACK_HTTP": "1"}
    )
    cams = [make_camera(box, f"x{i}") for i in range(2)]
    box.write_config([camera_entry(i, i, c.url) for i, c in zip(IDS, cams, strict=True)])
    backend = box.start()
    pid = box.rpc("system.status")["pid"]
    wait_for("both cameras recording", lambda: recordings.recording(box, IDS), 60)

    linked = box.rpc(
        "cloud.begin",
        {"enrollment_code": cloud.enrollment_code, "display_label": "core test"},
        timeout=60,
    )
    assert linked["phase"] == "linked", linked
    h = Harness(box, cloud, pid)
    started = time.monotonic()
    wait_for(
        "connected with an inventory accepted",
        lambda: cloud.last_ok("inventory_snapshot") and h._connected(),
        90,
        1,
    )
    record_property("first_inventory_after_link_s", round(time.monotonic() - started, 1))
    h.recording_unbroken("after linking")
    results: dict[str, float] = {}

    def phase(label: str, begin, hold_s: float, end=None) -> None:
        begin()
        h.hold(hold_s, label)
        cloud.clear()
        if end:
            end()
        results[label] = h.link_back(label, time.monotonic())
        record_property(f"back_after_{label}_s", round(results[label], 1))

    # A refused request costs that request, never the connection.
    before = h.connections()
    cloud.rule("*", status(401, {"detail": "refused"}), times=3)
    h.hold(15, "401")
    cloud.clear()
    assert h.connections() == before, "a 401 on one request made the recorder reconnect"
    assert len(cloud.seen("answer", status=401)) == 3
    h.link_back("401", time.monotonic())

    # The cloud's clock three minutes ahead, then three minutes behind.
    for label, skew in (("clock+3min", 180), ("clock-3min", -180)):
        stepped = time.monotonic()
        cloud.set_skew(skew)
        h.hold(25, label)
        assert cloud.seen("answer", status=409, since=stepped) or cloud.seen(
            "answer", status=201, since=stepped
        ), "the step was never noticed"
        good = [
            s
            for s in cloud.seen("answer", since=stepped)
            if 200 <= s.status < 300 and s.method not in ("heartbeat",)
        ]
        assert good, f"{label}: nothing was accepted while the clock was off"
        assert box.rpc("cloud.status")["clock_offset_sec"] is not None
    cloud.clear()
    h.link_back("clock restored", time.monotonic())
    assert h.connections() <= before + 3, "a clock step made the recorder reconnect over and over"

    phase(
        "inventory-422",
        lambda: cloud.rule("inventory_snapshot", status(422, {"detail": "fps"}), times=None),
        70,
    )
    assert cloud.seen("answer", "inventory_snapshot", 422), (
        "no inventory was refused: nothing tested"
    )
    phase("500", lambda: cloud.rule("*", status(500, {"detail": "boom"}), times=None), 15)
    phase("hang", lambda: cloud.rule("*", hang(120), times=None), 30)
    phase(
        "close",
        lambda: (cloud.rule("*", close(1011), times=2), cloud.rule("*", abort(), times=2)),
        15,
    )

    def without_diagnostics() -> None:
        cloud.operations = [o for o in fakecloud.ALLOWED_OPERATIONS if o != "diagnostics_report"]
        cloud.drop_connections()

    asked = time.monotonic()
    phase("operation-not-offered", without_diagnostics, 25)
    assert not cloud.seen("request", "diagnostics_report", since=asked) or all(
        s.at < asked + 5 for s in cloud.seen("request", "diagnostics_report", since=asked)
    ), "the recorder asked for an operation the portal does not list"
    assert not cloud.seen("answer", status=404, since=asked), "a 404 unknown_operation was provoked"

    phase("unreachable", cloud.down, 20, end=cloud.up)
    assert h.problems <= {None}, f"link_refused before any 4401: {h.problems}"

    # Only a 4401 close says "refused this node".
    cloud.rule("*", close(4401), times=None)
    wait_for(
        "link_refused after a 4401 close",
        lambda: box.rpc("cloud.status").get("cloud_problem") == "link_refused",
        60,
        1,
    )
    h.recording_unbroken("4401")
    cloud.clear()
    h.link_back("after 4401", time.monotonic())

    # Recording was never interrupted, and nothing restarted the backend.
    assert backend.alive()
    assert "Started again" not in box.log_text()
    for camera_id in IDS:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    for camera_id in IDS:
        files = recordings.camera_files(box, camera_id)
        wait_for(
            f"{camera_id} indexed",
            lambda c=camera_id, f=files: not recordings.unindexed(box, c, f),
            60,
        )
        gaps = recordings.gaps_ms(box.indexed(camera_id))
        record_property(f"{camera_id}_max_gap_ms", max(gaps, default=0))
        assert all(g < 2000 for g in gaps), f"{camera_id}: gaps {gaps}"
