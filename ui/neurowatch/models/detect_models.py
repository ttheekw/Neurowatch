"""The folder NeuroWatch Detect loads added models from, on this computer.

A model is handed over as files, never over the recorder: a model is a file
the plugin runs, so only someone at the plugin's own computer adds one. The
layout is the plugin's (its ``src/library.rs``):

- ``status.json``: every model and how it is, written by the plugin;
- ``incoming/<token>.onnx``, an optional ``<token>.classes.json``, then
  ``<token>.request.json``: a model for it to check and load;
- ``incoming/<token>.error.json``: why one could not be used, until dismissed.

No Qt here.
"""

from __future__ import annotations

import json
import os
import shutil
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from neurowatch.utils.private_files import make_private_dir

#: What the plugin takes (``models::MAX_ID``, ``library::MAX_BYTES``).
MAX_NAME = 64
MAX_BYTES = 512 * 1024 * 1024
_REQUEST = ".request.json"
_ERROR = ".error.json"


@dataclass(frozen=True)
class LibraryModel:
    """A model the plugin has: ``ident`` is empty for its own."""

    ident: str
    name: str
    ready: bool
    kinds: int = 0
    layout: str = ""
    size: int = 0
    error: str = ""

    @property
    def about(self) -> str:
        """``YOLOv8 · 640×640 · 80 kinds``."""
        parts = [self.layout, f"{self.size}×{self.size}" if self.size else ""]
        if self.kinds:
            parts.append(f"{self.kinds} kind{'s' if self.kinds != 1 else ''} of object")
        return " · ".join(part for part in parts if part)


@dataclass(frozen=True)
class Handover:
    """A model given to the plugin: being checked, or refused (``error``)."""

    token: str
    name: str
    error: str = ""


@dataclass(frozen=True)
class Library:
    models: tuple[LibraryModel, ...] = ()
    handovers: tuple[Handover, ...] = ()


def models_folder() -> Path:
    """Where the plugin looks, as it finds it itself (``main.rs`` ``state_root``)."""
    base = os.environ.get("XDG_STATE_HOME") or os.environ.get("LOCALAPPDATA")
    root = Path(base) if base else Path.home() / ".local" / "state"
    return root / "neurowatch" / "plugins" / "nw-detect" / "models"


def _object(path: Path) -> dict[str, Any]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}


def _number(value: object) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def read_library(folder: Path) -> Library | None:
    """What the plugin says about its models; None when it says nothing here
    (another computer, another user, or a version without this)."""
    raw = _object(folder / "status.json").get("models")
    if not isinstance(raw, list):
        return None
    models = tuple(
        LibraryModel(
            str(m.get("id") or ""),
            str(m.get("name") or m.get("id") or "Model"),
            m.get("state") == "ready",
            _number(m.get("kinds")),
            str(m.get("layout") or ""),
            _number(m.get("input")),
            str(m.get("error") or ""),
        )
        for m in raw
        if isinstance(m, dict)
    )
    incoming = folder / "incoming"
    handovers = []
    for path in sorted(incoming.glob("*.json")) if incoming.is_dir() else []:
        for ending in (_REQUEST, _ERROR):
            if path.name.endswith(ending):
                said = _object(path)
                error = str(said.get("error") or "It could not be used.")
                handovers.append(
                    Handover(
                        path.name.removesuffix(ending),
                        str(said.get("name") or "Model"),
                        error if ending == _ERROR else "",
                    )
                )
    return Library(models, tuple(handovers))


def model_problem(file: str, name: str, taken: list[str]) -> str | None:
    """Why this model cannot be given to the plugin (it checks the rest)."""
    path = Path(file.strip()) if file.strip() else None
    if path is None:
        return "Choose the model's .onnx file."
    if path.suffix.lower() != ".onnx":
        return "The model must be an .onnx file. Most training tools can export one."
    try:
        size = path.stat().st_size if path.is_file() else None
    except OSError:
        size = None
    if size is None:
        return "That file cannot be read."
    if size > MAX_BYTES:
        return "The model is larger than 512 MB."
    name = name.strip()
    if not any(c.isascii() and c.isalnum() for c in name):
        return "Give the model a name with letters or digits (a to z, 0 to 9)."
    if len(name) > MAX_NAME:
        return f"Use at most {MAX_NAME} characters for the name."
    if name.casefold() in (other.casefold() for other in taken):
        return f"There is a model named {name} already."
    return None


def hand_over(folder: Path, file: Path, name: str, classes: Path | None = None) -> str:
    """Copy a model in for the plugin to check; its token. The request comes
    last, so the plugin never sees half a model."""
    incoming = folder / "incoming"
    make_private_dir(incoming)
    token = uuid.uuid4().hex
    model = incoming / f"{token}.onnx"
    names = incoming / f"{token}.classes.json"
    part = incoming / f"{token}.part"
    try:
        shutil.copyfile(file, model)
        if classes is not None:
            shutil.copyfile(classes, names)
        part.write_text(json.dumps({"name": name.strip()}), encoding="utf-8")
        part.replace(incoming / f"{token}{_REQUEST}")
    except OSError:
        for left in (model, names, part):
            left.unlink(missing_ok=True)
        raise
    return token


def dismiss(folder: Path, token: str) -> None:
    """Forget why a model could not be used."""
    if token.isalnum():
        (folder / "incoming" / f"{token}{_ERROR}").unlink(missing_ok=True)


def remove_model(folder: Path, ident: str) -> None:
    """Delete an added model; the plugin lets go of it within seconds."""
    if not ident or not ident.replace("_", "").isalnum():
        raise ValueError("not an added model")
    (folder / f"{ident}.onnx").unlink(missing_ok=True)
    (folder / f"{ident}.json").unlink(missing_ok=True)
