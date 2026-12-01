"""The fake cloud is held to the shared fixtures: what it says must be what the portal says.

These run in seconds and need no recorder. The fixtures are the contract files the recorder
keeps under ``crates/nw-backend/src/cloud/link/fixtures`` (the portal keeps copies; the
workspace's ``integration-check quick`` compares them). The challenge reply and the
enrollment claim parameters are compared key for key; the rest of the fake's answers
(inventory, check-in, coverage, pulls, authenticate) have no fixture and are listed in
``UNCOVERED`` so that stays visible.
"""

from __future__ import annotations

import json
from pathlib import Path

from nwcore.fakecloud import FakeCloud

FIXTURES = Path(__file__).resolve().parents[2] / "crates/nw-backend/src/cloud/link/fixtures"

# Answers the fake gives that no fixture pins down (checked against the portal's source only).
UNCOVERED = {
    "authenticate",
    "metadata_check_in",
    "inventory_snapshot",
    "recording_coverage",
    "thumbnail_demand",
    "config_pull",
    "diagnostics_report",
    "export_pull",
    "event_notice_demand",
    "event_notices",
    "publish_directives",
    "backup_ticket",
    "service_tickets",
    "hosted_health",
    "heartbeat",
    "the WebSocket envelope",
}


def test_the_challenge_reply_has_the_fixtures_shape():
    fixture = json.loads((FIXTURES / "node-auth-v1.json").read_text())["challenge_response"]
    reply = FakeCloud()._challenge("metadata_check_in", "challenge-vector")
    assert set(reply) == set(fixture)
    assert reply["protocol_version"] == fixture["protocol_version"]
    assert reply["audience"] == fixture["audience"]


def test_the_claim_parameters_have_the_fixtures_shape():
    import asyncio

    fixture = json.loads((FIXTURES / "enrollment-v1.json").read_text())
    cloud = FakeCloud()
    written: list[bytes] = []

    class Writer:
        def write(self, data: bytes) -> None:
            written.append(data)

        async def drain(self) -> None:
            pass

    body = json.dumps({"tenant_id": cloud.tenant_id, "transfer_proof": cloud.proof}).encode()
    asyncio.run(
        cloud._http(
            Writer(),
            "POST",  # type: ignore[arg-type]
            f"/v1/node-enrollments/{cloud.enrollment_id}/claim-parameters",
            body,
        )
    )
    reply = json.loads(b"".join(written).split(b"\r\n\r\n", 1)[1])
    # The fixture is the whole enrollment record; the claim parameters are its public part
    # (the node id is the node's own and `extension` is not sent) plus the portal's server_time.
    assert set(reply) == (set(fixture) - {"node_id", "extension"}) | {"server_time"}
    assert reply["audience"] == fixture["audience"] and reply["protocol_version"] == 1


def test_what_the_fixtures_do_not_cover_is_named():
    assert "inventory_snapshot" in UNCOVERED  # a reminder for whoever adds a fixture
