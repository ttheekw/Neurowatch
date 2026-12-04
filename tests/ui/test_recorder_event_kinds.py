"""The recorder-health event kinds appear in every list that carries ``plugin_lagging``."""

from __future__ import annotations

import pytest

from neurowatch.models import alerts, event_sources, events
from neurowatch.widgets import event_icons

NEW_KINDS = {
    "recording_warning": ("Recording problem", "Recording problem over"),
    "archive_failed": ("Archive failing", "Archive working again"),
    "index_failed": (
        "Recording index not written",
        "Recording index written again",
    ),
}
ALL_KINDS = ["plugin_lagging", *NEW_KINDS]


@pytest.mark.parametrize("kind", ALL_KINDS)
def test_kind_is_listed_everywhere(kind: str) -> None:
    assert kind in events.EVENT_LABELS
    assert kind in events.END_LABELS
    assert kind in events.EVENT_COLORS
    assert kind in events.SYSTEM_KINDS
    assert kind not in events.PLAYBACK_KINDS
    assert kind in alerts.KIND_LABELS
    assert kind in {k for k, _n, _g in event_sources._FALLBACK_KINDS}
    assert kind in event_icons._GLYPHS


@pytest.mark.parametrize(("kind", "labels"), NEW_KINDS.items())
def test_new_kind_labels(kind: str, labels: tuple[str, str]) -> None:
    assert events.EVENT_LABELS[kind] == labels[0]
    assert events.END_LABELS[kind] == labels[1]
    assert alerts.KIND_LABELS[kind] == labels[0]
    group = {k: g for k, _n, g in event_sources._FALLBACK_KINDS}[kind]
    assert group == event_sources.GROUP_RECORDER
