//! A spider web or IR glare near the lens: on a night or IR picture, bright
//! blobs or thin bright strands that the reference does not have. A hint
//! only, never an alert ([`super::super::tracker`]).

use super::super::analyze::{HEIGHT, WIDTH};
use super::{Glare, Inputs, Vote};

/// A night picture: grey (IR), or darker than this.
const NIGHT_MEAN: f32 = 70.0;
/// A glaring pixel.
const GLARE: u8 = 230;
/// Glaring pixels must be at least this share of the visible picture…
const MIN_SHARE: f32 = 0.01;
/// …and at most this (more is a blinded camera).
const MAX_SHARE: f32 = 0.40;
/// Smaller bright spots are ignored.
const MIN_COMPONENT: usize = 8;
/// A blob at least this share of the picture…
const LARGE_BLOB: f32 = 0.015;
/// …where the reference is darker than this (a lamp bright by day too is
/// no glare).
const REFERENCE_BRIGHT: f32 = 180.0;
/// A strand: at least this long…
const STRAND_LENGTH: usize = 15;
/// …and this many times longer than wide, or filling at most this share of
/// its box (a diagonal).
const STRAND_ASPECT: f32 = 4.0;
const STRAND_FILL: f32 = 0.35;
/// Strands needed.
const MIN_STRANDS: usize = 3;

/// A connected bright area.
struct Component {
    size: usize,
    min_x: usize,
    max_x: usize,
    min_y: usize,
    max_y: usize,
    /// Sum of the reference's luma over its pixels.
    reference_sum: f32,
}

impl Component {
    fn is_strand(&self) -> bool {
        let w = self.max_x - self.min_x + 1;
        let h = self.max_y - self.min_y + 1;
        let long = w.max(h);
        let short = w.min(h).max(1);
        let fill = self.size as f32 / (w * h).max(1) as f32;
        long >= STRAND_LENGTH
            && (long as f32 / short as f32 >= STRAND_ASPECT || fill <= STRAND_FILL)
    }
}

pub fn vote(i: &Inputs) -> Vote<Glare> {
    let current = &i.current.frame;
    let night = i.cur_scene.mono || i.current.features.mean_y < NIGHT_MEAN;
    if !night {
        return Vote::Inconclusive;
    }
    let bright: Vec<bool> = current
        .luma
        .iter()
        .zip(&current.valid)
        .map(|(y, valid)| *valid && *y >= GLARE)
        .collect();
    let visible = current.valid.iter().filter(|v| **v).count().max(1);
    let share = bright.iter().filter(|b| **b).count() as f32 / visible as f32;
    if share < MIN_SHARE {
        return Vote::Clean;
    }
    if share > MAX_SHARE {
        return Vote::Inconclusive;
    }
    let components = components(&bright, &i.reference.frame.luma);
    let total = (WIDTH * HEIGHT) as f32;
    let largest = components
        .iter()
        .filter(|c| c.reference_sum / (c.size.max(1) as f32) < REFERENCE_BRIGHT)
        .map(|c| c.size)
        .max()
        .unwrap_or(0) as f32
        / total;
    let strands = components.iter().filter(|c| c.is_strand()).count();
    if largest >= LARGE_BLOB || strands >= MIN_STRANDS {
        Vote::Candidate(Glare { largest, strands })
    } else {
        Vote::Clean
    }
}

/// The 4-connected components of `bright` of at least [`MIN_COMPONENT`]
/// pixels, found with an explicit stack (no recursion; the stack never
/// holds more than the picture's pixels).
fn components(bright: &[bool], reference: &[u8]) -> Vec<Component> {
    let mut seen = vec![false; bright.len()];
    let mut found = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for start in 0..bright.len() {
        if !bright.get(start).copied().unwrap_or(false) || seen.get(start).copied().unwrap_or(true)
        {
            continue;
        }
        if let Some(s) = seen.get_mut(start) {
            *s = true;
        }
        stack.clear();
        stack.push(start);
        let mut component = Component {
            size: 0,
            min_x: WIDTH,
            max_x: 0,
            min_y: HEIGHT,
            max_y: 0,
            reference_sum: 0.0,
        };
        while let Some(at) = stack.pop() {
            let (x, y) = (at % WIDTH, at / WIDTH);
            component.size += 1;
            component.min_x = component.min_x.min(x);
            component.max_x = component.max_x.max(x);
            component.min_y = component.min_y.min(y);
            component.max_y = component.max_y.max(y);
            component.reference_sum += f32::from(reference.get(at).copied().unwrap_or(0));
            let neighbours = [
                at.checked_sub(1).filter(|_| x > 0),
                (x + 1 < WIDTH).then_some(at + 1),
                at.checked_sub(WIDTH),
                (y + 1 < HEIGHT).then_some(at + WIDTH),
            ];
            for next in neighbours.into_iter().flatten() {
                let unseen = bright.get(next).copied().unwrap_or(false)
                    && !seen.get(next).copied().unwrap_or(true);
                if unseen && stack.len() < bright.len() {
                    if let Some(s) = seen.get_mut(next) {
                        *s = true;
                    }
                    stack.push(next);
                }
            }
        }
        if component.size >= MIN_COMPONENT {
            found.push(component);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::super::analyze::test_frames::*;
    use super::super::testing::against;
    use super::*;

    fn night() -> image::RgbImage {
        to_gray(&gain_offset(&scene(1), 0.2, 0.0))
    }

    #[test]
    fn a_large_bright_blob_at_night_is_glare() {
        let current = glare_blobs(&night(), &[(160, 120)], 20);
        let a = against(&scene(1), &current);
        let glare = a.glare.candidate().unwrap();
        assert!(glare.largest >= LARGE_BLOB, "{glare:?}");
    }

    #[test]
    fn three_strands_at_night_are_glare() {
        let a = against(&scene(1), &strands(&night(), 3));
        let glare = a.glare.candidate().unwrap();
        assert!(glare.strands >= MIN_STRANDS, "{glare:?}");
    }

    #[test]
    fn small_lamps_are_not_glare() {
        let lamps = [
            (40, 40),
            (120, 30),
            (200, 50),
            (280, 40),
            (60, 150),
            (250, 150),
        ];
        let a = against(&scene(1), &glare_blobs(&night(), &lamps, 5));
        assert!(!a.glare.is_candidate(), "{:?}", a.glare);
    }

    #[test]
    fn daytime_is_not_judged() {
        let a = against(&scene(1), &glare_blobs(&scene(1), &[(160, 120)], 20));
        assert_eq!(a.glare, Vote::Inconclusive);
    }

    #[test]
    fn a_plain_night_is_clean() {
        let a = against(&scene(1), &night());
        assert_eq!(a.glare, Vote::Clean);
    }
}
