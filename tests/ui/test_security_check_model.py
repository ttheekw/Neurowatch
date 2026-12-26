"""The camera security check's values and words (``models/security_check.py``)."""

from __future__ import annotations

from neurowatch.models.security_check import (
    NO_CAMERAS_TEXT,
    FirmwareInfo,
    SecurityFinding,
    SecurityReport,
    any_refreshing,
    checked_text,
    parse_report_all,
    severity_rank,
    summary_severity,
    summary_text,
)


def _finding(check: str = "default_password", severity: str = "critical", **extra) -> dict:
    return {
        "check": check,
        "severity": severity,
        "title": "Default password",
        "summary": "The saved password is a well-known default.",
        "fix_steps": ["Change it on the camera.", "Then in Edit Camera."],
        **extra,
    }


def _report(camera_id: str = "cam-1", overall: str = "critical", **extra) -> dict:
    return {
        "camera_id": camera_id,
        "overall": overall,
        "findings": [_finding(severity=overall)],
        "firmware": {"current": "V5.5"},
        "checked_at_ms": 1_766_750_000_000,
        "refreshing": False,
        **extra,
    }


def test_a_report_is_read_with_its_findings_and_firmware():
    report = SecurityReport.from_json(_report())
    assert report is not None
    assert report.camera_id == "cam-1"
    assert report.overall == "critical"
    assert report.needs_attention
    assert report.findings[0].fix_steps == ("Change it on the camera.", "Then in Edit Camera.")
    assert report.findings[0].needs_attention
    assert report.firmware.current == "V5.5"
    assert report.checked_at_ms == 1_766_750_000_000


def test_anything_else_is_refused_or_made_safe():
    assert SecurityReport.from_json(None) is None
    assert SecurityReport.from_json([]) is None
    assert SecurityReport.from_json({"overall": "ok"}) is None
    assert SecurityFinding.from_json({"check": "x"}) is None
    assert SecurityFinding.from_json("nope") is None
    sparse = SecurityReport.from_json(
        {
            "camera_id": "c",
            "overall": "dreadful",
            "findings": [_finding(severity="warn"), "junk", {"check": ""}],
            "firmware": "V1",
            "checked_at_ms": True,
            "refreshing": "yes",
        }
    )
    assert sparse is not None
    assert len(sparse.findings) == 1
    # An unknown overall is worked out from the findings.
    assert sparse.overall == "warn"
    assert sparse.firmware == FirmwareInfo()
    assert sparse.checked_at_ms is None, "a boolean is not a time"
    assert sparse.refreshing is False


def test_an_unknown_severity_is_shown_as_not_applicable():
    finding = SecurityFinding.from_json(_finding(severity="extreme", title=""))
    assert finding is not None
    assert finding.severity == "not_applicable"
    assert finding.title == "Default password", "the check's own heading"
    assert severity_rank("extreme") == 0
    assert severity_rank("critical") > severity_rank("warn") > severity_rank("info")


def test_firmware_text_names_its_change():
    assert FirmwareInfo().text() == "Firmware: not known yet"
    assert FirmwareInfo(current="V5.5").text() == "Firmware V5.5"
    changed = FirmwareInfo(current="V5.7", previous="V5.5", changed_at_ms=1_766_750_000_000)
    text = changed.text()
    assert text.startswith("Firmware V5.7 (changed from V5.5 on ")
    assert FirmwareInfo(current="V2", previous="V1").text() == "Firmware V2 (changed from V1)"
    assert FirmwareInfo.from_json({"current": 5, "changed_at_ms": False}) == FirmwareInfo()


def test_all_reports_are_read_by_camera_and_summed_up():
    reports = parse_report_all(
        {
            "cam-1": _report("cam-1", "critical"),
            "cam-2": _report("cam-2", "ok"),
            "cam-3": _report("cam-3", "info", refreshing=True),
            "mismatch": _report("cam-9", "ok"),
            "broken": None,
        }
    )
    assert reports is not None
    assert sorted(reports) == ["cam-1", "cam-2", "cam-3"]
    assert summary_text(reports) == "1 of 3 cameras needs attention"
    assert summary_severity(reports) == "critical"
    assert any_refreshing(reports.values())
    assert checked_text(reports).startswith("Last checked ")
    assert parse_report_all(None) is None
    assert parse_report_all([1, 2]) is None


def test_summaries_read_naturally():
    assert summary_text({}) == NO_CAMERAS_TEXT
    one = parse_report_all({"a": _report("a", "ok")})
    assert one is not None
    assert summary_text(one) == "No problems found on 1 camera"
    two = parse_report_all({"a": _report("a", "warn"), "b": _report("b", "critical")})
    assert two is not None
    assert summary_text(two) == "2 of 2 cameras need attention"
    assert summary_severity({}) == "not_applicable"
    assert checked_text({}) == ""
