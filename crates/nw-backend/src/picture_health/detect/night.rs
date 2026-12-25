//! Stuck night mode: a camera seen in colour shows a grey picture as bright
//! as day (its IR cut filter stuck). A camera never seen in colour is
//! monochrome and never judged; a dark grey picture is just night.

use nw_core::picture_health::FindingKind;

use super::{Candidate, Inputs, Vote};

/// Daytime brightness: at least this…
const DAY_MEAN: f32 = 90.0;
/// …and this share of the reference's…
const DAY_SHARE: f32 = 0.7;
/// …with this much contrast.
const DAY_STD: f32 = 15.0;

pub fn vote(i: &Inputs) -> Vote {
    if !i.color_capable {
        return Vote::Inconclusive;
    }
    if !i.cur_scene.mono {
        return Vote::Clean;
    }
    let current = &i.current.features;
    let reference = &i.reference.features;
    let daylight =
        current.mean_y >= DAY_MEAN.max(DAY_SHARE * reference.mean_y) && current.std_y >= DAY_STD;
    if daylight && i.scene_matches() {
        Vote::Candidate(Candidate::of(FindingKind::StuckNightMode))
    } else {
        Vote::Inconclusive
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::analyze::test_frames::*;
    use super::super::super::analyze::{analyze, Thresholds};
    use super::super::testing::{against, prepared};
    use super::*;

    #[test]
    fn a_bright_grey_picture_of_a_colour_camera_is_a_candidate() {
        let a = against(&scene(1), &to_gray(&scene(1)));
        assert_eq!(
            a.night.candidate().map(|c| c.kind),
            Some(FindingKind::StuckNightMode),
            "{:?}",
            a.features
        );
    }

    #[test]
    fn a_monochrome_camera_is_never_a_candidate() {
        let gray = to_gray(&scene(1));
        let a = analyze(
            &prepared(&gray),
            false,
            &prepared(&noise(&gray, 2, 4)),
            &Thresholds::default(),
        );
        assert_eq!(a.night, Vote::Inconclusive);
    }

    #[test]
    fn a_dark_grey_night_is_not_a_candidate() {
        let a = against(&scene(1), &to_gray(&gain_offset(&scene(1), 0.35, 0.0)));
        assert_eq!(a.night, Vote::Inconclusive, "{:?}", a.features);
    }

    #[test]
    fn a_colour_picture_is_clean() {
        let a = against(&scene(1), &scene(1));
        assert_eq!(a.night, Vote::Clean);
    }
}
