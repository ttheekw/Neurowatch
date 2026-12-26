//! The detectors, one per file, each a pure function of the reference
//! picture and the current one ([`Inputs`]) giving a [`Vote`]:
//!
//! - [`covered`]: covered, blinded or sprayed, or a large part blocked;
//! - [`moved`]: the view moved or was replaced;
//! - [`focus`]: out of focus or a dirty lens;
//! - [`night`]: a colour camera stuck in its grey night mode by day;
//! - [`glare`]: a spider web or IR glare near the lens (a hint only).
//!
//! A vote is never a finding: [`super::tracker`] confirms it over several
//! pictures first.

pub mod covered;
pub mod focus;
pub mod glare;
pub mod moved;
pub mod night;

use nw_core::picture_health::FindingKind;

use super::analyze::{Match, Prepared, Scene, Thresholds};

/// What a detector made of one picture.
#[derive(Debug, Clone, PartialEq)]
pub enum Vote<T = Candidate> {
    /// It saw its problem.
    Candidate(T),
    /// It saw no problem.
    Clean,
    /// It cannot tell from this picture (too dark, too little detail).
    Inconclusive,
}

impl<T> Vote<T> {
    pub fn is_candidate(&self) -> bool {
        matches!(self, Self::Candidate(_))
    }

    pub fn is_clean(&self) -> bool {
        matches!(self, Self::Clean)
    }

    pub fn candidate(&self) -> Option<&T> {
        match self {
            Self::Candidate(candidate) => Some(candidate),
            _ => None,
        }
    }
}

/// A problem one picture shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub kind: FindingKind,
    /// For a moved view, the shift found, `[x, y]` in coarse pixels;
    /// `None` when the scene was replaced.
    pub shift: Option<[i32; 2]>,
    /// A flat dark picture: covered, or a night without light
    /// ([`super::tracker`] decides by how it came).
    pub dark: bool,
}

impl Candidate {
    pub fn of(kind: FindingKind) -> Self {
        Self {
            kind,
            shift: None,
            dark: false,
        }
    }
}

/// Glare evidence on one night picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Glare {
    /// The largest bright blob, as a share of the picture.
    pub largest: f32,
    /// Thin bright strands.
    pub strands: usize,
}

/// What every detector looks at.
pub struct Inputs<'a> {
    pub reference: &'a Prepared,
    pub current: &'a Prepared,
    pub ref_scene: Scene,
    pub cur_scene: Scene,
    pub matching: &'a Match,
    /// The camera has been seen in colour.
    pub color_capable: bool,
    pub t: &'a Thresholds,
}

impl Inputs<'_> {
    /// An IR picture of a colour camera.
    pub fn ir_mode(&self) -> bool {
        self.cur_scene.mono && self.color_capable
    }

    /// The view still shows the reference's scene.
    pub fn scene_matches(&self) -> bool {
        self.matching.m0.is_some_and(|m0| m0 >= 0.35)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::super::analyze::{analyze, Analysis, Prepared, Thresholds};
    use image::RgbImage;

    pub fn prepared(image: &RgbImage) -> Prepared {
        Prepared::from_rgb(image, &[]).unwrap()
    }

    /// `current` analysed against `reference` (a colour camera).
    pub fn against(reference: &RgbImage, current: &RgbImage) -> Analysis {
        analyze(
            &prepared(reference),
            true,
            &prepared(current),
            &Thresholds::default(),
        )
    }
}
