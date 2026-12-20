//! The event-clip gate on a made-up camera: 10 pictures a second (one each
//! 100 ms) with a keyframe every second unless a test says otherwise, and
//! events at chosen times.
use super::*;
use nw_backup_protocol::ticket::{
    BackupMode, DEFAULT_POST_ROLL_S, DEFAULT_PRE_ROLL_S, MAX_POST_ROLL_S, MAX_PRE_ROLL_S,
};

/// The camera's first picture, µs since the Unix epoch.
const T0: i64 = 1_800_000_000_000_000;

/// `ms` after the first picture.
fn at(ms: i64) -> i64 {
    T0 + ms * 1000
}

/// Picture `n` (at `n` × 100 ms), a keyframe every `gop` pictures.
fn picture_in(n: i64, gop: i64, bytes: usize) -> MediaUnit {
    let keyframe = n % gop == 0;
    MediaUnit {
        media: MediaKind::Video,
        flags: if keyframe { flags::KEYFRAME } else { 0 },
        track: 0,
        seq: 0,
        time_us: at(n * 100),
        pts_ns: Some(n as u64 * 100_000_000),
        dts_ns: Some(n as u64 * 100_000_000),
        data: vec![n as u8; bytes],
    }
}

fn picture(n: i64) -> MediaUnit {
    picture_in(n, 10, 1000)
}

/// A sound frame for the time `ms`.
fn sound(ms: i64) -> MediaUnit {
    MediaUnit {
        media: MediaKind::Audio,
        flags: flags::KEYFRAME,
        track: 0,
        seq: 0,
        time_us: at(ms),
        pts_ns: None,
        dts_ns: None,
        data: vec![0xAA; 50],
    }
}

/// Pictures `range` into the gate.
fn pictures(gate: &mut EventGate, range: std::ops::Range<i64>, out: &mut Vec<Output>) {
    for n in range {
        gate.unit(picture(n), out);
    }
}

/// An event from `start_ms` to `end_ms`, told as it happens: units before
/// its start, the start, units until its end, the end.
fn event_between(gate: &mut EventGate, id: i64, start_ms: i64, end_ms: i64, out: &mut Vec<Output>) {
    gate.event_started(id, at(start_ms), out);
    pictures(gate, start_ms / 100 + 1..end_ms / 100 + 1, out);
    gate.event_ended(id, at(start_ms), at(end_ms), out);
}

/// The picture numbers sent, in order.
fn sent_pictures(out: &[Output]) -> Vec<i64> {
    out.iter()
        .filter_map(|output| match output {
            Output::Unit(unit) if unit.media == MediaKind::Video => {
                Some((unit.time_us - T0) / 100_000)
            }
            _ => None,
        })
        .collect()
}

/// The first unit sent of every clip, as (picture, flagged discontinuous).
fn clip_starts(out: &[Output]) -> Vec<(i64, bool)> {
    let mut starts = Vec::new();
    let mut new_clip = true;
    for output in out {
        match output {
            Output::Unit(unit) if new_clip && unit.media == MediaKind::Video => {
                assert!(unit.keyframe(), "a clip starts at a keyframe");
                starts.push(((unit.time_us - T0) / 100_000, unit.discontinuity()));
                new_clip = false;
            }
            Output::EndClip => new_clip = true,
            _ => {}
        }
    }
    starts
}

fn clip_ends(out: &[Output]) -> usize {
    out.iter().filter(|o| matches!(o, Output::EndClip)).count()
}

/// Time reported left out, ms after the first picture.
fn left_out(out: &[Output]) -> Vec<(i64, i64)> {
    out.iter()
        .filter_map(|output| match output {
            Output::LeftOut { from_us, to_us } => {
                Some(((from_us - T0) / 1000, (to_us - T0) / 1000))
            }
            _ => None,
        })
        .collect()
}

fn settings(pre_s: u32, post_s: u32) -> ClipSettings {
    ClipSettings::seconds(pre_s, post_s)
}

#[test]
fn between_events_nothing_is_sent() {
    let mut gate = EventGate::new(settings(2, 3));
    let mut out = Vec::new();
    pictures(&mut gate, 0..300, &mut out);
    assert!(out.is_empty(), "{out:?}");
    assert!(!gate.in_clip());
    // Only about the pre-roll is held: from the last keyframe at or before
    // two seconds back (picture 270 of 299).
    let (bytes, units) = gate.held();
    assert_eq!(units, 30);
    assert_eq!(bytes, 30 * 1000);
}

#[test]
fn a_clip_starts_at_the_earliest_keyframe_in_the_pre_roll() {
    let mut gate = EventGate::new(settings(2, 3));
    let mut out = Vec::new();
    pictures(&mut gate, 0..76, &mut out);
    // The event at 7.5 s: the pre-roll is 5.5–7.5 s; its keyframes are at
    // 6 s and 7 s. The buffer also holds 5.0–5.9 s (for an earlier start):
    // those are not sent.
    gate.event_started(1, at(7_500), &mut out);
    assert!(gate.in_clip());
    assert_eq!(sent_pictures(&out), (60..76).collect::<Vec<_>>());
    assert_eq!(clip_starts(&out), vec![(60, false)]);
    assert!(left_out(&out).is_empty(), "nothing was sent before: no gap");
    assert_eq!(gate.held(), (0, 0), "the buffer was sent");
    // Live from then on.
    pictures(&mut gate, 76..80, &mut out);
    assert_eq!(sent_pictures(&out).last(), Some(&79));
}

#[test]
fn pictures_before_the_first_keyframe_are_never_sent() {
    let mut gate = EventGate::new(settings(5, 1));
    let mut out = Vec::new();
    // The capture starts in the middle of a picture group.
    for n in 5..13 {
        gate.unit(picture(n), &mut out);
    }
    assert_eq!(gate.held().1, 3, "only from keyframe 10 on");
    gate.event_started(1, at(1_200), &mut out);
    assert_eq!(sent_pictures(&out), vec![10, 11, 12]);
    assert_eq!(clip_starts(&out), vec![(10, false)]);
}

#[test]
fn a_long_picture_group_starts_the_clip_at_its_keyframe_before_the_pre_roll() {
    // A keyframe every 5 s; a 2 s pre-roll.
    let mut gate = EventGate::new(settings(2, 1));
    let mut out = Vec::new();
    for n in 0..90 {
        gate.unit(picture_in(n, 50, 1000), &mut out);
    }
    // The event at 8.9 s: no keyframe in 6.9–8.9 s, so from the one at 5 s
    // (the buffer kept it for this).
    gate.event_started(1, at(8_900), &mut out);
    assert_eq!(sent_pictures(&out), (50..90).collect::<Vec<_>>());
}

#[test]
fn an_empty_buffer_waits_for_the_next_keyframe() {
    let mut gate = EventGate::new(settings(2, 1));
    let mut out = Vec::new();
    pictures(&mut gate, 0..14, &mut out);
    gate.new_track();
    gate.event_started(1, at(1_400), &mut out);
    assert!(gate.in_clip());
    pictures(&mut gate, 14..22, &mut out);
    assert_eq!(sent_pictures(&out), vec![20, 21], "from the next keyframe");
}

#[test]
fn a_clip_ends_at_the_first_keyframe_after_the_post_roll_and_is_finished_at_once() {
    let mut gate = EventGate::new(settings(1, 3));
    let mut out = Vec::new();
    pictures(&mut gate, 0..76, &mut out);
    event_between(&mut gate, 1, 7_500, 8_000, &mut out);
    // Post-roll until 11 s: 11.0 s is in it, 11.1–11.9 s finish its
    // picture group, and the keyframe at 12 s ends the clip.
    pictures(&mut gate, 81..150, &mut out);
    let sent = sent_pictures(&out);
    assert_eq!(sent.first(), Some(&70));
    assert_eq!(sent.last(), Some(&119));
    assert_eq!(sent, (70..120).collect::<Vec<_>>(), "nothing skipped");
    assert_eq!(clip_ends(&out), 1);
    assert!(matches!(out.last(), Some(Output::EndClip)));
    assert!(!gate.in_clip());
    assert!(left_out(&out).is_empty());
}

#[test]
fn a_camera_without_keyframes_still_ends_its_clip() {
    // One keyframe, then none: the clip ends CLOSE_GRACE_US after its
    // post-roll.
    let mut gate = EventGate::new(settings(1, 1));
    let mut out = Vec::new();
    gate.unit(picture_in(0, 100_000, 100), &mut out);
    gate.event_started(1, at(0), &mut out);
    gate.event_ended(1, at(0), at(0), &mut out);
    for n in 1..200 {
        gate.unit(picture_in(n, 100_000, 100), &mut out);
    }
    assert_eq!(clip_ends(&out), 1);
    // Until 1 s, then 10 s of grace: the picture at 11.1 s ends it.
    assert_eq!(sent_pictures(&out).last(), Some(&110));
}

#[test]
fn overlapping_and_back_to_back_events_make_one_clip() {
    let mut gate = EventGate::new(settings(1, 2));
    let mut out = Vec::new();
    pictures(&mut gate, 0..51, &mut out);
    // A: 5–6 s (post-roll to 8 s). B starts in A's post-roll, at 7 s.
    event_between(&mut gate, 1, 5_000, 6_000, &mut out);
    gate.event_started(2, at(7_000), &mut out);
    pictures(&mut gate, 61..80, &mut out);
    // C overlaps B: starts at 8 s, B ends at 9 s, C at 10 s.
    gate.event_started(3, at(8_000), &mut out);
    pictures(&mut gate, 80..91, &mut out);
    gate.event_ended(2, at(7_000), at(9_000), &mut out);
    pictures(&mut gate, 91..101, &mut out);
    gate.event_ended(3, at(8_000), at(10_000), &mut out);
    // D starts during C's closing picture group (after its post-roll, before
    // the next keyframe): still the same clip.
    pictures(&mut gate, 101..125, &mut out);
    gate.event_started(4, at(12_500), &mut out);
    gate.event_ended(4, at(12_500), at(12_600), &mut out);
    pictures(&mut gate, 125..200, &mut out);

    assert_eq!(clip_ends(&out), 1, "one clip");
    assert!(left_out(&out).is_empty(), "no gap inside it");
    assert_eq!(clip_starts(&out), vec![(40, false)]);
    // Every picture from the pre-roll's keyframe to D's post-roll (14.6 s)
    // and its picture group.
    assert_eq!(sent_pictures(&out), (40..150).collect::<Vec<_>>());
}

#[test]
fn a_clip_that_follows_within_the_pre_roll_continues_without_a_gap() {
    let mut gate = EventGate::new(settings(2, 1));
    let mut out = Vec::new();
    pictures(&mut gate, 0..21, &mut out);
    event_between(&mut gate, 1, 2_000, 2_500, &mut out);
    // Post-roll to 3.5 s; the keyframe at 4 s ends the clip and is held.
    pictures(&mut gate, 26..46, &mut out);
    assert_eq!(clip_ends(&out), 1);
    // The next event at 4.5 s: its pre-roll reaches back to 2.5 s, so the
    // held keyframe at 4 s starts it, right after the last picture sent.
    gate.event_started(2, at(4_500), &mut out);
    assert!(left_out(&out).is_empty(), "no time was left out");
    assert_eq!(clip_starts(&out), vec![(0, false), (40, false)]);
    let sent = sent_pictures(&out);
    assert_eq!(sent, (0..46).collect::<Vec<_>>(), "no picture missing");
}

#[test]
fn time_between_distinct_clips_is_reported_once_the_next_starts() {
    let mut gate = EventGate::new(settings(1, 1));
    let mut out = Vec::new();
    pictures(&mut gate, 0..21, &mut out);
    event_between(&mut gate, 1, 2_000, 2_500, &mut out);
    pictures(&mut gate, 26..100, &mut out);
    assert_eq!(clip_ends(&out), 1);
    assert!(left_out(&out).is_empty(), "said when the next clip starts");
    // The first clip: 1.0 s (pre-roll keyframe) to 3.9 s (the keyframe at
    // 4 s ended it).
    assert_eq!(sent_pictures(&out).last(), Some(&39));

    gate.event_started(2, at(9_950), &mut out);
    pictures(&mut gate, 100..130, &mut out);
    // The second clip starts at the keyframe at 9 s; 3.9–9 s was left out.
    assert_eq!(left_out(&out), vec![(3_900, 9_000)]);
    assert_eq!(
        clip_starts(&out),
        vec![(10, false), (90, true)],
        "the second clip's first picture is marked as after a gap"
    );
    let gap_at = out
        .iter()
        .position(|o| matches!(o, Output::LeftOut { .. }))
        .unwrap();
    assert!(
        matches!(out[gap_at - 1], Output::EndClip),
        "the first clip was finished before"
    );
    assert_eq!(clip_ends(&out), 1, "the second clip is still going on");
}

#[test]
fn the_pre_roll_buffer_stays_within_its_caps() {
    // 60 s of pre-roll at 2 MB a picture would be over a gigabyte.
    let mut gate = EventGate::new(settings(60, 5));
    let mut out = Vec::new();
    let big = 2 * 1024 * 1024;
    for n in 0..400 {
        gate.unit(picture_in(n, 10, big), &mut out);
        let (bytes, units) = gate.held();
        assert!(bytes <= PRE_ROLL_MAX_BYTES, "{bytes} bytes at {n}");
        assert!(units <= PRE_ROLL_MAX_UNITS);
    }
    // It keeps whole picture groups, newest first.
    let (bytes, units) = gate.held();
    assert!(units > 0 && units % 10 == 0, "{units}");
    assert_eq!(bytes, units * big);
    gate.event_started(1, at(39_950), &mut out);
    let sent = sent_pictures(&out);
    assert_eq!(sent.first().map(|n| n % 10), Some(0), "from a keyframe");
    assert_eq!(sent.last(), Some(&399));

    // One picture group larger than the cap (no keyframe after the first)
    // is dropped whole, not kept growing.
    let mut stuck = EventGate::new(settings(60, 5));
    let mut out = Vec::new();
    for n in 0..100 {
        stuck.unit(picture_in(n, 1_000_000, big), &mut out);
        assert!(stuck.held().0 <= PRE_ROLL_MAX_BYTES);
    }
    assert!(out.is_empty());

    // Sound alone (tiny units) is capped by count.
    let mut chatty = EventGate::new(settings(60, 5));
    let mut out = Vec::new();
    chatty.unit(picture(0), &mut out);
    for k in 0..(PRE_ROLL_MAX_UNITS as i64 + 500) {
        chatty.unit(sound(k / 1000), &mut out);
        assert!(chatty.held().1 <= PRE_ROLL_MAX_UNITS);
    }
}

#[test]
fn sound_in_a_clip_starts_with_its_first_picture() {
    let mut gate = EventGate::new(settings(2, 1));
    let mut out = Vec::new();
    // Sound arrives 150 ms after the pictures of its time, every 50 ms.
    for n in 0..76 {
        gate.unit(picture(n), &mut out);
        for ms in [n * 100 - 150, n * 100 - 100] {
            if ms >= 0 {
                gate.unit(sound(ms), &mut out);
            }
        }
    }
    gate.event_started(1, at(7_500), &mut out);
    let first_picture = at(6_000);
    let sound_times: Vec<i64> = out
        .iter()
        .filter_map(|o| match o {
            Output::Unit(unit) if unit.media == MediaKind::Audio => Some(unit.time_us),
            _ => None,
        })
        .collect();
    assert!(!sound_times.is_empty());
    assert!(
        sound_times.iter().all(|&t| t >= first_picture),
        "no sound from before the clip's first picture"
    );
    assert_eq!(sound_times.first(), Some(&first_picture));
    // The first unit of the clip is its keyframe, not sound.
    assert!(matches!(&out[0], Output::Unit(u) if u.media == MediaKind::Video && u.keyframe()));
    // Sound before the first keyframe ever held is not kept either.
    let mut early = EventGate::new(settings(2, 1));
    early.unit(sound(0), &mut out);
    assert_eq!(early.held(), (0, 0));
}

#[test]
fn an_event_seen_only_ending_is_a_clip_unless_its_post_roll_is_over() {
    let mut gate = EventGate::new(settings(1, 2));
    let mut out = Vec::new();
    pictures(&mut gate, 0..51, &mut out);
    // Started and ended between two looks: a clip of its own.
    gate.event_ended(7, at(4_800), at(4_900), &mut out);
    assert!(gate.in_clip());
    assert_eq!(clip_starts(&out), vec![(40, false)]);
    pictures(&mut gate, 51..100, &mut out);
    assert_eq!(clip_ends(&out), 1);
    assert_eq!(
        sent_pictures(&out).last(),
        Some(&69),
        "to 6.9 s, then the keyframe at 7 s"
    );

    // One that ended long ago (its post-roll over) starts nothing.
    let before = out.len();
    gate.event_ended(8, at(1_000), at(2_000), &mut out);
    assert_eq!(out.len(), before);
    assert!(!gate.in_clip());
}

#[test]
fn switching_from_continuous_finishes_the_object_and_reports_the_time_until_the_first_clip() {
    let mut out = Vec::new();
    let mut gate = EventGate::after_continuous(settings(1, 1), at(0), &mut out);
    assert_eq!(out, vec![Output::EndClip], "the open object is finished");
    out.clear();
    // The switch came in the middle of a picture group.
    for n in 5..60 {
        gate.unit(picture(n), &mut out);
    }
    assert!(out.is_empty());
    gate.event_started(1, at(5_950), &mut out);
    assert_eq!(left_out(&out), vec![(0, 5_000)]);
    assert_eq!(clip_starts(&out), vec![(50, true)]);

    // Straight after the switch, a keyframe and at once an event: no hole.
    let mut out = Vec::new();
    let mut prompt = EventGate::after_continuous(settings(1, 1), at(1_000), &mut out);
    prompt.unit(picture(10), &mut out);
    prompt.event_started(1, at(1_000), &mut out);
    assert!(left_out(&out).is_empty());
    assert_eq!(clip_starts(&out), vec![(10, false)]);
}

#[test]
fn switching_back_to_continuous_sends_the_pre_roll_and_ends_the_gate() {
    // Between clips: the buffer goes out from its keyframe.
    let mut gate = EventGate::new(settings(2, 1));
    let mut out = Vec::new();
    pictures(&mut gate, 0..21, &mut out);
    event_between(&mut gate, 1, 2_000, 2_100, &mut out);
    pictures(&mut gate, 22..95, &mut out);
    assert_eq!(clip_ends(&out), 1);
    let before = out.len();
    gate.into_continuous(at(9_500), &mut out);
    let switched = &out[before..];
    assert_eq!(left_out(switched), vec![(3_900, 7_000)]);
    assert_eq!(sent_pictures(switched), (70..95).collect::<Vec<_>>());
    assert_eq!(clip_starts(switched), vec![(70, true)]);
    assert_eq!(
        clip_ends(switched),
        0,
        "continuous goes on in the same object"
    );

    // During a clip: nothing to do, the units go on.
    let mut gate = EventGate::new(settings(2, 1));
    let mut out = Vec::new();
    pictures(&mut gate, 0..21, &mut out);
    gate.event_started(1, at(2_000), &mut out);
    let before = out.len();
    gate.into_continuous(at(2_000), &mut out);
    assert_eq!(out.len(), before);

    // Waiting for a keyframe, after earlier footage: the time is said.
    let mut out = Vec::new();
    let mut gate = EventGate::after_continuous(settings(1, 1), at(0), &mut out);
    gate.unit(picture(3), &mut out);
    gate.event_started(1, at(300), &mut out);
    gate.into_continuous(at(400), &mut out);
    assert_eq!(left_out(&out), vec![(0, 400)]);
}

#[test]
fn new_rolls_apply_from_the_next_event() {
    let mut gate = EventGate::new(settings(1, 1));
    let mut out = Vec::new();
    pictures(&mut gate, 0..60, &mut out);
    gate.set_settings(settings(4, 1));
    assert_eq!(gate.settings().pre_roll_s(), 4);
    // The buffer has only what 1 s needed (from 4.0 s) until it fills again.
    pictures(&mut gate, 60..100, &mut out);
    gate.event_started(1, at(9_950), &mut out);
    assert_eq!(
        sent_pictures(&out).first(),
        Some(&60),
        "4 s back: 5.95 s → 6 s"
    );
}

#[test]
fn clip_settings_come_from_the_grant_and_continuous_has_none() {
    let grant = |mode, pre, post| CameraGrant {
        camera_id: "cam".into(),
        retention_s: 3600,
        sound: false,
        limits: nw_backup_protocol::limits::Limits::P1080_10,
        hot_s: 0,
        move_every_s: 0,
        stream: None,
        seal_key: None,
        priced: None,
        require_sealed: false,
        mode,
        pre_roll_s: pre,
        post_roll_s: post,
        trip_name: None,
        trip_ends_at_ms: None,
    };
    assert_eq!(
        ClipSettings::for_grant(&grant(BackupMode::Continuous, Some(9), Some(9))),
        None
    );
    let defaults = ClipSettings::for_grant(&grant(BackupMode::Events, None, None)).unwrap();
    assert_eq!(
        (defaults.pre_roll_s(), defaults.post_roll_s()),
        (DEFAULT_PRE_ROLL_S, DEFAULT_POST_ROLL_S)
    );
    let chosen = ClipSettings::for_grant(&grant(BackupMode::Events, Some(0), Some(45))).unwrap();
    assert_eq!((chosen.pre_roll_us, chosen.post_roll_us), (0, 45_000_000));
    let huge = ClipSettings::for_grant(&grant(BackupMode::Events, Some(u32::MAX), Some(u32::MAX)))
        .unwrap();
    assert_eq!(
        (huge.pre_roll_s(), huge.post_roll_s()),
        (MAX_PRE_ROLL_S, MAX_POST_ROLL_S)
    );
}

#[test]
fn too_many_open_events_are_not_followed_but_still_give_their_post_roll() {
    let mut gate = EventGate::new(settings(1, 1));
    let mut out = Vec::new();
    pictures(&mut gate, 0..11, &mut out);
    for id in 0..(MAX_OPEN_EVENTS as i64 + 50) {
        gate.event_started(id, at(1_000), &mut out);
    }
    assert_eq!(gate.open_events().len(), MAX_OPEN_EVENTS);
    for id in 0..MAX_OPEN_EVENTS as i64 {
        gate.event_ended(id, at(1_000), at(1_000), &mut out);
    }
    assert!(gate.open_events().is_empty());
    pictures(&mut gate, 11..60, &mut out);
    assert_eq!(clip_ends(&out), 1, "the clip still ends");
}
