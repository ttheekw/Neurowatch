"""The choices an event rule or filter offers (``events.sources``), by source.

Four groups: what the camera itself raises (its ONVIF kinds), what plugins
raise (any, or each by name), the recorder's own problems and NeuroWatch
Cloud. A backend without ``events.sources`` gets :meth:`EventSources.fallback`.
No Qt.
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass, field

#: The id that means "any plugin that raises events" in a rule's ``plugins``.
ANY_PLUGIN = "*"
ANY_PLUGIN_LABEL = "Any plugin that raises events"
UNAVAILABLE_NOTE = "not available on this camera"

#: Kinds that left NeuroWatch: stored history reads "a plugin (older event)".
DEAD_KINDS = frozenset({"person", "vehicle", "animal", "object"})

GROUP_CAMERA = "camera"
GROUP_PLUGINS = "plugins"
GROUP_RECORDER = "recorder"
GROUP_CLOUD = "cloud"

_FALLBACK_GROUPS = (
    (GROUP_CAMERA, "On the camera"),
    (GROUP_RECORDER, "Recorder problems"),
    (GROUP_CLOUD, "NeuroWatch Cloud"),
)
_FALLBACK_KINDS: tuple[tuple[str, str, str], ...] = (
    ("motion", "Motion", GROUP_CAMERA),
    ("intrusion", "Intrusion", GROUP_CAMERA),
    ("line_crossing", "Line crossed", GROUP_CAMERA),
    ("tamper", "Camera tampering", GROUP_CAMERA),
    ("digital_input", "Alarm input", GROUP_CAMERA),
    ("camera_event", "Other camera events", GROUP_CAMERA),
    ("camera_offline", "Camera offline", GROUP_RECORDER),
    ("recording_failed", "Recording failed", GROUP_RECORDER),
    ("disk_low", "Recording drive almost full", GROUP_RECORDER),
    ("storage_missing", "Recording storage missing", GROUP_RECORDER),
    ("plugin_offline", "Plugin offline", GROUP_RECORDER),
    ("plugin_lagging", "Plugin connection too slow", GROUP_RECORDER),
    ("recording_warning", "Recording problem", GROUP_RECORDER),
    ("archive_failed", "Archive failing", GROUP_RECORDER),
    ("index_failed", "Recording index not written", GROUP_RECORDER),
    ("camera_moved", "Camera address changed", GROUP_RECORDER),
    ("bookmark", "Bookmark added", GROUP_RECORDER),
    ("backend_started", "Recorder started", GROUP_RECORDER),
    ("backup_failed", "Cloud Backup failed", GROUP_CLOUD),
    ("backup_stream_changed", "Backup stream changed", GROUP_CLOUD),
)


@dataclass(frozen=True)
class Plugin:
    id: str
    name: str


@dataclass(frozen=True)
class SourceKind:
    kind: str
    label: str
    group: str


@dataclass(frozen=True)
class Zone:
    """A zone a filter can name: its id, and its name when the camera has it."""

    id: str
    name: str = ""


@dataclass(frozen=True)
class CameraSources:
    onvif: tuple[str, ...] = ()
    onvif_assumed: bool = False
    plugins: tuple[Plugin, ...] = ()
    #: What plugins detected in the camera's events ("Car", "Person").
    objects: tuple[str, ...] = ()
    #: The camera's own zones, then the other zones its events named.
    zones: tuple[Zone, ...] = ()


#: The ``events.list`` filters a recorder may have past the first ones
#: (``list_filters`` in ``events.sources``): an older one ignores them.
LIST_FILTERS = frozenset({"objects", "zones", "min_score", "time_of_day", "sort"})


def _names(raw: object, limit: int = 64) -> tuple[str, ...]:
    """Up to ``limit`` distinct 1-to-64-character names from a list."""
    if not isinstance(raw, list):
        return ()
    names = (item.strip() for item in raw if isinstance(item, str))
    return tuple(dict.fromkeys(name for name in names if 0 < len(name) <= 64))[:limit]


def _zones(raw: object) -> tuple[Zone, ...]:
    if not isinstance(raw, list):
        return ()
    found: dict[str, Zone] = {}
    for item in raw:
        if not isinstance(item, dict) or not isinstance(item.get("id"), str):
            continue
        zone_id = item["id"]
        name = item.get("name")
        if 0 < len(zone_id) <= 64 and zone_id not in found:
            found[zone_id] = Zone(zone_id, name.strip() if isinstance(name, str) else "")
    return tuple(found.values())[:64]


@dataclass(frozen=True)
class EventSources:
    groups: tuple[tuple[str, str], ...]
    kinds: tuple[SourceKind, ...]
    cameras: dict[str, CameraSources] = field(default_factory=dict)
    #: False for the fallback: the backend cannot match plugins by name.
    knows_plugins: bool = True
    #: The ``events.list`` filters the recorder has past the first ones.
    list_filters: frozenset[str] = frozenset()

    @classmethod
    def parse(cls, raw: object) -> EventSources | None:
        """``None`` unless ``raw`` is a usable ``events.sources`` reply."""
        if not isinstance(raw, dict):
            return None
        groups = tuple(
            (g["id"], g["label"])
            for g in raw.get("groups") or []
            if isinstance(g, dict)
            and isinstance(g.get("id"), str)
            and isinstance(g.get("label"), str)
        )
        kinds = tuple(
            SourceKind(k["kind"], k["label"], k["group"])
            for k in raw.get("kinds") or []
            if isinstance(k, dict)
            and all(isinstance(k.get(n), str) for n in ("kind", "label", "group"))
        )
        if not groups or not kinds:
            return None
        cameras: dict[str, CameraSources] = {}
        entries = raw.get("cameras")
        for camera_id, entry in entries.items() if isinstance(entries, dict) else ():
            if not isinstance(entry, dict):
                continue
            cameras[str(camera_id)] = CameraSources(
                onvif=tuple(str(k) for k in entry.get("onvif") or []),
                onvif_assumed=entry.get("onvif_assumed") is True,
                plugins=tuple(
                    Plugin(p["id"], str(p.get("name") or p["id"]))
                    for p in entry.get("plugins") or []
                    if isinstance(p, dict) and isinstance(p.get("id"), str)
                ),
                objects=_names(entry.get("objects")),
                zones=_zones(entry.get("zones")),
            )
        list_filters = frozenset(
            name for name in raw.get("list_filters") or [] if name in LIST_FILTERS
        )
        return cls(groups, kinds, cameras, list_filters=list_filters)

    @classmethod
    def fallback(cls) -> EventSources:
        """What an older recorder offers: today's kinds minus the dead ones."""
        return cls(
            _FALLBACK_GROUPS,
            tuple(SourceKind(*k) for k in _FALLBACK_KINDS),
            {},
            knows_plugins=False,
        )

    def label_of(self, kind: str) -> str:
        for entry in self.kinds:
            if entry.kind == kind:
                return entry.label
        return kind.replace("_", " ").capitalize()

    def _selected(self, camera_ids: Iterable[str]) -> list[CameraSources]:
        ids = list(camera_ids)
        return [self.cameras[c] for c in (ids or self.cameras) if c in self.cameras]

    def kind_available(self, kind: str, group: str, camera_ids: Iterable[str]) -> bool:
        """Whether ``kind`` can happen on the cameras (none given: any camera)."""
        if group != GROUP_CAMERA or not self.cameras:
            return True
        return any(kind in cam.onvif for cam in self._selected(camera_ids))

    def plugins_on(self, camera_ids: Iterable[str]) -> list[Plugin]:
        """The event-raising plugins on the cameras, each once, by name."""
        found: dict[str, Plugin] = {}
        for cam in self._selected(camera_ids):
            for plugin in cam.plugins:
                found.setdefault(plugin.id, plugin)
        return sorted(found.values(), key=lambda p: p.name.lower())

    def objects_on(self, camera_ids: Iterable[str]) -> list[str]:
        """What plugins detected on the cameras, each name once whatever its
        case, alphabetically."""
        found: dict[str, str] = {}
        for cam in self._selected(camera_ids):
            for name in cam.objects:
                found.setdefault(name.casefold(), name)
        return sorted(found.values(), key=str.casefold)

    def zones_on(self, camera_ids: Iterable[str]) -> list[tuple[str, Zone]]:
        """``(camera id, zone)`` for each zone of the cameras, camera by camera."""
        ids = list(camera_ids)
        return [
            (camera_id, zone)
            for camera_id in (ids or self.cameras)
            if camera_id in self.cameras
            for zone in self.cameras[camera_id].zones
        ]

    def plugin_name(self, plugin_id: str) -> str:
        if plugin_id == ANY_PLUGIN:
            return ANY_PLUGIN_LABEL
        for cam in self.cameras.values():
            for plugin in cam.plugins:
                if plugin.id == plugin_id:
                    return plugin.name
        return plugin_id

    def filter_choices(self) -> list[tuple[str, str, str]]:
        """``(group label, text, choice)`` for a filter: ``kind:<kind>`` and
        ``plugin:<id>`` choices, in group order."""
        out: list[tuple[str, str, str]] = []
        for gid, glabel in self.groups:
            if gid == GROUP_PLUGINS:
                if not self.knows_plugins:
                    continue
                out.append((glabel, ANY_PLUGIN_LABEL, f"plugin:{ANY_PLUGIN}"))
                seen: dict[str, str] = {}
                for cam in self.cameras.values():
                    for plugin in cam.plugins:
                        seen.setdefault(plugin.id, plugin.name)
                out += [
                    (glabel, name, f"plugin:{pid}")
                    for pid, name in sorted(seen.items(), key=lambda i: i[1].lower())
                ]
                continue
            out += [(glabel, k.label, f"kind:{k.kind}") for k in self.kinds if k.group == gid]
        return out
