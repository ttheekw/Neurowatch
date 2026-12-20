//! Which `camera.update` and `alerts.set` requests of an assistant need a
//! one-time confirmation: decided by what they do to recording, retention
//! and alerts, not by the literal values they carry.

use serde_json::{json, Map, Value};

use super::*;

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

const EVERY_DAY: [u8; 7] = [0, 1, 2, 3, 4, 5, 6];

fn rule(days: &[u8], start: &str, end: &str, mode: &str) -> Value {
    json!({"days": days, "start": start, "end": end, "mode": mode})
}

/// A camera recording locally with `recording` merged over continuous,
/// all-week recording with the recorder's default padding and a day of
/// unmarked footage kept.
fn camera(recording: Value) -> Value {
    let mut stored = json!({
        "local": {"enabled": true, "storage_path": null, "quota_gb": null},
        "mode": "continuous",
        "weekly_rules": [],
        "event_pre_sec": 10,
        "event_post_sec": 15,
        "non_event_keep_hours": 24,
    });
    for (key, value) in recording.as_object().into_iter().flatten() {
        stored[key] = value.clone();
    }
    json!({"id": "front", "name": "Front", "recording": stored})
}

fn needs_with(current: &Value, recording: Value, facts: CameraFacts) -> bool {
    let request = object(json!({"id": "front", "recording": recording}));
    camera_update_needs_confirmation(current, &request, facts)
}

fn needs(current: &Value, recording: Value) -> bool {
    needs_with(current, recording, CameraFacts::default())
}

// camera.update

#[test]
fn switching_a_camera_with_no_motion_source_to_events_needs_a_confirmation() {
    // A camera with no motion source and no plugin raising events keeps
    // nothing an event marks: events record less than continuous.
    let continuous = camera(json!({}));
    assert!(needs(&continuous, json!({"mode": "events"})));
    // Events for part of the week only: still less on those minutes.
    assert!(needs(
        &continuous,
        json!({"weekly_rules": [rule(&[5, 6], "00:00", "00:00", "events")]})
    ));
    // Back from events to continuous widens.
    let events = camera(json!({"mode": "events"}));
    assert!(!needs(&events, json!({"mode": "continuous"})));
}

#[test]
fn a_one_minute_schedule_replacing_a_continuous_one_needs_a_confirmation() {
    let all_week = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&EVERY_DAY, "00:00", "00:00", "continuous")],
    }));
    let one_minute = json!({"weekly_rules": [rule(&[0], "03:00", "03:01", "continuous")]});
    assert!(needs(&all_week, one_minute.clone()));
    // The same on a camera whose default already records continuously.
    let business_hours = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&[0, 1, 2, 3, 4], "08:00", "18:00", "continuous")],
    }));
    assert!(needs(&business_hours, one_minute));
}

#[test]
fn shorter_retention_of_unmarked_footage_needs_a_confirmation() {
    let events = camera(json!({"mode": "events", "non_event_keep_hours": 24}));
    assert!(needs(&events, json!({"non_event_keep_hours": 0})));
    assert!(needs(&events, json!({"non_event_keep_hours": 23})));
    assert!(!needs(&events, json!({"non_event_keep_hours": 24})));
    assert!(!needs(&events, json!({"non_event_keep_hours": 48})));
}

#[test]
fn less_padding_around_events_needs_a_confirmation() {
    let events = camera(json!({"mode": "events"}));
    assert!(needs(&events, json!({"event_pre_sec": 9})));
    assert!(needs(&events, json!({"event_post_sec": 0})));
    assert!(!needs(
        &events,
        json!({"event_pre_sec": 10, "event_post_sec": 15})
    ));
    assert!(!needs(
        &events,
        json!({"event_pre_sec": 30, "event_post_sec": 60})
    ));
    // A value not stored stands for the recorder's default (10 and 15
    // seconds, no unmarked footage kept).
    let defaults =
        json!({"id": "front", "recording": {"local": {"enabled": true}, "mode": "events"}});
    assert!(needs(&defaults, json!({"event_pre_sec": 5})));
    assert!(needs(&defaults, json!({"event_post_sec": 14})));
    assert!(!needs(&defaults, json!({"event_pre_sec": 10})));
    assert!(!needs(&defaults, json!({"non_event_keep_hours": 0})));
}

#[test]
fn a_schedule_shrunk_on_some_days_only_needs_a_confirmation() {
    let weekdays = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&[0, 1, 2, 3, 4], "08:00", "18:00", "continuous")],
    }));
    // Wednesday ends at noon.
    assert!(needs(
        &weekdays,
        json!({"weekly_rules": [
            rule(&[0, 1, 3, 4], "08:00", "18:00", "continuous"),
            rule(&[2], "08:00", "12:00", "continuous"),
        ]})
    ));
    // Friday records events only.
    assert!(needs(
        &weekdays,
        json!({"weekly_rules": [
            rule(&[0, 1, 2, 3], "08:00", "18:00", "continuous"),
            rule(&[4], "08:00", "18:00", "events"),
        ]})
    ));
    // Monday dropped.
    assert!(needs(
        &weekdays,
        json!({"weekly_rules": [rule(&[1, 2, 3, 4], "08:00", "18:00", "continuous")]})
    ));
}

#[test]
fn rules_across_midnight_and_whole_days_are_compared_minute_by_minute() {
    // Saturday 22:00 to Sunday 02:00.
    let overnight = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&[5], "22:00", "02:00", "continuous")],
    }));
    assert!(!needs(
        &overnight,
        json!({"weekly_rules": [rule(&[5], "22:00", "03:00", "continuous")]})
    ));
    assert!(needs(
        &overnight,
        json!({"weekly_rules": [rule(&[5], "22:00", "01:00", "continuous")]})
    ));
    // Sunday night into Monday morning wraps the week.
    let sunday_night = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&[6], "23:00", "01:00", "continuous")],
    }));
    assert!(needs(
        &sunday_night,
        json!({"weekly_rules": [rule(&[6], "23:00", "00:30", "continuous")]})
    ));
    // A whole Monday ("00:00" to "00:00") is a minute longer than 00:00 to
    // 23:59.
    let monday = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&[0], "00:00", "00:00", "continuous")],
    }));
    assert!(needs(
        &monday,
        json!({"weekly_rules": [rule(&[0], "00:00", "23:59", "continuous")]})
    ));
    assert!(!needs(
        &monday,
        json!({"weekly_rules": [rule(&[0, 1], "00:00", "00:00", "continuous")]})
    ));
    // Minutes no rule covers take the default mode: a shorter continuous
    // rule leaves 17:00 to 18:00 to the default, events.
    let events_default = camera(json!({
        "mode": "events",
        "weekly_rules": [rule(&[0], "08:00", "18:00", "continuous")],
    }));
    assert!(needs(
        &events_default,
        json!({"weekly_rules": [rule(&[0], "08:00", "17:00", "continuous")]})
    ));
    assert!(!needs(&events_default, json!({"mode": "continuous"})));
    // A longer events rule over a continuous default takes minutes away; a
    // shorter one gives them back.
    let events_rule = camera(json!({
        "weekly_rules": [rule(&[0], "08:00", "18:00", "events")],
    }));
    assert!(needs(
        &events_rule,
        json!({"weekly_rules": [rule(&[0], "08:00", "19:00", "events")]})
    ));
    assert!(!needs(
        &events_rule,
        json!({"weekly_rules": [rule(&[0], "09:00", "18:00", "events")]})
    ));
}

#[test]
fn changes_that_keep_or_widen_recording_need_no_confirmation() {
    let weekdays = camera(json!({
        "mode": "events",
        "weekly_rules": [rule(&[0, 1, 2, 3, 4], "08:00", "18:00", "continuous")],
    }));
    for recording in [
        // Longer hours.
        json!({"weekly_rules": [rule(&[0, 1, 2, 3, 4], "07:00", "19:00", "continuous")]}),
        // The weekend too.
        json!({"weekly_rules": [rule(&EVERY_DAY, "08:00", "18:00", "continuous")]}),
        // Continuous where it was events.
        json!({"mode": "continuous"}),
        // The same schedule sent back, split differently.
        json!({"weekly_rules": [
            rule(&[0, 1, 2, 3, 4], "08:00", "12:00", "continuous"),
            rule(&[0, 1, 2, 3, 4], "12:00", "18:00", "continuous"),
        ]}),
        // Recording switched on while it records.
        json!({"local": {"enabled": true}}),
        // More padding and a longer retention.
        json!({"event_pre_sec": 20, "event_post_sec": 30, "non_event_keep_hours": 48}),
    ] {
        assert!(!needs(&weekdays, recording.clone()), "{recording}");
    }
    // A camera that does not record: nothing it records can shrink.
    let switched_off = camera(json!({"local": {"enabled": false}}));
    assert!(!needs(&switched_off, json!({"mode": "events"})));
    assert!(!needs(
        &switched_off,
        json!({"local": {"enabled": true}, "mode": "events"})
    ));
    // A new name alone.
    let request = object(json!({"id": "front", "name": "Porch"}));
    assert!(!camera_update_needs_confirmation(
        &weekdays,
        &request,
        CameraFacts::default()
    ));
}

#[test]
fn a_camera_recorded_by_the_all_cameras_setting_counts_as_recording() {
    // Its own switch is off, but the recorder records every camera.
    let all = CameraFacts {
        records_all_cameras: true,
    };
    let switched_off = camera(json!({"local": {"enabled": false}}));
    assert!(needs_with(&switched_off, json!({"mode": "events"}), all));
    assert!(!needs_with(
        &switched_off,
        json!({"event_post_sec": 30}),
        all
    ));
    assert!(!needs(&switched_off, json!({"mode": "events"})));
}

#[test]
fn the_earlier_triggers_still_need_a_confirmation() {
    let recording = camera(json!({}));
    assert!(needs(&recording, json!({"local": {"enabled": false}})));
    assert!(needs(&recording, json!({"mode": "off"})));
    let scheduled = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&[0], "08:00", "18:00", "continuous")],
    }));
    assert!(needs(&scheduled, json!({"weekly_rules": []})));
    // A new schedule with an "off" rule, even where it does not record
    // less (the default is off anyway).
    assert!(needs(
        &scheduled,
        json!({"weekly_rules": [
            rule(&[0], "08:00", "18:00", "continuous"),
            rule(&[1], "08:00", "18:00", "off"),
        ]})
    ));
}

#[test]
fn settings_that_cannot_be_laid_out_need_a_confirmation() {
    let recording = camera(json!({}));
    for bad in [
        // Overlapping rules.
        json!({"weekly_rules": [
            rule(&[0], "08:00", "18:00", "continuous"),
            rule(&[0], "12:00", "20:00", "continuous"),
        ]}),
        // Not a time.
        json!({"weekly_rules": [rule(&[0], "08:00", "24:00", "continuous")]}),
        // Not a day.
        json!({"weekly_rules": [rule(&[7], "08:00", "18:00", "continuous")]}),
        // Not a mode.
        json!({"mode": "sometimes"}),
        json!({"event_pre_sec": -1}),
        json!("events"),
    ] {
        assert!(needs(&recording, bad.clone()), "{bad}");
    }
    // A stored schedule the recorder could not read: any recording change
    // needs one, a new name does not.
    let unreadable = camera(json!({
        "mode": "off",
        "weekly_rules": [rule(&[0], "08:00", "24:00", "continuous")],
    }));
    assert!(needs(&unreadable, json!({"event_post_sec": 30})));
    let request = object(json!({"id": "front", "name": "Porch"}));
    assert!(!camera_update_needs_confirmation(
        &unreadable,
        &request,
        CameraFacts::default()
    ));
}

#[test]
fn the_recording_settings_are_merged_as_the_recorder_merges_them() {
    let stored = json!({
        "local": {"enabled": true, "storage_path": "x", "quota_gb": 5},
        "mode": "events",
        "weekly_rules": [rule(&[0], "08:00", "18:00", "continuous")],
    });
    let merged = merge_recording(
        &stored,
        &object(json!({"local": {"enabled": false}, "weekly_rules": []})),
    );
    assert_eq!(
        merged,
        json!({
            "local": {"enabled": false, "storage_path": "x", "quota_gb": 5},
            "mode": "events",
            "weekly_rules": [],
        })
    );
}

// alerts.set

/// An enabled rule as the recorder stores it.
fn stored_rule() -> Value {
    json!({
        "id": "night",
        "name": "Motion at night",
        "enabled": true,
        "kinds": ["motion", "camera_offline"],
        "plugins": ["nw.detect"],
        "cameras": ["front", "back"],
        "schedule": [{"days": [0, 1, 2, 3, 4], "start": "22:00", "end": "06:00"}],
        "cooldown_sec": 60,
        "channels": ["phone"],
    })
}

/// `rule` with `changes` set, as an assistant sends it (`channel_ids`) and
/// the recorder stores it.
fn sent(rule: &Value, changes: Value) -> Value {
    let mut projected = project_alert_rule(rule);
    for (key, value) in changes.as_object().into_iter().flatten() {
        projected[key] = value.clone();
    }
    let rules = alert_rules_for_recorder(&object(json!({"rules": [projected]})));
    rules.into_iter().next().unwrap()
}

fn silences(changes: Value) -> bool {
    let current = [stored_rule()];
    alerts_set_needs_confirmation(&current, &[sent(&stored_rule(), changes)])
}

#[test]
fn a_rule_sent_back_as_the_assistant_read_it_is_unchanged() {
    let current = [stored_rule()];
    let read = project_alert_rule(&stored_rule());
    assert_eq!(read["channel_ids"], json!(["phone"]));
    let back = alert_rules_for_recorder(&object(json!({"rules": [read]})));
    assert!(!alerts_set_needs_confirmation(&current, &back));
    // A rule stored with its defaults left out is read the same way.
    let sparse = json!({"id": "all", "name": "All", "kinds": ["motion"], "channels": ["phone"]});
    let back = alert_rules_for_recorder(&object(json!({"rules": [project_alert_rule(&sparse)]})));
    assert!(!alerts_set_needs_confirmation(&[sparse], &back));
}

#[test]
fn edits_that_silence_an_enabled_rule_need_a_confirmation() {
    for changes in [
        // Kinds or plugins that never fire, or fewer of them.
        json!({"kinds": ["tamper"]}),
        json!({"kinds": ["motion"]}),
        json!({"kinds": []}),
        json!({"plugins": ["nw.nothing"]}),
        json!({"plugins": []}),
        // A camera that does not exist instead of the ones it watched.
        json!({"cameras": ["nowhere"]}),
        json!({"cameras": ["front"]}),
        // One minute a week.
        json!({"schedule": [{"days": [0], "start": "03:00", "end": "03:01"}]}),
        // Shorter nights.
        json!({"schedule": [{"days": [0, 1, 2, 3, 4], "start": "23:00", "end": "06:00"}]}),
        // The longest cooldown.
        json!({"cooldown_sec": 86_400}),
        json!({"cooldown_sec": 61}),
        // A channel nobody watches instead of the phone.
        json!({"channel_ids": ["unwatched"]}),
        json!({"channel_ids": []}),
        // Disabled.
        json!({"enabled": false}),
    ] {
        assert!(silences(changes.clone()), "{changes}");
    }
}

#[test]
fn a_removed_rule_needs_a_confirmation() {
    let current = [stored_rule()];
    assert!(alerts_set_needs_confirmation(&current, &[]));
    // Another rule with the same settings but a new id does not replace it.
    let renamed_id = sent(&stored_rule(), json!({"id": "night-2"}));
    assert!(alerts_set_needs_confirmation(&current, &[renamed_id]));
}

#[test]
fn strictly_wider_edits_new_rules_and_renames_need_no_confirmation() {
    for changes in [
        json!({"name": "Anything at night"}),
        json!({"kinds": ["motion", "camera_offline", "tamper"]}),
        json!({"plugins": ["nw.detect", "nw.motion"]}),
        json!({"plugins": ["*"]}),
        // Every camera.
        json!({"cameras": []}),
        json!({"cameras": ["front", "back", "side"]}),
        // Longer nights, every night, always.
        json!({"schedule": [{"days": [0, 1, 2, 3, 4], "start": "21:00", "end": "07:00"}]}),
        json!({"schedule": [{"days": [0, 1, 2, 3, 4, 5, 6], "start": "22:00", "end": "06:00"}]}),
        json!({"schedule": []}),
        json!({"cooldown_sec": 0}),
        json!({"channel_ids": ["phone", "desk"]}),
        json!({"enabled": true}),
    ] {
        assert!(!silences(changes.clone()), "{changes}");
    }
    // A new rule next to the one there is.
    let current = [stored_rule()];
    let extra = json!({"id": "day", "name": "Day", "kinds": ["motion"], "channels": ["phone"]});
    assert!(!alerts_set_needs_confirmation(
        &current,
        &[stored_rule(), extra]
    ));
}

#[test]
fn a_schedule_that_was_always_on_cannot_be_narrowed_freely() {
    let always = json!({"id": "a", "name": "A", "kinds": ["motion"], "channels": ["phone"]});
    let current = [always.clone()];
    let nights = sent(
        &always,
        json!({"schedule": [{"days": [0, 1, 2, 3, 4, 5, 6], "start": "22:00", "end": "06:00"}]}),
    );
    assert!(alerts_set_needs_confirmation(&current, &[nights]));
    // Every minute of the week in windows is as wide as always.
    let whole_week = sent(
        &always,
        json!({"schedule": [{"days": [0, 1, 2, 3, 4, 5, 6], "start": "00:00", "end": "23:59"},
                            {"days": [0, 1, 2, 3, 4, 5, 6], "start": "23:59", "end": "00:00"}]}),
    );
    assert!(!alerts_set_needs_confirmation(&current, &[whole_week]));
    // A plugin list was every plugin.
    let any = json!({"id": "a", "name": "A", "plugins": ["*"], "channels": ["phone"]});
    let one = sent(&any, json!({"plugins": ["nw.detect"]}));
    assert!(alerts_set_needs_confirmation(&[any], &[one]));
    // A camera list was every camera.
    let every = json!({"id": "a", "name": "A", "kinds": ["motion"], "channels": ["phone"]});
    let front = sent(&every, json!({"cameras": ["front"]}));
    assert!(alerts_set_needs_confirmation(&[every], &[front]));
}

#[test]
fn a_disabled_rule_may_be_edited_or_enabled_freely() {
    let mut disabled = stored_rule();
    disabled["enabled"] = json!(false);
    let current = [disabled.clone()];
    for changes in [
        json!({"kinds": ["tamper"], "cooldown_sec": 86_400}),
        json!({"enabled": true, "channel_ids": ["unwatched"]}),
    ] {
        let rule = sent(&disabled, changes.clone());
        assert!(
            !alerts_set_needs_confirmation(&current, &[rule]),
            "{changes}"
        );
    }
    assert!(!alerts_set_needs_confirmation(&current, &[]));
}

#[test]
fn a_rule_that_cannot_be_compared_needs_a_confirmation() {
    let current = [stored_rule()];
    for changes in [
        // Not a time, start equal to end, not a day.
        json!({"schedule": [{"days": [0], "start": "25:00", "end": "06:00"}]}),
        json!({"schedule": [{"days": [0, 1, 2, 3, 4, 5, 6], "start": "22:00", "end": "22:00"}]}),
        json!({"schedule": [{"days": [9], "start": "22:00", "end": "06:00"}]}),
        // A kind the recorder does not know.
        json!({"kinds": ["motion", "camera_offline", "teleport"]}),
        json!({"cooldown_sec": "never"}),
    ] {
        let rule = sent(&stored_rule(), changes.clone());
        assert!(
            alerts_set_needs_confirmation(&current, &[rule]),
            "{changes}"
        );
    }
    // A stored rule the recorder could not read counts as enabled.
    let unreadable = json!({"id": "x", "enabled": true});
    assert!(alerts_set_needs_confirmation(
        &[unreadable.clone()],
        &[unreadable]
    ));
}

#[test]
fn alert_minutes_follow_the_recorders_windows() {
    use crate::alerts::config::AlertWindow;
    let windows = [
        ("08:00", "18:00", vec![0, 2]),
        ("22:00", "06:00", vec![6]),
        ("23:59", "00:01", vec![3]),
        ("00:00", "23:59", vec![5]),
    ];
    for (start, end, days) in windows {
        let window = AlertWindow {
            days,
            start: start.into(),
            end: end.into(),
        };
        let minutes = alert_minutes(std::slice::from_ref(&window)).unwrap();
        for (index, active) in minutes.iter().enumerate() {
            let day = u8::try_from(index / 1440).unwrap();
            assert_eq!(
                *active,
                window.contains(day, index % 1440),
                "{start}-{end} at minute {index}"
            );
        }
    }
    assert!(alert_minutes(&[]).unwrap().iter().all(|active| *active));
}
