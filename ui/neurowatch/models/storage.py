"""The recorder's drives (``storage.list``), without Qt: the desktop's drive
picker and ``neurowatch storage`` both read them. Each drive is a disk
partition, a ZFS dataset or a network share (NFS, SMB), and says where
choosing it records to.
"""

from __future__ import annotations

import ntpath
import os
from collections.abc import Iterable
from dataclasses import dataclass

DEFAULT_FOLDER = "nw-storage"
DEFAULT_RECOMMENDED_MIN_BYTES = 128_000_000_000
KIND_LABELS = {"disk": "Local disk", "zfs": "ZFS dataset", "network": "Network share"}


@dataclass(frozen=True)
class Drive:
    mount_point: str
    device: str
    filesystem: str
    total_bytes: int
    available_bytes: int
    #: At least the recommended size for recordings.
    recommended: bool
    #: The backend records to this drive now.
    selected: bool
    #: Where choosing it records to (empty from older backends: ``<drive>/<folder>``).
    folder: str = ""
    #: NeuroWatch can write that folder (older backends: assumed).
    writable: bool = True
    #: ``disk``, ``zfs`` or ``network`` (older backends list only disks).
    kind: str = "disk"

    @classmethod
    def from_json(cls, value: dict) -> Drive:
        return cls(
            mount_point=str(value.get("mount_point", "")),
            device=str(value.get("device", "")),
            filesystem=str(value.get("filesystem", "")),
            total_bytes=int(value.get("total_bytes", 0)),
            available_bytes=int(value.get("available_bytes", 0)),
            recommended=bool(value.get("recommended", False)),
            selected=bool(value.get("selected", False)),
            folder=str(value.get("folder") or ""),
            writable=bool(value.get("writable", True)),
            kind=str(value.get("kind") or "disk"),
        )


@dataclass(frozen=True)
class PoolDrive:
    """One of the recording drives in use (``storage.list`` ``pool``)."""

    path: str
    #: The recording folder itself (``recording.storage_path``).
    primary: bool = False
    #: ``recording``, ``missing`` (or there but not writable) or ``full``.
    state: str = "recording"
    reason: str = ""
    total_bytes: int = 0
    available_bytes: int = 0
    #: The cameras writing there now (their ids).
    cameras: tuple[str, ...] = ()

    @classmethod
    def from_json(cls, value: dict) -> PoolDrive:
        cameras = value.get("cameras")
        return cls(
            path=str(value.get("path", "")),
            primary=bool(value.get("primary", False)),
            state=str(value.get("state") or "recording"),
            reason=str(value.get("reason") or ""),
            total_bytes=int(value.get("total_bytes") or 0),
            available_bytes=int(value.get("available_bytes") or 0),
            cameras=tuple(str(c) for c in cameras) if isinstance(cameras, list) else (),
        )

    def describe(self) -> str:
        """Its state in a few words, for Settings and the headless command."""
        if self.state == "missing":
            return f"Cannot be used: {self.reason}" if self.reason else "Cannot be used"
        space = (
            f"{format_bytes(self.available_bytes)} free of {format_bytes(self.total_bytes)}"
            if self.total_bytes > 0
            else ""
        )
        if self.state == "full":
            return f"Full · {space}" if space else "Full"
        count = len(self.cameras)
        now = f"{count} camera{'' if count == 1 else 's'} recording here" if count else "Ready"
        return f"{now} · {space}" if space else now


def supports_drives(config: object) -> bool:
    """Whether the recorder that sent ``config`` (``config.get``) can record to
    several drives: older recorders do not report the field."""
    if not isinstance(config, dict):
        return False
    recording = config.get("recording")
    return isinstance(recording, dict) and isinstance(recording.get("extra_storage_paths"), list)


def extra_drives(config: object) -> list[str]:
    """The recording drives beside the recording folder ([] when unknown)."""
    if not isinstance(config, dict) or not supports_drives(config):
        return []
    paths = config["recording"]["extra_storage_paths"]
    return [path for path in paths if isinstance(path, str) and path.strip()]


def same_folder(path: str, paths: Iterable[str]) -> bool:
    """Whether ``path`` is one of ``paths``, however each is written."""
    return normalized_path(path) in {normalized_path(other) for other in paths}


@dataclass(frozen=True)
class StorageScan:
    """A ``storage.list`` answer."""

    drives: tuple[Drive, ...]
    storage_path: str
    recommended_min_bytes: int = DEFAULT_RECOMMENDED_MIN_BYTES
    folder: str = DEFAULT_FOLDER
    #: The recording drives in use, the recording folder first (empty from
    #: recorders that record to one only).
    pool: tuple[PoolDrive, ...] = ()

    @classmethod
    def from_json(cls, value: dict) -> StorageScan:
        drives = tuple(Drive.from_json(d) for d in value.get("drives", []) if isinstance(d, dict))
        return cls(
            drives=drives,
            storage_path=str(value.get("storage_path", "")),
            recommended_min_bytes=int(
                value.get("recommended_min_bytes", DEFAULT_RECOMMENDED_MIN_BYTES)
            ),
            folder=str(value.get("folder", DEFAULT_FOLDER)),
            pool=tuple(
                PoolDrive.from_json(d) for d in value.get("pool", []) if isinstance(d, dict)
            ),
        )

    def pool_drive(self, path: str) -> PoolDrive | None:
        """The recording drive at ``path``, when it is one in use."""
        return next((drive for drive in self.pool if same_folder(path, [drive.path])), None)

    def folder_on(self, drive: Drive) -> str:
        """The recording folder a drive gets when chosen."""
        if drive.folder:
            return drive.folder
        if ntpath.splitdrive(drive.mount_point)[0]:
            return ntpath.join(drive.mount_point, self.folder)
        return f"{drive.mount_point.rstrip('/')}/{self.folder}"

    def drive_of(self, path: str) -> Drive | None:
        """The drive holding ``path``: the longest mount point it lies under."""
        if not path:
            return None
        full = normalized_path(path)
        holding = [d for d in self.drives if _under(full, d.mount_point)]
        return max(holding, key=lambda d: len(d.mount_point), default=None)


def normalized_path(path: str) -> str:
    expanded = os.path.expanduser(path)
    if ntpath.splitdrive(expanded)[0]:
        return ntpath.normcase(ntpath.normpath(expanded))
    return os.path.normpath(expanded)


def _under(path: str, mount_point: str) -> bool:
    separator = "\\" if ntpath.splitdrive(mount_point)[0] else "/"
    mount = normalized_path(mount_point).rstrip(separator)
    full = normalized_path(path)
    return full == mount or full.startswith(f"{mount}{separator}")


def format_bytes(count: int) -> str:
    """Decimal units, like the size printed on a drive (as the web portal)."""
    units = ("B", "KB", "MB", "GB", "TB", "PB")
    value = float(count)
    unit = 0
    while value >= 1000 and unit < len(units) - 1:
        value /= 1000
        unit += 1
    shown = str(round(value)) if value >= 10 else f"{value:.1f}".removesuffix(".0")
    return f"{shown} {units[unit]}"


def kind_label(drive: Drive) -> str:
    """``Local disk``, ``ZFS dataset`` or ``Network share``."""
    return KIND_LABELS.get(drive.kind, "Local disk")


def describe_space(drive: Drive) -> str:
    return f"{format_bytes(drive.available_bytes)} free of {format_bytes(drive.total_bytes)}"
