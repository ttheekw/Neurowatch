"""docs/sizing.md stays true to the measured runs: its 64-camera benchmark
table of 31 December 2026 is the README's, its contents links resolve, and
"Not measured yet" does not list what that benchmark measured."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DOC = ROOT / "docs/sizing.md"
README = ROOT / "README.md"
BENCHMARK_URL = "https://neurowatch.app/benchmarks/64-cameras/"
TABLE_HEADER = "| Measurement | CPU only | Direct3D 12 | NVIDIA NVDEC |"


def _section(text: str, heading: str) -> str:
    start = text.index(f"\n{heading}\n")
    level = heading.split(" ")[0]
    rest = text[start + len(heading) + 2 :]
    end = re.search(rf"^#{{1,{len(level)}}} ", rest, re.MULTILINE)
    return rest[: end.start()] if end else rest


def _benchmark_table(text: str) -> list[str]:
    lines = text.splitlines()
    start = lines.index(TABLE_HEADER)
    table = []
    for line in lines[start:]:
        if not line.startswith("|"):
            break
        table.append(line)
    return table


def _anchors(text: str) -> set[str]:
    anchors = set()
    for heading in re.findall(r"^#{1,6} (.+)$", text, re.MULTILINE):
        slug = re.sub(r"[^\w\- ]", "", heading.strip().lower())
        anchors.add(slug.replace(" ", "-"))
    return anchors


def test_the_benchmark_table_is_the_readmes() -> None:
    table = _benchmark_table(DOC.read_text(encoding="utf-8"))
    assert len(table) == 12, "the benchmark table has a header, a rule and ten rows"
    assert table == _benchmark_table(README.read_text(encoding="utf-8"))


def test_the_benchmark_section_names_the_machine_and_links_the_benchmark() -> None:
    doc = DOC.read_text(encoding="utf-8")
    section = _section(
        doc, "### 64 cameras on Windows with an NVIDIA graphics card, 31 December 2026"
    )
    for fact in (
        "Windows 11",
        "Intel Core i7-8750H (6 cores, 12 threads)",
        "16 GB RAM",
        "NVIDIA GTX 1060 6 GB",
        "The cameras were simulated: 32 H.264 and 32 H.265",
        "100% CPU means the whole machine",
        BENCHMARK_URL,
    ):
        assert fact in section, f"the benchmark section does not say {fact!r}"
    assert "laptop" not in doc.lower()
    assert "—" not in doc, "no em dashes"


def test_contents_links_resolve() -> None:
    doc = DOC.read_text(encoding="utf-8")
    contents = _section(doc, "## Contents")
    links = re.findall(r"\]\(#([^)]+)\)", contents)
    assert "64-cameras-on-windows-with-an-nvidia-graphics-card-31-december-2026" in links
    missing = set(links) - _anchors(doc)
    assert not missing, f"contents links with no heading: {sorted(missing)}"


def test_not_measured_yet_leaves_out_what_the_benchmark_measured() -> None:
    section = _section(DOC.read_text(encoding="utf-8"), "## Not measured yet")
    assert "AMD graphics" in section
    assert "NVIDIA" not in section
    assert "Windows" not in section
    assert "UHD Graphics 620" not in section
