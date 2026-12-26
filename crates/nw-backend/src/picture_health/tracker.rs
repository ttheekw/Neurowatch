//! What one camera's pictures add up to over time: a detector's vote
//! becomes a finding only after several pictures in a row agree, an event
//! is raised at most once per kind in a cooldown and once per camera in a
//! shorter limit, and a finding clears after clean pictures. Pure: the
//! worker feeds it [`Sample`]s and carries out its [`Action`]s.

use std::collections::BTreeMap;

use nw_core::picture_health::{Finding, FindingKind, Hint, HintKind};
use serde::{Deserialize, Serialize};

use super::analyze::{Analysis, Thresholds};
use super::detect::{Candidate, Vote};

/// A first candidate is looked at again this soon, so a finding is
/// confirmed in minutes, not after a whole interval.
pub const RECHECK_MS: i64 = 2 * 60 * 1000;
/// At most one event of a kind per camera in this long.
pub const KIND_COOLDOWN_MS: i64 = 6 * 60 * 60 * 1000;
/// At most one picture-health event per camera in this long.
pub const CAMERA_LIMIT_MS: i64 = 30 * 60 * 1000;
/// No ordinary night lasts this long: a flat dark or grey picture this old
/// is no night.
pub const LONG_MS: i64 = 16 * 60 * 60 * 1000;
/// Clean pictures in a row that clear a finding.
const CLEAN_TO_CLEAR: u8 = 2;
/// Night pictures with glare in a row that show the hint…
const GLARE_TO_SHOW: u8 = 2;
/// …and clean night pictures in a row that clear it.
const GLARE_CLEAN_TO_CLEAR: u8 = 2;
/// Motion events in the last hour that are "many".
pub const MANY_MOTIONS: u32 = 30;
/// A flat dark picture is sudden when the last detailed picture, at most
/// two intervals before, was at least this bright.
const LIT_BEFORE: f32 = 50.0;
/// A colourful picture matching the scene at least this well shows the
/// camera does colour.
pub const COLOUR_MATCH: f32 = 0.6;
/// Local hours (inclusive) of full daylight, when a grey picture is no IR
/// night.
const DAY_HOURS: std::ops::RangeInclusive<u8> = 10..=15;

pub const STATE_VERSION: u32 = 1;

/// What is kept of a camera's tracker across restarts (`state.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackerState {
    pub version: u32,
    /// The finding shown now, if any.
    pub active: Option<Finding>,
    /// The last event raised for each kind (by [`FindingKind::slug`]).
    pub last_event_ms: BTreeMap<String, i64>,
    /// The last event raised for this camera.
    pub last_any_event_ms: Option<i64>,
    /// Since when the picture has been grey.
    pub mono_since_ms: Option<i64>,
    /// The camera has been seen in colour.
    pub color_capable: bool,
    /// The last picture with detail: when, and its mean luma.
    pub last_detailed: Option<(i64, f32)>,
    /// Since when the picture has been flat and dark.
    pub dark_flat_since_ms: Option<i64>,
    /// It went dark in daylight hours.
    pub dark_began_by_day: bool,
    /// The picture went dark by day once and came back: a room whose lights
    /// are switched off, not a covered camera.
    pub lights_go_off: bool,
    pub hint: Option<Hint>,
}

/// One analysed picture of the camera.
#[derive(Debug, Clone)]
pub struct Sample<'a> {
    pub at_ms: i64,
    pub analysis: &'a Analysis,
    /// The recorder's local hour, when known.
    pub local_hour: Option<u8>,
    /// The time between scheduled checks.
    pub interval_ms: i64,
    /// The camera's motion events in the last hour.
    pub motion_last_hour: u32,
    pub thresholds: Thresholds,
    /// The camera has detection zones or privacy masks.
    pub zones_or_masks: bool,
    /// The camera can be steered (PTZ): it may look elsewhere on purpose.
    pub steerable: bool,
}

/// What the worker should do after a sample.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A finding was confirmed; raise an event for it when `event`.
    Raise { finding: Finding, event: bool },
    /// The finding of this kind cleared.
    Clear(FindingKind),
    /// Look again this many ms from now.
    Recheck(i64),
    /// The hint was shown, changed or cleared.
    Hint(Option<Hint>),
    /// [`TrackerState`] changed: save it.
    Persist,
}

/// One camera's tracker.
#[derive(Debug, Clone, Default)]
pub struct CameraTracker {
    pub state: TrackerState,
    /// The candidate seen in a row, and how many times.
    pending: Option<(FindingKind, u8)>,
    /// Clean pictures in a row for the active finding.
    clean: u8,
    glare_seen: u8,
    glare_clean: u8,
}

/// Pictures in a row that confirm `kind`.
pub fn needed(kind: FindingKind, thresholds: &Thresholds) -> u8 {
    let own = match kind {
        FindingKind::Covered
        | FindingKind::Blinded
        | FindingKind::PartlyCovered
        | FindingKind::Moved => 2,
        // Fog and rain fade; a stuck filter is told from an IR night by time.
        FindingKind::Defocused | FindingKind::StuckNightMode => 3,
    };
    own + thresholds.extra_confirmations
}

impl CameraTracker {
    pub fn with_state(mut state: TrackerState) -> Self {
        state.version = STATE_VERSION;
        Self {
            state,
            ..Self::default()
        }
    }

    /// "This view is correct": every finding, count and hint cleared. Per
    /// kind cooldowns start over; the per-camera event limit stays.
    pub fn reset(&mut self, reference_colorful: bool) {
        let last_any = self.state.last_any_event_ms;
        let color_capable = self.state.color_capable || reference_colorful;
        self.state = TrackerState {
            version: STATE_VERSION,
            last_any_event_ms: last_any,
            color_capable,
            ..TrackerState::default()
        };
        self.pending = None;
        self.clean = 0;
        self.glare_seen = 0;
        self.glare_clean = 0;
    }

    /// Take in one picture.
    pub fn observe(&mut self, sample: &Sample) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut changed = self.remember(sample);
        match self.pick(sample) {
            Some(candidate) => self.on_candidate(sample, candidate, &mut actions),
            None => self.on_no_candidate(sample.analysis, &mut actions),
        }
        changed |= actions.iter().any(|a| !matches!(a, Action::Recheck(_)));
        changed |= self.on_glare(sample, &mut actions);
        if changed {
            actions.push(Action::Persist);
        }
        actions
    }

    /// Note what kind of picture it was; whether anything kept changed.
    fn remember(&mut self, sample: &Sample) -> bool {
        let a = sample.analysis;
        let at = sample.at_ms;
        let state = &mut self.state;
        let mut changed = false;
        if a.dark_flat() {
            if state.dark_flat_since_ms.is_none() {
                state.dark_flat_since_ms = Some(at);
                state.dark_began_by_day = by_day(sample);
                changed = true;
            }
        } else if state.dark_flat_since_ms.take().is_some() {
            state.lights_go_off |= state.dark_began_by_day;
            changed = true;
        }
        if !a.scene.flat {
            // Kept with the next save; not a reason for one by itself.
            state.last_detailed = Some((at, a.features.mean_y));
        }
        if a.scene.mono {
            if state.mono_since_ms.is_none() {
                state.mono_since_ms = Some(at);
                changed = true;
            }
        } else if state.mono_since_ms.take().is_some() {
            changed = true;
        }
        if a.scene.colorful && a.matching.c0 >= COLOUR_MATCH && !state.color_capable {
            state.color_capable = true;
            changed = true;
        }
        changed
    }

    /// The one candidate this picture shows, by precedence: covered, then
    /// moved, then defocused, then stuck night mode.
    fn pick(&self, sample: &Sample) -> Option<Candidate> {
        let a = sample.analysis;
        // What only a comparison with the reference's view shows says nothing
        // about a camera that may be looking elsewhere.
        let comparable = |kind| {
            !sample.steerable
                || !matches!(
                    kind,
                    FindingKind::PartlyCovered | FindingKind::Moved | FindingKind::Defocused
                )
        };
        if let Some(candidate) = a.covered.candidate().filter(|c| comparable(c.kind)) {
            if !candidate.dark || self.sudden_dark(sample) {
                return Some(candidate.clone());
            }
        }
        if let Some(candidate) = a.moved.candidate().filter(|c| comparable(c.kind)) {
            return Some(candidate.clone());
        }
        if let Some(candidate) = a.focus.candidate().filter(|c| comparable(c.kind)) {
            return Some(candidate.clone());
        }
        if let Some(candidate) = a.night.candidate() {
            if self.daytime(sample) {
                return Some(candidate.clone());
            }
        }
        None
    }

    /// A flat dark picture that came at once in full daylight (the last
    /// picture with detail was bright and recent), or one that has lasted
    /// longer than any night. In the evening, or on a camera that has gone
    /// dark by day and come back, the lights were switched off.
    fn sudden_dark(&self, sample: &Sample) -> bool {
        let at = sample.at_ms;
        let recent_lit = self.state.last_detailed.is_some_and(|(when, mean)| {
            at.saturating_sub(when) <= sample.interval_ms.saturating_mul(2) && mean >= LIT_BEFORE
        });
        let lasting = self
            .state
            .dark_flat_since_ms
            .is_some_and(|since| at.saturating_sub(since) >= LONG_MS);
        let lights = !self.state.dark_began_by_day || self.state.lights_go_off;
        (recent_lit && !lights) || lasting
    }

    /// A grey bright picture is a stuck filter only in full daylight, or
    /// after longer than any night.
    fn daytime(&self, sample: &Sample) -> bool {
        let by_clock = by_day(sample);
        let lasting = self
            .state
            .mono_since_ms
            .is_some_and(|since| sample.at_ms.saturating_sub(since) >= LONG_MS);
        by_clock || lasting
    }

    fn on_candidate(&mut self, sample: &Sample, candidate: Candidate, actions: &mut Vec<Action>) {
        self.clean = 0;
        let kind = candidate.kind;
        if self.state.active.as_ref().is_some_and(|f| f.kind == kind) {
            // Already shown: never raised twice.
            return;
        }
        let count = match self.pending {
            Some((pending, n)) if pending == kind => n.saturating_add(1),
            _ => 1,
        };
        self.pending = Some((kind, count));
        if count < needed(kind, &sample.thresholds) {
            actions.push(Action::Recheck(RECHECK_MS));
            return;
        }
        let at = sample.at_ms;
        let event = self.may_raise(kind, at);
        if event {
            self.state.last_event_ms.insert(kind.slug().to_owned(), at);
            self.state.last_any_event_ms = Some(at);
        }
        let (title, detail) = describe(&candidate, sample.zones_or_masks);
        let finding = Finding {
            kind,
            title,
            detail,
            since_ms: at,
            event_id: None,
            shift: candidate.shift,
        };
        self.state.active = Some(finding.clone());
        actions.push(Action::Raise { finding, event });
    }

    fn on_no_candidate(&mut self, a: &Analysis, actions: &mut Vec<Action>) {
        if let Some((kind, _)) = self.pending {
            if vote_of(kind, a).is_clean() {
                self.pending = None;
            }
        }
        let Some(active) = self.state.active.as_ref().map(|f| f.kind) else {
            return;
        };
        match vote_of(active, a) {
            Vote::Clean => {
                self.clean = self.clean.saturating_add(1);
                if self.clean >= CLEAN_TO_CLEAR {
                    self.state.active = None;
                    self.pending = None;
                    self.clean = 0;
                    actions.push(Action::Clear(active));
                }
            }
            // Neither advances nor resets.
            Vote::Inconclusive | Vote::Candidate(_) => {}
        }
    }

    /// Whether an event may be raised for `kind` now.
    fn may_raise(&self, kind: FindingKind, at: i64) -> bool {
        let kind_free = self
            .state
            .last_event_ms
            .get(kind.slug())
            .is_none_or(|last| at.saturating_sub(*last) >= KIND_COOLDOWN_MS);
        let camera_free = self
            .state
            .last_any_event_ms
            .is_none_or(|last| at.saturating_sub(last) >= CAMERA_LIMIT_MS);
        kind_free && camera_free
    }

    /// Note the event raised for the active finding.
    pub fn set_event(&mut self, kind: FindingKind, event_id: i64) {
        if let Some(active) = self.state.active.as_mut().filter(|f| f.kind == kind) {
            active.event_id = Some(event_id);
        }
    }

    /// The spider web / IR glare hint; whether it changed.
    fn on_glare(&mut self, sample: &Sample, actions: &mut Vec<Action>) -> bool {
        let a = sample.analysis;
        match &a.glare {
            Vote::Candidate(_) => {
                self.glare_clean = 0;
                self.glare_seen = self.glare_seen.saturating_add(1);
                if self.glare_seen < GLARE_TO_SHOW {
                    return false;
                }
                let since = self
                    .state
                    .hint
                    .as_ref()
                    .map_or(sample.at_ms, |hint| hint.since_ms);
                let hint = Hint {
                    kind: HintKind::SpiderwebOrIrGlare,
                    text: hint_text(sample.motion_last_hour),
                    since_ms: since,
                    motion_last_hour: sample.motion_last_hour,
                };
                if self.state.hint.as_ref() == Some(&hint) {
                    return false;
                }
                self.state.hint = Some(hint.clone());
                actions.push(Action::Hint(Some(hint)));
                true
            }
            Vote::Clean => {
                self.glare_seen = 0;
                self.glare_clean = self.glare_clean.saturating_add(1);
                self.clear_hint(self.glare_clean >= GLARE_CLEAN_TO_CLEAR, actions)
            }
            Vote::Inconclusive => {
                // A lit daytime picture: no night glare.
                let day = a.scene.lit && !a.scene.mono;
                if day {
                    self.glare_seen = 0;
                }
                self.clear_hint(day, actions)
            }
        }
    }

    fn clear_hint(&mut self, clear: bool, actions: &mut Vec<Action>) -> bool {
        if clear && self.state.hint.take().is_some() {
            actions.push(Action::Hint(None));
            return true;
        }
        false
    }
}

/// Taken in the hours of full daylight.
fn by_day(sample: &Sample) -> bool {
    sample.local_hour.is_some_and(|h| DAY_HOURS.contains(&h))
}

/// The vote that speaks for `kind`.
fn vote_of(kind: FindingKind, a: &Analysis) -> &Vote {
    match kind {
        FindingKind::Covered | FindingKind::Blinded | FindingKind::PartlyCovered => &a.covered,
        FindingKind::Moved => &a.moved,
        FindingKind::Defocused => &a.focus,
        FindingKind::StuckNightMode => &a.night,
    }
}

/// The sentence added when zones or masks may be off.
pub const ZONES_WARNING: &str = "Zones and privacy masks may no longer line up.";
/// The sentence every finding ends with.
pub const COMPARE_HINT: &str = "Open Picture Health to compare it with the reference picture.";

/// A finding's title and plain-English detail.
pub fn describe(candidate: &Candidate, zones_or_masks: bool) -> (String, String) {
    let (title, what) = match candidate.kind {
        FindingKind::Covered if candidate.dark => (
            "Camera may be covered",
            "The picture has suddenly gone dark and flat — the lens may be covered, taped or \
             painted over."
                .to_owned(),
        ),
        FindingKind::Covered => (
            "Camera may be covered",
            "The picture has turned into one flat colour — the lens may be covered, taped, \
             sprayed or fogged."
                .to_owned(),
        ),
        FindingKind::Blinded => (
            "Camera may be blinded",
            "The picture is flat and bright — a flashlight, a laser or white paint may be \
             blinding the camera."
                .to_owned(),
        ),
        FindingKind::PartlyCovered => (
            "Part of the view is blocked",
            "A large part of the view that showed detail is now flat — something may be \
             covering part of the lens."
                .to_owned(),
        ),
        FindingKind::Moved => (
            "Camera may have been moved",
            match candidate.shift.and_then(direction) {
                Some(direction) => format!(
                    "The view no longer matches the reference picture — the camera may have \
                     been moved or re-aimed (the picture shifted {direction})."
                ),
                None => "The view no longer matches the reference picture — the camera may \
                         have been moved or re-aimed, or something now stands in front of it."
                    .to_owned(),
            },
        ),
        FindingKind::Defocused => (
            "Picture may be out of focus",
            "The picture has lost much of its detail — the camera may be out of focus, or its \
             lens dirty, fogged or wet."
                .to_owned(),
        ),
        FindingKind::StuckNightMode => (
            "Camera may be stuck in night mode",
            "The picture is black and white although it is bright — the camera's day/night \
             (IR cut) filter may be stuck in night mode."
                .to_owned(),
        ),
    };
    let mut detail = what;
    if zones_or_masks && candidate.kind.moves_the_view() {
        detail.push(' ');
        detail.push_str(ZONES_WARNING);
    }
    detail.push(' ');
    detail.push_str(COMPARE_HINT);
    (title.to_owned(), detail)
}

/// Which way the picture's content moved, in words.
fn direction(shift: [i32; 2]) -> Option<String> {
    let [dx, dy] = shift;
    let horizontal = match dx {
        d if d >= 2 => Some("right"),
        d if d <= -2 => Some("left"),
        _ => None,
    };
    let vertical = match dy {
        d if d >= 2 => Some("down"),
        d if d <= -2 => Some("up"),
        _ => None,
    };
    match (horizontal, vertical) {
        (Some(h), Some(v)) => Some(format!("{h} and {v}")),
        (Some(one), None) | (None, Some(one)) => Some(one.to_owned()),
        (None, None) => None,
    }
}

/// The spider web / IR glare hint's text.
pub fn hint_text(motion_last_hour: u32) -> String {
    let mut text = "Possible spider web or IR glare near the lens".to_owned();
    if motion_last_hour >= MANY_MOTIONS {
        text.push_str(", and it has had many motion alerts tonight");
    }
    text.push_str(
        ". Cleaning the lens and its cover, or angling the IR light away from nearby surfaces, \
         may help.",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::super::analyze::{Features, Match, Scene};
    use super::super::detect::Glare;
    use super::*;

    const MIN: i64 = 60 * 1000;
    const INTERVAL: i64 = 20 * MIN;

    fn analysis() -> Analysis {
        Analysis {
            features: Features {
                mean_y: 120.0,
                std_y: 40.0,
                ..Features::default()
            },
            scene: Scene {
                lit: true,
                ..Scene::default()
            },
            matching: Match::default(),
            covered: Vote::Clean,
            moved: Vote::Clean,
            focus: Vote::Clean,
            night: Vote::Clean,
            glare: Vote::Inconclusive,
        }
    }

    fn with(kind: FindingKind) -> Analysis {
        let mut a = analysis();
        let candidate = Vote::Candidate(Candidate::of(kind));
        match kind {
            FindingKind::Covered | FindingKind::Blinded | FindingKind::PartlyCovered => {
                a.covered = candidate
            }
            FindingKind::Moved => a.moved = candidate,
            FindingKind::Defocused => a.focus = candidate,
            FindingKind::StuckNightMode => a.night = candidate,
        }
        a
    }

    fn sample(at_ms: i64, analysis: &Analysis) -> Sample<'_> {
        Sample {
            at_ms,
            analysis,
            local_hour: Some(12),
            interval_ms: INTERVAL,
            motion_last_hour: 0,
            thresholds: Thresholds::default(),
            zones_or_masks: false,
            steerable: false,
        }
    }

    fn raised(actions: &[Action]) -> Vec<(FindingKind, bool)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Raise { finding, event } => Some((finding.kind, *event)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_anomalous_picture_raises_nothing_and_asks_for_a_recheck() {
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        let actions = t.observe(&sample(0, &moved));
        assert!(raised(&actions).is_empty());
        assert!(actions.contains(&Action::Recheck(RECHECK_MS)));
        assert!(t.state.active.is_none());
    }

    #[test]
    fn two_in_a_row_raise_once_and_a_third_does_not_repeat() {
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        t.observe(&sample(0, &moved));
        let actions = t.observe(&sample(2 * MIN, &moved));
        assert_eq!(raised(&actions), vec![(FindingKind::Moved, true)]);
        assert!(actions.contains(&Action::Persist));
        assert_eq!(t.state.active.as_ref().unwrap().kind, FindingKind::Moved);
        let actions = t.observe(&sample(4 * MIN, &moved));
        assert!(raised(&actions).is_empty(), "{actions:?}");
        assert!(!actions.contains(&Action::Persist));
    }

    #[test]
    fn a_return_within_the_cooldown_warns_without_an_event() {
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        let clean = analysis();
        t.observe(&sample(0, &moved));
        t.observe(&sample(2 * MIN, &moved));
        t.observe(&sample(30 * MIN, &clean));
        let actions = t.observe(&sample(50 * MIN, &clean));
        assert!(actions.contains(&Action::Clear(FindingKind::Moved)));
        assert!(t.state.active.is_none());
        t.observe(&sample(70 * MIN, &moved));
        let actions = t.observe(&sample(72 * MIN, &moved));
        assert_eq!(raised(&actions), vec![(FindingKind::Moved, false)]);
        assert!(t.state.active.is_some());
        // After the cooldown, an event again.
        t.observe(&sample(80 * MIN, &clean));
        t.observe(&sample(90 * MIN, &clean));
        let later = 2 * MIN + KIND_COOLDOWN_MS;
        t.observe(&sample(later, &moved));
        let actions = t.observe(&sample(later + 2 * MIN, &moved));
        assert_eq!(raised(&actions), vec![(FindingKind::Moved, true)]);
    }

    #[test]
    fn inconclusive_pictures_do_not_reset_the_count() {
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        let mut unsure = analysis();
        unsure.moved = Vote::Inconclusive;
        t.observe(&sample(0, &moved));
        t.observe(&sample(2 * MIN, &unsure));
        let actions = t.observe(&sample(4 * MIN, &moved));
        assert_eq!(raised(&actions), vec![(FindingKind::Moved, true)]);
        // A clean picture does reset it.
        let mut t = CameraTracker::default();
        t.observe(&sample(0, &moved));
        t.observe(&sample(2 * MIN, &analysis()));
        let actions = t.observe(&sample(4 * MIN, &moved));
        assert!(raised(&actions).is_empty());
    }

    #[test]
    fn two_clean_pictures_clear_but_inconclusive_ones_do_not() {
        let mut t = CameraTracker::default();
        let covered = with(FindingKind::Blinded);
        t.observe(&sample(0, &covered));
        t.observe(&sample(2 * MIN, &covered));
        let mut unsure = analysis();
        unsure.covered = Vote::Inconclusive;
        t.observe(&sample(20 * MIN, &analysis()));
        t.observe(&sample(40 * MIN, &unsure));
        assert!(t.state.active.is_some());
        let actions = t.observe(&sample(60 * MIN, &analysis()));
        assert!(actions.contains(&Action::Clear(FindingKind::Blinded)));
        assert!(actions.contains(&Action::Persist));
        assert!(t.state.active.is_none());
    }

    #[test]
    fn one_event_per_camera_in_thirty_minutes() {
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        let blinded = with(FindingKind::Blinded);
        t.observe(&sample(0, &moved));
        assert_eq!(
            raised(&t.observe(&sample(2 * MIN, &moved))),
            vec![(FindingKind::Moved, true)]
        );
        t.observe(&sample(10 * MIN, &blinded));
        assert_eq!(
            raised(&t.observe(&sample(12 * MIN, &blinded))),
            vec![(FindingKind::Blinded, false)],
            "within 30 minutes of the last event"
        );
        assert_eq!(t.state.active.as_ref().unwrap().kind, FindingKind::Blinded);
    }

    #[test]
    fn covered_comes_before_moved_and_moved_before_defocused() {
        let mut t = CameraTracker::default();
        let mut both = with(FindingKind::Moved);
        both.covered = Vote::Candidate(Candidate::of(FindingKind::PartlyCovered));
        both.focus = Vote::Candidate(Candidate::of(FindingKind::Defocused));
        t.observe(&sample(0, &both));
        let actions = t.observe(&sample(2 * MIN, &both));
        assert_eq!(raised(&actions), vec![(FindingKind::PartlyCovered, true)]);
        let mut t = CameraTracker::default();
        let mut two = with(FindingKind::Moved);
        two.focus = Vote::Candidate(Candidate::of(FindingKind::Defocused));
        t.observe(&sample(0, &two));
        assert_eq!(
            raised(&t.observe(&sample(2 * MIN, &two))),
            vec![(FindingKind::Moved, true)]
        );
        // A change of candidate starts the count again.
        let mut t = CameraTracker::default();
        t.observe(&sample(0, &with(FindingKind::Moved)));
        let actions = t.observe(&sample(2 * MIN, &with(FindingKind::Blinded)));
        assert!(raised(&actions).is_empty());
    }

    #[test]
    fn defocus_needs_three_and_low_sensitivity_one_more() {
        let mut t = CameraTracker::default();
        let blurred = with(FindingKind::Defocused);
        t.observe(&sample(0, &blurred));
        assert!(raised(&t.observe(&sample(2 * MIN, &blurred))).is_empty());
        assert_eq!(
            raised(&t.observe(&sample(4 * MIN, &blurred))),
            vec![(FindingKind::Defocused, true)]
        );
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        let mut low = sample(0, &moved);
        low.thresholds = Thresholds::for_sensitivity(nw_core::picture_health::Sensitivity::Low);
        for at in [0, 2, 4] {
            low.at_ms = at * MIN;
            let actions = t.observe(&low);
            assert_eq!(raised(&actions).is_empty(), at < 4, "{at}");
        }
    }

    fn dark() -> Analysis {
        let mut dark = analysis();
        dark.features.mean_y = 5.0;
        dark.features.std_y = 1.0;
        dark.scene = Scene {
            flat: true,
            dark: true,
            ..Scene::default()
        };
        dark.covered = Vote::Candidate(Candidate {
            dark: true,
            ..Candidate::of(FindingKind::Covered)
        });
        dark.moved = Vote::Inconclusive;
        dark.focus = Vote::Inconclusive;
        dark
    }

    /// A camera that sees no infrared: its picture is black once the lights
    /// are off, which is no covered lens.
    #[test]
    fn lights_switched_off_are_no_covered_camera() {
        let (lit, dark) = (analysis(), dark());
        let at = |ms: i64, hour: u8, analysis| Sample {
            local_hour: Some(hour),
            ..sample(ms, analysis)
        };
        // In the evening: never.
        let mut t = CameraTracker::default();
        t.observe(&at(0, 18, &lit));
        for n in 1..6 {
            assert!(raised(&t.observe(&at(n * INTERVAL, 19, &dark))).is_empty());
        }
        // By day it may be a covered lens, but only until it once came back.
        let mut t = CameraTracker::default();
        t.observe(&at(0, 11, &lit));
        t.observe(&at(INTERVAL, 11, &dark));
        let actions = t.observe(&at(INTERVAL + 2 * MIN, 11, &dark));
        assert_eq!(raised(&actions), vec![(FindingKind::Covered, true)]);
        for n in 2..5 {
            t.observe(&at(n * INTERVAL, 12, &lit));
        }
        assert!(t.state.lights_go_off && t.state.active.is_none());
        let later = KIND_COOLDOWN_MS * 4;
        t.observe(&at(later, 12, &lit));
        for n in 1..4 {
            assert!(raised(&t.observe(&at(later + n * INTERVAL, 12, &dark))).is_empty());
        }
    }

    #[test]
    fn a_steerable_camera_is_never_reported_moved() {
        for kind in [
            FindingKind::Moved,
            FindingKind::PartlyCovered,
            FindingKind::Defocused,
        ] {
            let mut t = CameraTracker::default();
            let seen = with(kind);
            for n in 0..6 {
                let mut s = sample(n * INTERVAL, &seen);
                s.steerable = true;
                assert!(raised(&t.observe(&s)).is_empty(), "{kind:?}");
            }
        }
        // A blinded one is.
        let mut t = CameraTracker::default();
        let seen = with(FindingKind::Blinded);
        let mut s = sample(0, &seen);
        s.steerable = true;
        t.observe(&s);
        assert_eq!(raised(&t.observe(&s)), vec![(FindingKind::Blinded, true)]);
    }

    #[test]
    fn a_dark_flat_picture_counts_only_when_sudden_or_lasting() {
        let dark = dark();
        // After a bright picture 20 minutes earlier: sudden.
        let mut t = CameraTracker::default();
        t.observe(&sample(0, &analysis()));
        t.observe(&sample(INTERVAL, &dark));
        let actions = t.observe(&sample(INTERVAL + 2 * MIN, &dark));
        assert_eq!(raised(&actions), vec![(FindingKind::Covered, true)]);
        // A dusk that darkened gradually: no candidate.
        let mut t = CameraTracker::default();
        let mut dusk = analysis();
        dusk.features.mean_y = 35.0;
        t.observe(&sample(0, &dusk));
        t.observe(&sample(INTERVAL, &dark));
        let actions = t.observe(&sample(2 * INTERVAL, &dark));
        assert!(raised(&actions).is_empty());
        // …unless it lasts longer than any night.
        t.observe(&sample(LONG_MS + INTERVAL, &dark));
        let actions = t.observe(&sample(LONG_MS + 2 * INTERVAL, &dark));
        assert_eq!(raised(&actions), vec![(FindingKind::Covered, true)]);
    }

    #[test]
    fn stuck_night_mode_needs_daylight_hours_or_a_long_time() {
        let mut grey = with(FindingKind::StuckNightMode);
        grey.scene.mono = true;
        let mut t = CameraTracker::default();
        for (i, hour) in [21u8, 22, 23, 0].into_iter().enumerate() {
            let mut s = sample(i as i64 * 2 * MIN, &grey);
            s.local_hour = Some(hour);
            assert!(raised(&t.observe(&s)).is_empty());
        }
        let mut t = CameraTracker::default();
        for (i, expect) in [false, false, true].into_iter().enumerate() {
            let actions = t.observe(&sample(i as i64 * 2 * MIN, &grey));
            assert_eq!(!raised(&actions).is_empty(), expect);
        }
        // Grey for longer than any night, whatever the hour.
        let mut t = CameraTracker::default();
        let mut s = sample(0, &grey);
        s.local_hour = Some(2);
        t.observe(&s);
        let mut fired = false;
        for i in 0..3 {
            let mut s = sample(LONG_MS + i * 2 * MIN, &grey);
            s.local_hour = None;
            fired |= !raised(&t.observe(&s)).is_empty();
        }
        assert!(fired);
    }

    #[test]
    fn glare_shows_a_hint_without_an_event_and_clears() {
        let mut t = CameraTracker::default();
        let mut night = analysis();
        night.scene = Scene {
            mono: true,
            ..Scene::default()
        };
        night.glare = Vote::Candidate(Glare {
            largest: 0.03,
            strands: 0,
        });
        let mut s = sample(0, &night);
        s.motion_last_hour = 45;
        assert!(t.observe(&s).iter().all(|a| !matches!(a, Action::Hint(_))));
        s.at_ms = INTERVAL;
        let actions = t.observe(&s);
        assert!(raised(&actions).is_empty());
        let hint = t.state.hint.clone().unwrap();
        assert!(hint.text.contains("spider web"));
        assert!(hint.text.contains("many motion alerts"));
        assert_eq!(hint.motion_last_hour, 45);
        assert!(actions.contains(&Action::Hint(Some(hint))));
        // A lit day clears it at once.
        let actions = t.observe(&sample(2 * INTERVAL, &analysis()));
        assert!(actions.contains(&Action::Hint(None)));
        assert!(t.state.hint.is_none());
        assert!(!hint_text(0).contains("motion"));
    }

    #[test]
    fn this_view_is_correct_clears_everything() {
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        t.observe(&sample(0, &moved));
        t.observe(&sample(2 * MIN, &moved));
        t.set_event(FindingKind::Moved, 42);
        assert_eq!(t.state.active.as_ref().unwrap().event_id, Some(42));
        t.reset(true);
        assert!(t.state.active.is_none() && t.state.hint.is_none());
        assert!(t.state.color_capable);
        assert!(t.state.last_event_ms.is_empty());
        assert_eq!(t.state.last_any_event_ms, Some(2 * MIN));
        // The count starts over.
        assert!(raised(&t.observe(&sample(3 * MIN, &moved))).is_empty());
    }

    #[test]
    fn state_round_trips_and_texts_read_well() {
        let mut t = CameraTracker::default();
        let moved = with(FindingKind::Moved);
        let mut s = sample(0, &moved);
        s.zones_or_masks = true;
        t.observe(&s);
        s.at_ms = 2 * MIN;
        t.observe(&s);
        let json = serde_json::to_string(&t.state).unwrap();
        let back: TrackerState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, t.state);
        let restored = CameraTracker::with_state(back);
        assert_eq!(restored.state.version, STATE_VERSION);
        let detail = &t.state.active.unwrap().detail;
        assert!(detail.contains(ZONES_WARNING) && detail.ends_with(COMPARE_HINT));
        let night = Candidate::of(FindingKind::StuckNightMode);
        assert!(!describe(&night, true).1.contains(ZONES_WARNING));
        let shifted = Candidate {
            shift: Some([-5, 0]),
            ..Candidate::of(FindingKind::Moved)
        };
        assert!(describe(&shifted, false).1.contains("shifted left"));
        assert_eq!(direction([3, -4]).as_deref(), Some("right and up"));
        assert_eq!(direction([1, 0]), None);
    }
}
