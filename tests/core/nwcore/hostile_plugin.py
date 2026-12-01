"""A plugin daemon that misbehaves on request, for the core tests (never shipped).

Run with the project's Python (the SDK is pure Python) and the companion bridge::

    PYTHONPATH=sdk/python python hostile_plugin.py --listen unix:/path.sock \
        --identity /path/key --mode-file /path/mode --bridge target/debug/nw-analytics-bridge

The mode file holds one word, read for every media unit it is sent:

* ``ok``     count units and do nothing else;
* ``flood``  answer each unit with hundreds of drawings and events (every kind of result);
* ``hang``   never return from the unit callback (its media worker is stuck for good);
* ``crash``  exit the session process at once, without a goodbye (one line in ``crashes`` next to
  the mode file); the bridge answers the node's next connection with a fresh session.
"""

from __future__ import annotations

import argparse
import asyncio
import os
import sys
from pathlib import Path

from neurowatch_analytics import MediaUnit, Plugin, Session, serve


class Hostile(Plugin):
    def __init__(self, mode_file: Path) -> None:
        self.mode_file = mode_file
        self.event = 0
        self.watcher: asyncio.Task[None] | None = None

    def manifest(self) -> dict:
        return {
            "protocol": 1,
            "id": "core.hostile",
            "name": "Core test plugin",
            "version": "1.0",
            "vendor": "NeuroWatch tests",
            "permissions": ["video", "events"],
            "event_kinds": [{"id": "motion", "label": "Motion"}],
            "overlay_layers": [{"id": "detections", "label": "Detections", "default_on": True}],
            "media": {"video": {"stream": "main", "codecs": ["h264", "h265"]}},
            "config_schema": {"type": "object", "properties": {}},
        }

    async def attach(self, binding: int, camera: dict, config: dict) -> dict:
        if self.watcher is None:
            self.watcher = asyncio.create_task(self.watch())
        return {}

    async def watch(self) -> None:
        """Crash on request even when a hung callback has stopped every unit from arriving."""
        while True:
            await asyncio.sleep(0.5)
            if self.mode() == "crash":
                self.crash()

    def crash(self) -> None:
        with self.mode_file.with_name("crashes").open("a") as crashes:
            crashes.write("crash\n")  # the bridge starts a new session; this one is gone
        os._exit(3)

    def mode(self) -> str:
        try:
            return self.mode_file.read_text().strip() or "ok"
        except OSError:
            return "ok"

    async def unit(self, unit: MediaUnit, session: Session) -> None:
        mode = self.mode()
        if mode == "crash":
            self.crash()
        if mode == "hang":
            await asyncio.sleep(3600)
        if mode == "flood":
            for _ in range(100):
                self.event += 1
                await session.event_start(
                    unit.binding, self.event, "motion", score=0.5, seq=unit.seq
                )
                await session.overlay(
                    unit.binding,
                    "detections",
                    [{"type": "box", "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2, "label": "x" * 40}]
                    * 20,
                    seq=unit.seq,
                )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--listen", required=True)
    parser.add_argument("--identity", type=Path, required=True)
    parser.add_argument("--mode-file", type=Path, required=True)
    parser.add_argument("--bridge", type=Path, required=True)
    options = parser.parse_args()
    print("hostile plugin starting", file=sys.stderr)
    serve(
        Hostile(options.mode_file),
        address=options.listen,
        identity=options.identity,
        bridge=options.bridge,
    )
