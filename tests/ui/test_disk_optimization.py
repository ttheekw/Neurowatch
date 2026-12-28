"""Disk maintenance (Windows and Linux) on the System Health page (no Qt)."""

from __future__ import annotations

import pytest

from neurowatch.models.disk_optimization import (
    DiskOptimizationNotice,
    disk_optimization_notice,
)

RUNNING_TEXT = (
    "Windows disk defragmentation (Optimize Drives) is running on this computer. "
    "Defragmentation can interrupt or slow continuous video recording: it keeps the disk "
    "busy moving files, so writing video has to wait its turn and can stall. "
    "Recording drive: D:\\ (a hard disk). To keep it off the recording drive: open Optimize "
    'Drives (search the Start menu for "dfrgui"), select Change settings, select Choose and '
    "untick the recording drive, or make it run less often. Or turn off the ScheduledDefrag "
    "task in Task Scheduler (Task Scheduler Library > Microsoft > Windows > Defrag)."
)

#: The recorder's Linux texts, word for word (``linux_tests.rs`` pins them).
LINUX_RUNNING_TEXT = (
    "Disk maintenance is running on this computer: RAID array md0 is checking its disks "
    "(12.3% done). It can interrupt or slow continuous video recording: it keeps the disk "
    "busy, so writing video has to wait its turn and can stall. Recording drive: "
    "/srv/recordings on /dev/md0. RAID checks keep the array healthy: let this one finish, "
    "and schedule them for a quiet time (the mdadm checkarray cron job or the mdcheck "
    "timer) rather than turning them off."
)
LINUX_SCHEDULED_TEXT = (
    "Disk maintenance is scheduled on this computer: fstrim.timer (trims the drives' unused "
    "space). When it runs, it can interrupt or slow continuous video recording: it keeps the "
    "disk busy, so writing video has to wait its turn and can stall. Recording drive: "
    "/var/lib/neurowatch on /dev/nvme0n1p2. fstrim: run it less often or at a quiet time "
    "(sudo systemctl edit fstrim.timer), or leave the recording filesystem out by adding "
    "the mount option X-fstrim.notrim to it in /etc/fstab."
)


def test_running_is_a_warning_with_the_recorders_words() -> None:
    notice = disk_optimization_notice(
        {
            "state": "running",
            "text": RUNNING_TEXT,
            "drives": [{"path": "D:\\", "media": "hard_disk"}],
        }
    )
    assert notice == DiskOptimizationNotice(state="running", tone="warning", text=RUNNING_TEXT)


def test_scheduled_only_is_an_informational_note() -> None:
    notice = disk_optimization_notice({"state": "scheduled", "text": "  Scheduled weekly.  "})
    assert notice is not None
    assert notice.tone == "info"
    assert notice.text == "Scheduled weekly."


def test_linux_maintenance_is_told_in_the_recorders_words() -> None:
    running = disk_optimization_notice(
        {
            "state": "running",
            "text": LINUX_RUNNING_TEXT,
            "drives": [{"path": "/srv/recordings on /dev/md0", "media": "hard_disk"}],
            "jobs": ["RAID array md0 is checking its disks (12.3% done)"],
        }
    )
    assert running == DiskOptimizationNotice(
        state="running", tone="warning", text=LINUX_RUNNING_TEXT
    )
    scheduled = disk_optimization_notice(
        {
            "state": "scheduled",
            "text": LINUX_SCHEDULED_TEXT,
            "drives": [{"path": "/var/lib/neurowatch on /dev/nvme0n1p2", "media": "ssd"}],
            "jobs": ["fstrim.timer"],
        }
    )
    assert scheduled == DiskOptimizationNotice(
        state="scheduled", tone="info", text=LINUX_SCHEDULED_TEXT
    )


@pytest.mark.parametrize(
    "value",
    [
        None,
        "running",
        [],
        {},
        {"state": "running"},
        {"state": "running", "text": ""},
        {"state": "running", "text": "   "},
        {"state": "running", "text": 3},
        {"state": "retrimming", "text": "A state this app does not know."},
        {"state": None, "text": "No state."},
    ],
)
def test_an_absent_unknown_or_malformed_value_shows_nothing(value: object) -> None:
    assert disk_optimization_notice(value) is None
