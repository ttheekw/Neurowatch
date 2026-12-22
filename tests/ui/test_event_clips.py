"""Event clips: the padded range an event plays, downloads and exports, cut to
the saved footage; presets never create jobs or select unrelated footage."""

from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_clips import (
    camera_padding,
    clip_length_ms,
    clip_notes,
    event_clip,
    requested_range,
)
from neurowatch.models.events import Event

T0 = 1_800_000_000_000


def test_padding_defaults_zero_and_instant_events():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    assert event_clip(event, now_ms=T0 + 60_000).bounds == (T0 - 10_000, T0 + 20_000)
    assert event_clip(event, pre_sec=0, post_sec=0, now_ms=T0 + 60_000).bounds == (T0, T0 + 5000)
    instant = Event(2, "bookmark", "gate", T0, T0)
    assert event_clip(instant, pre_sec=0, post_sec=0, now_ms=T0 + 60_000).bounds == (T0, T0 + 1000)


def test_ongoing_clips_stop_at_now_and_clamp_to_overlapping_coverage():
    event = Event(1, "motion", "gate", T0, None)
    clip = event_clip(event, now_ms=T0 + 30_000, coverage=[(T0 - 5000, T0 + 25_000)])
    assert clip.bounds == (T0 - 5000, T0 + 25_000)
    assert clip.adjusted and clip.ongoing
    assert event_clip(event, now_ms=T0 + 30_000).bounds[1] == T0 + 30_000
    assert event_clip(event, now_ms=T0 + 30_000, coverage=[(T0 + 60_000, T0 + 70_000)]) is None


def test_limits_gaps_unsorted_coverage_and_bad_padding():
    event = Event(1, "motion", "gate", T0, T0 + 60_000)
    clip = event_clip(
        event,
        now_ms=T0 + 80_000,
        max_ms=20_000,
        coverage=[(T0 + 50_000, T0 + 70_000), (T0 - 3000, T0 + 3000)],
    )
    assert clip.bounds == (T0 - 3000, T0 + 17_000)
    assert clip.adjusted
    assert event_clip(event, pre_sec=-1, now_ms=T0 + 80_000) is None
    assert event_clip(event, max_ms=0, now_ms=T0 + 80_000) is None


def test_too_short_coverage_is_not_expanded_into_unrelated_footage():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    assert event_clip(event, now_ms=T0 + 60_000, coverage=[(T0, T0 + 200)]) is None


# ── The clip a selected event plays and downloads ──────────────────────────


def _camera(pre: int | None, post: int | None) -> CameraConfig:
    camera = CameraConfig(id="gate", name="Gate")
    camera.recording.event_pre_sec = pre
    camera.recording.event_post_sec = post
    return camera


def test_padding_comes_from_the_cameras_recording_settings_with_defaults():
    assert camera_padding(_camera(3, 40)) == (3, 40)
    assert camera_padding(_camera(0, 0)) == (0, 0)
    assert camera_padding(_camera(None, None)) == (10, 15)
    assert camera_padding(None) == (10, 15)


def test_the_full_padded_clip_when_recordings_cover_it():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    clip = event_clip(event, now_ms=T0 + 60_000, coverage=[(T0 - 3_600_000, T0 + 3_600_000)])
    assert clip.bounds == clip.requested == (T0 - 10_000, T0 + 20_000)
    assert clip.length_ms == 30_000
    assert (clip.late_start_ms, clip.early_end_ms, clip.gaps) == (0, 0, 0)
    assert not clip.adjusted and clip_notes(clip) == []


def test_a_recording_that_starts_after_the_clips_start_moves_the_start():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    # The camera began recording 4 s after the padded start.
    clip = event_clip(event, now_ms=T0 + 60_000, coverage=[(T0 - 6000, T0 + 600_000)])
    assert clip.bounds == (T0 - 6000, T0 + 20_000)
    assert clip.late_start_ms == 4000 and clip.early_end_ms == 0
    assert clip_notes(clip) == ["Recording starts 4 s after the clip's start"]


def test_a_recording_that_ends_before_the_clips_end_moves_the_end():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    clip = event_clip(event, now_ms=T0 + 60_000, coverage=[(T0 - 600_000, T0 + 14_000)])
    assert clip.bounds == (T0 - 10_000, T0 + 14_000)
    assert clip.early_end_ms == 6000 and clip.late_start_ms == 0
    assert clip_notes(clip) == ["Recording ends 6 s before the clip's end"]


def test_both_edges_missing_and_a_gap_inside():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    clip = event_clip(
        event,
        now_ms=T0 + 60_000,
        coverage=[(T0 + 2000, T0 + 9000), (T0 - 2000, T0), (T0 + 1000, T0 + 2500)],
    )
    # Overlapping files merge; the hole from T0 to T0 + 1 s stays inside.
    assert clip.bounds == (T0 - 2000, T0 + 9000)
    assert (clip.late_start_ms, clip.early_end_ms, clip.gaps) == (8000, 11_000, 1)
    assert clip_notes(clip) == [
        "Recording starts 8 s after the clip's start",
        "Recording ends 11 s before the clip's end",
        "1 gap in the recording is skipped",
    ]


def test_no_footage_anywhere_near_the_event_means_no_clip():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    assert event_clip(event, now_ms=T0 + 60_000, coverage=[]) is None
    # Footage only before the padded start, or only after the padded end.
    assert event_clip(event, now_ms=T0 + 60_000, coverage=[(T0 - 60_000, T0 - 10_000)]) is None
    assert event_clip(event, now_ms=T0 + 60_000, coverage=[(T0 + 20_000, T0 + 90_000)]) is None


def test_a_clip_cut_by_the_length_limit_is_not_said_to_end_early():
    event = Event(1, "motion", "gate", T0, T0 + 600_000)
    clip = event_clip(
        event, now_ms=T0 + 900_000, max_ms=60_000, coverage=[(T0 - 20_000, T0 + 900_000)]
    )
    assert clip.bounds == (T0 - 10_000, T0 + 50_000)
    assert clip.capped and clip.early_end_ms == 0
    assert clip_notes(clip) == ["Cut to 1:00, the longest clip"]


def test_an_ongoing_events_clip_ends_when_it_was_opened():
    event = Event(1, "motion", "gate", T0, None)
    clip = event_clip(event, now_ms=T0 + 8000, pre_sec=2, coverage=[(T0 - 60_000, T0 + 8000)])
    assert clip.bounds == (T0 - 2000, T0 + 8000)
    assert clip_notes(clip) == ["Ongoing event: the clip ends when it was opened"]


def test_row_lengths_are_the_padded_clip_before_footage_is_looked_at():
    event = Event(1, "motion", "gate", T0, T0 + 5000)
    assert clip_length_ms(event, now_ms=T0 + 60_000, pre_sec=10, post_sec=15) == 30_000
    assert clip_length_ms(event, now_ms=T0 + 60_000, pre_sec=3, post_sec=40) == 48_000
    # An instant event: a second, plus its padding.
    instant = Event(2, "bookmark", "gate", T0, T0)
    assert clip_length_ms(instant, now_ms=T0 + 60_000, pre_sec=0, post_sec=0) == 1000
    # Ongoing: so far.
    ongoing = Event(3, "motion", "gate", T0, None)
    assert clip_length_ms(ongoing, now_ms=T0 + 20_000, pre_sec=10, post_sec=15) == 30_000
    # The recorder's own events have no clip.
    assert (
        clip_length_ms(Event(4, "disk_low", None, T0, T0), now_ms=T0, pre_sec=1, post_sec=1) is None
    )
    assert requested_range(event, now_ms=T0, pre_sec=-1, post_sec=0) is None
