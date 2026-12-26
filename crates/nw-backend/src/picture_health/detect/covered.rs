//! Covered, blinded or sprayed: a picture with no detail left (flat dark,
//! flat bright or one flat colour), or a large part of the view that had
//! detail in the reference and is now flat.

use nw_core::picture_health::FindingKind;

use super::{Candidate, Inputs, Vote};

/// A flat picture at least this bright is blinded (a flashlight, a laser,
/// white paint): no night looks like that.
const BRIGHT: f32 = 200.0;
/// A flat picture at most this bright is dark.
const DARK: f32 = 30.0;
/// A reference this detailed makes a flat colour a covered lens.
const REFERENCE_DETAIL: f32 = 12.0;
/// A block of the reference with this much detail counts…
const BLOCK_TEXTURE: f32 = 8.0;
/// …and is blocked when it has less than this now.
const BLOCK_FLAT: f32 = 2.5;
/// Share of the textured blocks that must be blocked (divided by `k`).
const BLOCKED_SHARE: f32 = 0.6;
/// Fewest textured blocks in the reference to judge a partial cover.
const MIN_TEXTURED: usize = 8;
/// The part still visible must be at least this bright to be judged.
const LIT_REMAINDER: f32 = 45.0;

pub fn vote(i: &Inputs) -> Vote {
    let current = &i.current.features;
    if i.cur_scene.flat {
        if current.mean_y >= BRIGHT {
            return Vote::Candidate(Candidate::of(FindingKind::Blinded));
        }
        if current.mean_y <= DARK {
            return Vote::Candidate(Candidate {
                dark: true,
                ..Candidate::of(FindingKind::Covered)
            });
        }
        if i.reference.features.std_y >= REFERENCE_DETAIL {
            return Vote::Candidate(Candidate::of(FindingKind::Covered));
        }
        return Vote::Inconclusive;
    }
    let reference = &i.reference.features;
    let (mut textured, mut blocked) = (0usize, 0usize);
    let (mut remainder_sum, mut remainder_n) = (0f32, 0u32);
    let blocks = reference
        .block_std
        .iter()
        .zip(&current.block_std)
        .zip(&current.block_mean);
    for ((before, now), mean) in blocks {
        let (Some(before), Some(now)) = (before, now) else {
            continue;
        };
        let flat_now = *now < BLOCK_FLAT;
        if *before >= BLOCK_TEXTURE {
            textured += 1;
            if flat_now {
                blocked += 1;
            }
        }
        if !flat_now {
            remainder_sum += mean.unwrap_or(0.0);
            remainder_n += 1;
        }
    }
    let partly = textured >= MIN_TEXTURED
        && blocked as f32 >= BLOCKED_SHARE / i.t.k.max(0.1) * textured as f32;
    if !partly {
        return Vote::Clean;
    }
    let remainder_lit = remainder_n > 0 && remainder_sum / remainder_n as f32 >= LIT_REMAINDER;
    if remainder_lit {
        Vote::Candidate(Candidate::of(FindingKind::PartlyCovered))
    } else {
        // A large dark area at night is no evidence.
        Vote::Inconclusive
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::analyze::test_frames::*;
    use super::super::testing::against;
    use super::*;

    fn kind(vote: &Vote) -> Option<FindingKind> {
        vote.candidate().map(|c| c.kind)
    }

    #[test]
    fn a_flat_dark_picture_is_a_dark_cover_candidate() {
        let a = against(&scene(1), &fill([4, 4, 4]));
        let candidate = a.covered.candidate().unwrap();
        assert_eq!(candidate.kind, FindingKind::Covered);
        assert!(candidate.dark && a.dark_flat());
    }

    #[test]
    fn a_flat_bright_picture_is_blinded() {
        let a = against(&scene(1), &noise(&fill([250, 250, 250]), 1, 3));
        assert_eq!(kind(&a.covered), Some(FindingKind::Blinded));
        assert!(!a.covered.candidate().unwrap().dark);
    }

    #[test]
    fn a_flat_grey_picture_is_covered() {
        let a = against(&scene(1), &fill([128, 120, 110]));
        assert_eq!(kind(&a.covered), Some(FindingKind::Covered));
        assert!(!a.covered.candidate().unwrap().dark);
        // A reference with no detail itself proves nothing.
        let a = against(&fill([128, 128, 128]), &fill([120, 120, 120]));
        assert_eq!(a.covered, Vote::Inconclusive);
    }

    #[test]
    fn seventy_percent_painted_over_is_partly_covered() {
        let a = against(&scene(1), &patch(&scene(1), 0.7, [90, 90, 90]));
        assert_eq!(kind(&a.covered), Some(FindingKind::PartlyCovered));
        // Black tape by day: the rest of the view is lit.
        let a = against(&scene(1), &patch(&scene(1), 0.7, [0, 0, 0]));
        assert_eq!(kind(&a.covered), Some(FindingKind::PartlyCovered));
        // A smaller patch is not.
        let a = against(&scene(1), &patch(&scene(1), 0.3, [90, 90, 90]));
        assert_eq!(a.covered, Vote::Clean);
    }

    #[test]
    fn a_dark_night_is_never_partly_covered() {
        let night = gain_offset(&scene(1), 0.12, 0.0);
        let a = against(&scene(1), &patch(&night, 0.7, [2, 2, 2]));
        assert!(!a.covered.candidate().is_some_and(|c| !c.dark));
        assert_ne!(kind(&a.covered), Some(FindingKind::PartlyCovered));
    }

    #[test]
    fn the_same_view_is_clean() {
        let a = against(&scene(1), &noise(&scene(1), 3, 8));
        assert_eq!(a.covered, Vote::Clean);
    }
}
