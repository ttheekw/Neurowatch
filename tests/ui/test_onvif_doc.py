"""docs/onvif.md stays true to the code: the ONVIF operations it lists are the
ones the recorder sends, tested-camera rows are complete, the camera report
form asks for every checklist item, and a reporter's GitHub name is shown only
when they ask for it."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DOC = ROOT / "docs/onvif.md"
FORM = ROOT / ".github/ISSUE_TEMPLATE/camera-report.yml"
BACKEND = ROOT / "crates/nw-backend/src"
RESULTS = {"Works", "Does not work", "Not tried"}
SHOW_NAME = "Show my GitHub name next to this camera in the list"
ANONYMOUS, NOT_LINKED = "Anonymous", "Not linked"
GITHUB_NAME = r"[A-Za-z0-9](?:-?[A-Za-z0-9]){0,38}"
ISSUE_LINK = r"\[[^\]]+\]\(https://github\.com/ttheekw/Neurowatch/issues/\d+\)"


def _section(text: str, heading: str) -> str:
    start = text.index(f"\n{heading}\n")
    level = heading.split(" ")[0]
    rest = text[start + len(heading) + 2 :]
    end = re.search(rf"^#{{1,{len(level)}}} ", rest, re.MULTILINE)
    return rest[: end.start()] if end else rest


def _table(section: str) -> list[list[str]]:
    rows = [line for line in section.splitlines() if line.startswith("|")]
    return [[cell.strip() for cell in row.strip("|").split("|")] for row in rows]


def _form_blocks(form: str) -> list[str]:
    return re.split(r"\n  - type: ", form)[1:]


def _backend_source() -> str:
    """The recorder's source without its tests."""
    parts = []
    for path in BACKEND.rglob("*.rs"):
        if path.name == "tests.rs":
            continue
        text = path.read_text(encoding="utf-8")
        parts.append(re.split(r"^#\[cfg\(test\)\]\s*mod tests \{", text, flags=re.MULTILINE)[0])
    return "\n".join(parts)


def _documented_operations() -> set[str]:
    doc = DOC.read_text(encoding="utf-8")
    table = _table(_section(doc, "## ONVIF operations NeuroWatch calls"))
    return {name for row in table[2:] for name in re.findall(r"`([A-Z][A-Za-z]+)`", row[1])}


def test_every_operation_in_the_doc_is_sent_by_the_recorder() -> None:
    source = _backend_source()
    operations = _documented_operations()
    assert len(operations) >= 20
    for name in operations:
        assert re.search(rf':{name}[\s/>]|"{name}"', source), f"{name} is not sent by the recorder"


def test_every_soap_operation_the_recorder_sends_is_in_the_doc() -> None:
    source = _backend_source()
    sent = set()
    # A request body is a literal starting with its operation's element; a
    # literal that closes an element it did not open continues a longer body.
    for literal in re.finditer(r'"(<(?:tds|trt|tev|wsnt|tr2):([A-Z][A-Za-z]+)[^"]*)"', source):
        opened = set(re.findall(r"<(\w+:\w+)[\s/>]", literal[1]))
        if not set(re.findall(r"</(\w+:\w+)>", literal[1])) - opened:
            sent.add(literal[2])
    actions = source[source.index("fn soap_action") :]
    actions = actions[: actions.index(".into_iter()")]
    sent |= set(re.findall(r'"(?:[a-z0-9]+:)?([A-Z][A-Za-z]+)",\s*"http', actions))
    sent = {name for name in sent if not name.endswith("Response")}
    assert "GetNetworkInterfaces" in sent and "ContinuousMove" in sent
    missing = sent - _documented_operations()
    assert not missing, f"sent but not in docs/onvif.md: {sorted(missing)}"


def test_tested_camera_rows_are_complete() -> None:
    table = _table(_section(DOC.read_text(encoding="utf-8"), "## Tested cameras"))
    header, rows = table[0], table[2:]
    assert header[-2:] == ["Tested by", "Report"]
    results = header[header.index("Search Network") : header.index("Tested on")]
    assert len(results) == 12
    for row in rows:
        assert len(row) == len(header), row
        assert all(row), f"empty cell in {row}"
        for column, value in zip(header, row, strict=True):
            if column in results:
                assert value in RESULTS, f"{column}: {value!r}"
        # A name and a link to the report (which shows the name) only by opt-in.
        tested_by, report = row[-2:]
        if tested_by == ANONYMOUS:
            assert report == NOT_LINKED, f"an anonymous row links its report: {row}"
        else:
            assert re.fullmatch(GITHUB_NAME, tested_by), f"Tested by: {tested_by!r}"
            assert re.fullmatch(ISSUE_LINK, report), report


def test_the_report_form_asks_for_every_checklist_item() -> None:
    checklist = _section(DOC.read_text(encoding="utf-8"), "### The checklist")
    items = re.findall(r"^\d+\. \*\*(.+?):\*\*", checklist, re.MULTILINE)
    header = _table(_section(DOC.read_text(encoding="utf-8"), "## Tested cameras"))[0]
    columns = header[header.index("Search Network") : header.index("Tested on")]
    assert items == columns, "the checklist and the tested camera table's columns differ"
    form = FORM.read_text(encoding="utf-8")
    labels = re.findall(r"^\s+label: (.+)$", form, re.MULTILINE)
    for item in items:
        assert item in labels, f"the camera report form does not ask for {item!r}"
    for block in _form_blocks(form):
        if block.startswith("dropdown"):
            options = re.findall(r"^\s+- (.+)$", block, re.MULTILINE)
            assert options == ["Works", "Does not work", "Not tried"], block


def test_the_report_form_shows_a_name_only_when_asked() -> None:
    form = FORM.read_text(encoding="utf-8")
    ids = re.findall(r"^    id: (.+)$", form, re.MULTILINE)
    assert len(ids) == len(set(ids)), "the camera report form repeats an id"
    boxes = [block for block in _form_blocks(form) if block.startswith("checkboxes")]
    assert len(boxes) == 1, "the camera report form needs one opt-in box for the name"
    assert re.search(r"^    id: show-name$", boxes[0], re.MULTILINE)
    assert re.findall(r"^\s+- label: (.+)$", boxes[0], re.MULTILINE) == [SHOW_NAME]
    assert "required: true" not in boxes[0], "the name opt-in must not be required"
    intro = _form_blocks(form)[0]
    assert intro.startswith("markdown") and SHOW_NAME in intro and ANONYMOUS in intro


def test_the_doc_shows_a_name_only_by_opt_in() -> None:
    doc = DOC.read_text(encoding="utf-8")
    for heading in (
        "## Tested cameras",
        "### How to send a report",
        "### How a report becomes a row",
    ):
        section = " ".join(_section(doc, heading).split())
        assert f"**{SHOW_NAME}**" in section, f"{heading} does not name the opt-in box"
        assert f"**{ANONYMOUS}**" in section, f"{heading} does not say what shows without it"
