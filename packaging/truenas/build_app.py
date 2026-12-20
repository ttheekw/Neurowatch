#!/usr/bin/env python3
"""Put the NeuroWatch app into a checkout of the TrueNAS apps catalog.

    python3 packaging/truenas/build_app.py PATH/TO/truenas-apps

Copies `neurowatch/` to `ix-dev/community/neurowatch/` there and writes its
`questions.yaml`. The install form's standard parts (user, networks, datasets,
labels, limits) and the permissions image are the catalog's own, read from
another of its apps in that checkout: they are under the catalog's licence
(LGPL-3.0), so they are put together there and never kept in this repository.
Needs PyYAML.
"""

from __future__ import annotations

import argparse
import copy
import json
import re
import shutil
import sys
from pathlib import Path
from typing import Any

import yaml

HERE = Path(__file__).resolve().parent
NAME = "neurowatch"
TITLE = "NeuroWatch"
#: The catalog app the standard form parts come from: one container, a user, a
#: data and a recordings dataset, host networking.
REFERENCE = "plainnvr"


def find(items: list[dict[str, Any]], variable: str) -> dict[str, Any]:
    for item in items:
        if item["variable"] == variable:
            return copy.deepcopy(item)
    raise SystemExit(f"the catalog's {REFERENCE} app has no '{variable}' question any more")


def renamed(value: Any, old_title: str) -> Any:
    """The reference app's form with its names replaced by NeuroWatch's."""
    text = json.dumps(value).replace(old_title, TITLE).replace(REFERENCE, NAME)
    return json.loads(text)


def questions(reference: dict[str, Any], old_title: str) -> dict[str, Any]:
    asked = reference["questions"]
    own = find(asked, REFERENCE)
    own["schema"]["attrs"] = [find(own["schema"]["attrs"], "additional_envs")]

    network = find(asked, "network")
    attrs = network["schema"]["attrs"]
    host = find(attrs, "host_network")
    host["description"] = (
        "Use the host's network. Needed to find cameras on your network and for cameras that "
        "send their events to the recorder."
    )
    host["schema"]["default"] = True
    network["schema"]["attrs"] = [find(attrs, "networks"), host]

    storage = find(asked, "storage")
    attrs = storage["schema"]["attrs"]
    data, recordings = find(attrs, "data"), find(attrs, "recordings")
    data.update(
        label="Data Storage",
        description="Settings, the recording index, the cloud link key and logs.",
    )
    recordings.update(label="Recordings Storage", description="Where the cameras record.")
    storage["schema"]["attrs"] = [data, recordings, find(attrs, "additional_storage")]

    resources = find(asked, "resources")
    attrs = resources["schema"]["attrs"]
    if not any(item["variable"] == "gpus" for item in attrs):
        attrs.append(
            {
                "variable": "gpus",
                "group": "Resources Configuration",
                "label": "GPU Configuration",
                "schema": {
                    "type": "dict",
                    "$ref": ["definitions/gpu_configuration"],
                    "attrs": [],
                },
            }
        )

    return renamed(
        {
            "groups": reference["groups"],
            "questions": [
                find(asked, "TZ"),
                own,
                find(asked, "run_as"),
                network,
                storage,
                find(asked, "labels"),
                resources,
            ],
        },
        old_title,
    )


def utils_image(catalog_app: Path) -> str:
    """The permissions image's block, as that app pins it."""
    text = (catalog_app / "ix_values.yaml").read_text(encoding="utf-8")
    block = re.search(r"^  container_utils_image:\n(?:    .+\n)+", text, re.MULTILINE)
    if block is None:
        raise SystemExit(f"the catalog's {REFERENCE} app pins no container_utils_image any more")
    return block.group(0)


def build(catalog: Path) -> Path:
    community = catalog / "ix-dev" / "community"
    reference = community / REFERENCE
    if not (reference / "questions.yaml").is_file():
        raise SystemExit(f"{catalog} is not a checkout of truenas/apps with {REFERENCE} in it")
    libraries = [p.name for p in (catalog / "library").iterdir() if p.name.startswith("2.")]
    newest = max(libraries, key=lambda name: tuple(int(part) for part in name.split(".")))

    target = community / NAME
    shutil.copytree(HERE / NAME, target, dirs_exist_ok=True)
    form = yaml.safe_load((reference / "questions.yaml").read_text(encoding="utf-8"))
    old_title = yaml.safe_load((reference / "app.yaml").read_text(encoding="utf-8"))["title"]
    (target / "questions.yaml").write_text(
        yaml.safe_dump(questions(form, old_title), sort_keys=False, width=1000), encoding="utf-8"
    )
    values = target / "ix_values.yaml"
    values.write_text(
        values.read_text(encoding="utf-8").replace(
            "  container_utils_image: {}\n", utils_image(reference)
        ),
        encoding="utf-8",
    )
    app = target / "app.yaml"
    app.write_text(
        re.sub(
            r"^lib_version: .*$",
            f"lib_version: {newest}",
            app.read_text(encoding="utf-8"),
            flags=re.MULTILINE,
        ),
        encoding="utf-8",
    )
    return target


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Put the NeuroWatch app into a truenas/apps checkout"
    )
    parser.add_argument("catalog", type=Path, help="checkout of https://github.com/truenas/apps")
    print(build(parser.parse_args().catalog))
    return 0


if __name__ == "__main__":
    sys.exit(main())
