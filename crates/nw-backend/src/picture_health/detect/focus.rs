//! Out of focus or a dirty lens: the picture lost most of its fine detail
//! (measured so that gain and offset do not change it), or most of its contrast
//! at the same brightness (haze, dirt), while still showing the same view.

use nw_core::picture_health::FindingKind;

use super::{Candidate, Inputs, Vote};

/// Fine detail below this share of the reference's (times `k`) is lost.
const SHARPNESS_LEFT: f32 = 0.5;
/// Contrast below this share of the reference's (times `k`) is lost…
const CONTRAST_LEFT: f32 = 0.45;
/// …when brightness changed by less than this share.
const SAME_BRIGHTNESS: f32 = 0.25;
/// The reference must have detail to lose.
const REFERENCE_SHARPNESS: f32 = 0.25;
const REFERENCE_EDGES: f32 = 0.02;

pub fn vote(i: &Inputs) -> Vote {
    let current = &i.current.features;
    let reference = &i.reference.features;
    // A dark picture's noise looks sharp, IR shifts some lenses' focus, and
    // a moved camera is reported as moved.
    if !i.cur_scene.lit
        || i.cur_scene.flat
        || i.ir_mode()
        || reference.nge < REFERENCE_SHARPNESS
        || reference.fine <= 0.0
        || reference.edge_frac < REFERENCE_EDGES
        || !i.scene_matches()
    {
        return Vote::Inconclusive;
    }
    let k = i.t.k;
    let sharpness_lost = current.fine < SHARPNESS_LEFT * k * reference.fine;
    let contrast_lost = current.std_y < CONTRAST_LEFT * k * reference.std_y
        && (current.mean_y - reference.mean_y).abs() < SAME_BRIGHTNESS * reference.mean_y.max(1.0);
    if sharpness_lost || contrast_lost {
        Vote::Candidate(Candidate::of(FindingKind::Defocused))
    } else {
        Vote::Clean
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::analyze::test_frames::*;
    use super::super::testing::against;
    use super::*;

    #[test]
    fn a_blurred_picture_is_defocused() {
        let a = against(&scene(1), &box_blur(&scene(1), 3));
        assert_eq!(
            a.focus.candidate().map(|c| c.kind),
            Some(FindingKind::Defocused),
            "{:?} {:?}",
            a.features,
            a.matching
        );
        // Not reported as moved.
        assert!(!a.moved.is_candidate(), "{:?}", a.matching);
    }

    #[test]
    fn a_compressed_copy_is_clean() {
        // The reference is kept as a JPEG; its artefacts are no lost detail.
        let a = against(&jpeg(&scene(1)), &scene(1));
        assert_eq!(a.focus, Vote::Clean, "{:?}", a.features);
        let a = against(&scene(1), &jpeg(&scene(1)));
        assert_eq!(a.focus, Vote::Clean, "{:?}", a.features);
    }

    #[test]
    fn a_dark_night_is_not_defocused() {
        let a = against(&scene(1), &gain_offset(&box_blur(&scene(1), 3), 0.15, 0.0));
        assert_eq!(a.focus, Vote::Inconclusive);
        let a = against(&scene(1), &gain_offset(&scene(1), 0.15, 0.0));
        assert_eq!(a.focus, Vote::Inconclusive);
    }

    #[test]
    fn haze_that_takes_the_contrast_is_a_candidate() {
        // The same brightness, a third of the contrast.
        let hazy = gain_offset(&scene(1), 0.3, 105.0);
        let a = against(&scene(1), &hazy);
        assert!(a.focus.is_candidate(), "{:?}", a.features);
    }

    #[test]
    fn a_sharp_picture_and_an_exposure_change_are_clean() {
        let a = against(&scene(1), &noise(&scene(1), 3, 5));
        assert_eq!(a.focus, Vote::Clean);
        let a = against(&scene(1), &gain_offset(&scene(1), 0.7, 0.0));
        assert_eq!(a.focus, Vote::Clean, "{:?}", a.features);
    }

    #[test]
    fn an_ir_picture_is_not_judged() {
        let a = against(&scene(1), &to_gray(&box_blur(&scene(1), 3)));
        assert_eq!(a.focus, Vote::Inconclusive);
    }
}
