//! Moved or re-aimed: the view's structure (luma gradients on a blurred
//! 80 × 45 level, normalised, so exposure, gain and gamma cancel out) no
//! longer lines up with the reference's, either at another shift or at all.

use nw_core::picture_health::FindingKind;

use super::{Candidate, Inputs, Vote};

/// Too dark or too flat to judge.
const MIN_MEAN: f32 = 25.0;
const MIN_STD: f32 = 6.0;
/// Fewest textured blocks of the reference to judge.
const MIN_TEXTURED: usize = 6;
/// A shifted match must reach this…
const SHIFTED: f32 = 0.45;
/// …and beat no shift by this much (divided by `k`).
const SHIFT_GAIN: f32 = 0.20;
/// Below these (times `k`) the scene was replaced: the blocks' median match
/// and the best match at any shift.
const REPLACED_M0: f32 = 0.20;
const REPLACED_BEST: f32 = 0.30;
/// The same for an IR picture of a colour reference, whose textures differ.
const REPLACED_M0_IR: f32 = 0.12;
const REPLACED_BEST_IR: f32 = 0.22;

pub fn vote(i: &Inputs) -> Vote {
    let current = &i.current.features;
    let m = i.matching;
    if current.mean_y < MIN_MEAN
        || current.std_y < MIN_STD
        || i.cur_scene.flat
        || m.textured_blocks < MIN_TEXTURED
    {
        return Vote::Inconclusive;
    }
    let Some(m0) = m.m0 else {
        return Vote::Inconclusive;
    };
    let k = i.t.k.max(0.1);
    if m.best >= SHIFTED && m.best >= m.c0 + SHIFT_GAIN / k {
        return Vote::Candidate(Candidate {
            shift: Some(m.shift),
            ..Candidate::of(FindingKind::Moved)
        });
    }
    let (max_m0, max_best) = if i.ir_mode() && !i.ref_scene.mono {
        (REPLACED_M0_IR * k, REPLACED_BEST_IR * k)
    } else {
        (REPLACED_M0 * k, REPLACED_BEST * k)
    };
    if m0 < max_m0 && m.best_any < max_best {
        return Vote::Candidate(Candidate::of(FindingKind::Moved));
    }
    Vote::Clean
}

#[cfg(test)]
mod tests {
    use super::super::super::analyze::test_frames::*;
    use super::super::testing::against;
    use super::*;

    #[test]
    fn a_view_shifted_ten_pixels_moved() {
        // 20 pixels at 320 × 180: 10 of the analysis picture.
        let a = against(&scene(1), &shift(&scene(1), 20, 0));
        let candidate = a.moved.candidate().unwrap();
        assert_eq!(candidate.kind, FindingKind::Moved);
        assert_eq!(candidate.shift, Some([5, 0]), "{:?}", a.matching);
        // −12, 8 at 320 × 180 is −3, 2 on the 80 × 45 coarse level.
        let a = against(&scene(1), &shift(&scene(1), -12, 8));
        assert_eq!(
            a.moved.candidate().unwrap().shift,
            Some([-3, 2]),
            "{:?}",
            a.matching
        );
    }

    #[test]
    fn a_replaced_scene_moved() {
        let a = against(&scene(1), &scene(77));
        let candidate = a.moved.candidate().unwrap();
        assert_eq!(candidate.kind, FindingKind::Moved, "{:?}", a.matching);
    }

    #[test]
    fn exposure_and_gamma_changes_are_not_moves() {
        for current in [
            gain_offset(&scene(1), 0.4, 20.0),
            gain_offset(&scene(1), 1.3, -10.0),
            gamma(&scene(1), 0.6),
            gamma(&scene(1), 1.6),
        ] {
            let a = against(&scene(1), &current);
            assert_eq!(a.moved, Vote::Clean, "{:?}", a.matching);
        }
    }

    #[test]
    fn a_passing_vehicle_is_not_a_move() {
        // A quarter of the picture.
        let current = rect(&scene(1), 100, 60, 160, 90, [200, 30, 30]);
        let a = against(&scene(1), &current);
        assert_eq!(a.moved, Vote::Clean, "{:?}", a.matching);
    }

    #[test]
    fn an_ir_picture_of_a_colour_reference_is_not_a_move() {
        let a = against(&scene(1), &to_gray(&gain_offset(&scene(1), 0.6, 10.0)));
        assert_eq!(a.moved, Vote::Clean, "{:?}", a.matching);
    }

    #[test]
    fn a_dark_picture_is_inconclusive() {
        let a = against(&scene(1), &gain_offset(&scene(77), 0.1, 0.0));
        assert_eq!(a.moved, Vote::Inconclusive);
    }
}
