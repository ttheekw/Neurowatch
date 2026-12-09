//! Privacy masks: areas of a camera's picture that are blacked out before
//! anything else sees them (a neighbour's window, a public footpath).
//!
//! A mask is a rectangle or a polygon in coordinates normalised to 0..1 of
//! the picture's width and height, so one mask fits every stream of the
//! camera, whatever its resolution. [`MaskRaster`] turns a camera's masks
//! into the pixel spans to black out for one picture size.

use serde::{Deserialize, Serialize};

/// Most masks one camera may have.
pub const MAX_PRIVACY_MASKS: usize = 32;
/// Most corners one polygon mask may have.
pub const MAX_MASK_POINTS: usize = 64;
/// Longest mask name, in characters.
pub const MAX_MASK_NAME: usize = 64;

/// How a mask's points are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskShape {
    /// Two opposite corners of an axis-aligned rectangle.
    Rect,
    /// Three or more corners, in order.
    Polygon,
}

/// One blacked-out area of the picture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrivacyMask {
    /// What the area is, for the people editing it. Optional.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub shape: MaskShape,
    /// `[x, y]`, each 0..1 of the picture's width and height.
    pub points: Vec<[f32; 2]>,
}

impl PrivacyMask {
    pub fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self {
            name: String::new(),
            shape: MaskShape::Rect,
            points: vec![[x0, y0], [x1, y1]],
        }
    }

    pub fn polygon(points: Vec<[f32; 2]>) -> Self {
        Self {
            name: String::new(),
            shape: MaskShape::Polygon,
            points,
        }
    }

    /// Why this mask cannot be saved, if it cannot.
    pub fn problem(&self) -> Option<String> {
        if self.name.chars().count() > MAX_MASK_NAME {
            return Some(format!(
                "a mask name is longer than {MAX_MASK_NAME} characters"
            ));
        }
        if !self
            .points
            .iter()
            .flatten()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
        {
            return Some("every mask point must be inside the picture (0 to 1)".into());
        }
        match self.shape {
            MaskShape::Rect => {
                let [[x0, y0], [x1, y1]] = self.points.as_slice() else {
                    return Some("a rectangle mask has exactly two corners".into());
                };
                if x0 == x1 || y0 == y1 {
                    return Some("a rectangle mask must have a width and a height".into());
                }
            }
            MaskShape::Polygon => {
                if self.points.len() < 3 {
                    return Some("a polygon mask needs at least three points".into());
                }
                if self.points.len() > MAX_MASK_POINTS {
                    return Some(format!(
                        "a polygon mask has at most {MAX_MASK_POINTS} points"
                    ));
                }
                if !encloses_area(&self.points) {
                    return Some("a polygon mask must cover an area".into());
                }
            }
        }
        None
    }
}

/// Whether a polygon's corners are not all on one line. Not its signed
/// (shoelace) area: the two halves of a symmetric bow tie cancel out to
/// zero, though the mask covers both.
fn encloses_area(points: &[[f32; 2]]) -> bool {
    let Some(&[x0, y0]) = points.first() else {
        return false;
    };
    let Some(&[x1, y1]) = points.iter().find(|&&point| point != [x0, y0]) else {
        return false;
    };
    let (dx, dy) = (f64::from(x1 - x0), f64::from(y1 - y0));
    points
        .iter()
        .any(|&[x, y]| dx * f64::from(y - y0) - dy * f64::from(x - x0) != 0.0)
}

/// Whether a camera's masks may be saved: at most [`MAX_PRIVACY_MASKS`], each
/// one valid ([`PrivacyMask::problem`]).
pub fn validate_privacy_masks(masks: &[PrivacyMask]) -> Result<(), String> {
    if masks.len() > MAX_PRIVACY_MASKS {
        return Err(format!(
            "a camera has at most {MAX_PRIVACY_MASKS} privacy masks"
        ));
    }
    for (index, mask) in masks.iter().enumerate() {
        if let Some(problem) = mask.problem() {
            return Err(format!("privacy mask {}: {problem}", index + 1));
        }
    }
    Ok(())
}

/// The pixels a camera's masks cover in a picture of one size: per row, the
/// covered columns as sorted, disjoint `[start, end)` spans.
///
/// Built for any masks, even ones that would not pass validation (a
/// configuration file edited by hand): points are clamped into the picture
/// and a shape that covers nothing covers nothing. A rectangle covers every
/// pixel it touches; a polygon covers the pixels whose centre is inside it
/// (non-zero winding, so a polygon that crosses itself leaves no hole).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskRaster {
    width: u32,
    height: u32,
    rows: Vec<Vec<(u32, u32)>>,
}

impl MaskRaster {
    pub fn new(masks: &[PrivacyMask], width: u32, height: u32) -> Self {
        let mut rows = vec![Vec::new(); height as usize];
        for mask in masks {
            let points: Vec<[f64; 2]> = mask
                .points
                .iter()
                .map(|[x, y]| [clamp_unit(*x), clamp_unit(*y)])
                .collect();
            match mask.shape {
                MaskShape::Rect => add_rect(&mut rows, &points, width, height),
                MaskShape::Polygon => add_polygon(&mut rows, &points, width, height),
            }
        }
        for row in &mut rows {
            merge(row);
        }
        Self {
            width,
            height,
            rows,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The covered spans of row `y` (empty beyond the picture).
    pub fn row(&self, y: u32) -> &[(u32, u32)] {
        self.rows.get(y as usize).map_or(&[], Vec::as_slice)
    }

    /// Whether no pixel is covered.
    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(Vec::is_empty)
    }

    pub fn covers(&self, x: u32, y: u32) -> bool {
        self.row(y)
            .iter()
            .any(|&(start, end)| start <= x && x < end)
    }

    /// Covered pixels in all.
    pub fn covered(&self) -> u64 {
        self.rows
            .iter()
            .flatten()
            .map(|&(start, end)| u64::from(end - start))
            .sum()
    }

    /// The same coverage for a plane sampled once every `sx` × `sy` pixels
    /// (the colour planes of 4:2:0 video: 2 × 2). A sample is covered when
    /// any pixel it stands for is, so no colour of a covered pixel is kept.
    pub fn subsampled(&self, sx: u32, sy: u32) -> MaskRaster {
        let (sx, sy) = (sx.max(1), sy.max(1));
        let width = self.width.div_ceil(sx);
        let height = self.height.div_ceil(sy);
        let mut rows = vec![Vec::new(); height as usize];
        for (y, spans) in self.rows.iter().enumerate() {
            let Some(target) = rows.get_mut(y / sy as usize) else {
                continue;
            };
            target.extend(
                spans
                    .iter()
                    .map(|&(start, end)| (start / sx, end.div_ceil(sx).min(width))),
            );
        }
        for row in &mut rows {
            merge(row);
        }
        MaskRaster {
            width,
            height,
            rows,
        }
    }
}

fn clamp_unit(value: f32) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        f64::from(value).clamp(0.0, 1.0)
    }
}

fn add_rect(rows: &mut [Vec<(u32, u32)>], points: &[[f64; 2]], width: u32, height: u32) {
    let [[ax, ay], [bx, by]] = points else {
        return;
    };
    let (w, h) = (f64::from(width), f64::from(height));
    let x0 = floor_px(ax.min(*bx) * w);
    let x1 = ceil_px(ax.max(*bx) * w).min(width);
    let y0 = floor_px(ay.min(*by) * h);
    let y1 = ceil_px(ay.max(*by) * h).min(height);
    if x0 >= x1 {
        return;
    }
    for row in rows.iter_mut().take(y1 as usize).skip(y0 as usize) {
        row.push((x0, x1));
    }
}

/// Points are stored as `f32`: 0.9 reads as 0.89999998, which is not meant
/// to reach into the pixel before the edge. Within this share of a pixel, an
/// edge is taken to lie on the pixel boundary.
const EDGE_TOLERANCE: f64 = 1e-3;

fn floor_px(value: f64) -> u32 {
    (value + EDGE_TOLERANCE).floor().max(0.0) as u32
}

fn ceil_px(value: f64) -> u32 {
    (value - EDGE_TOLERANCE).ceil().max(0.0) as u32
}

fn add_polygon(rows: &mut [Vec<(u32, u32)>], points: &[[f64; 2]], width: u32, height: u32) {
    if points.len() < 3 {
        return;
    }
    let (w, h) = (f64::from(width), f64::from(height));
    let corners: Vec<[f64; 2]> = points.iter().map(|[x, y]| [x * w, y * h]).collect();
    let mut crossings: Vec<(f64, i32)> = Vec::new();
    for (y, row) in rows.iter_mut().enumerate() {
        let centre = y as f64 + 0.5;
        crossings.clear();
        for (&[x0, y0], &[x1, y1]) in corners.iter().zip(corners.iter().cycle().skip(1)) {
            let direction = if y0 <= centre && centre < y1 {
                1
            } else if y1 <= centre && centre < y0 {
                -1
            } else {
                continue;
            };
            let x = x0 + (centre - y0) * (x1 - x0) / (y1 - y0);
            crossings.push((x, direction));
        }
        crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut winding = 0;
        let mut inside_from = 0.0;
        for &(x, direction) in &crossings {
            let was_inside = winding != 0;
            winding += direction;
            if !was_inside && winding != 0 {
                inside_from = x;
            } else if was_inside && winding == 0 {
                // Columns whose centre (c + 0.5) lies in [inside_from, x).
                let start = (inside_from - 0.5).ceil().clamp(0.0, w) as u32;
                let end = (x - 0.5).ceil().clamp(0.0, w) as u32;
                if start < end {
                    row.push((start, end));
                }
            }
        }
    }
}

/// Sort and join overlapping or touching spans.
fn merge(row: &mut Vec<(u32, u32)>) {
    if row.len() < 2 {
        return;
    }
    row.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(row.len());
    for &(start, end) in row.iter() {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    *row = merged;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rectangle_covers_every_pixel_it_touches() {
        let raster = MaskRaster::new(&[PrivacyMask::rect(0.25, 0.5, 0.5, 1.0)], 8, 4);
        for y in 0..4 {
            let expected: &[(u32, u32)] = if y >= 2 { &[(2, 4)] } else { &[] };
            assert_eq!(raster.row(y), expected, "row {y}");
        }
        // Corners given the other way round cover the same pixels, and a
        // corner between pixels takes the pixel it touches.
        let flipped = MaskRaster::new(&[PrivacyMask::rect(0.5, 1.0, 0.25, 0.5)], 8, 4);
        assert_eq!(flipped, raster);
        let partial = MaskRaster::new(&[PrivacyMask::rect(0.3, 0.0, 0.45, 0.1)], 10, 10);
        assert_eq!(partial.row(0), &[(3, 5)]);
        assert!(partial.row(1).is_empty());
        assert_eq!(partial.covered(), 2);
    }

    #[test]
    fn a_polygon_covers_the_pixels_whose_centre_is_inside() {
        // A triangle with its right angle at the top left of a 4 × 4 picture.
        let triangle = PrivacyMask::polygon(vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]);
        let raster = MaskRaster::new(&[triangle], 4, 4);
        assert_eq!(raster.row(0), &[(0, 3)]);
        assert_eq!(raster.row(1), &[(0, 2)]);
        assert_eq!(raster.row(2), &[(0, 1)]);
        assert!(raster.row(3).is_empty());
        // The whole picture as a polygon covers it all.
        let whole = PrivacyMask::polygon(vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]);
        assert_eq!(MaskRaster::new(&[whole], 7, 5).covered(), 35);
    }

    #[test]
    fn a_polygon_that_crosses_itself_leaves_no_hole() {
        // A bow tie whose two halves overlap nowhere: both are covered, and
        // it may be saved (its signed area is zero).
        let bow_tie = PrivacyMask::polygon(vec![[0.0, 0.0], [1.0, 1.0], [1.0, 0.0], [0.0, 1.0]]);
        assert_eq!(
            validate_privacy_masks(std::slice::from_ref(&bow_tie)),
            Ok(())
        );
        let raster = MaskRaster::new(&[bow_tie], 100, 100);
        assert!(
            raster.covers(10, 50) && raster.covers(90, 50),
            "both halves"
        );
        assert!(!raster.covers(50, 10) && !raster.covers(50, 90));
        // A pentagram, whose centre an even-odd rule would leave uncovered.
        let star = PrivacyMask::polygon(vec![
            [0.5, 0.0],
            [0.79, 0.9],
            [0.02, 0.35],
            [0.98, 0.35],
            [0.21, 0.9],
        ]);
        let raster = MaskRaster::new(&[star], 100, 100);
        assert!(raster.covers(50, 50), "the centre of the star is covered");
        assert!(!raster.covers(5, 5));
    }

    #[test]
    fn overlapping_masks_are_joined_into_one_span() {
        let raster = MaskRaster::new(
            &[
                PrivacyMask::rect(0.0, 0.0, 0.5, 1.0),
                PrivacyMask::rect(0.25, 0.0, 0.75, 1.0),
                PrivacyMask::rect(0.9, 0.0, 1.0, 1.0),
            ],
            100,
            2,
        );
        assert_eq!(raster.row(0), &[(0, 75), (90, 100)]);
        assert_eq!(raster.row(1), &[(0, 75), (90, 100)]);
    }

    #[test]
    fn masks_scale_with_the_picture() {
        let mask = PrivacyMask::rect(0.5, 0.5, 1.0, 1.0);
        let small = MaskRaster::new(std::slice::from_ref(&mask), 640, 360);
        let large = MaskRaster::new(std::slice::from_ref(&mask), 1920, 1080);
        assert_eq!(small.covered() * 9, large.covered());
        assert!(large.covers(1919, 1079) && !large.covers(959, 539));
    }

    #[test]
    fn points_outside_the_picture_are_clamped_when_drawn() {
        // A hand-edited file: still covers what lies inside the picture.
        let wide = PrivacyMask::rect(-0.5, -1.0, 0.5, 2.0);
        let raster = MaskRaster::new(&[wide], 10, 4);
        assert_eq!(raster.covered(), 20);
        assert!(raster.covers(0, 0) && raster.covers(4, 3) && !raster.covers(5, 0));
        // Degenerate shapes cover nothing and never panic.
        let nothing = [
            PrivacyMask::rect(0.2, 0.2, 0.2, 0.9),
            PrivacyMask::polygon(vec![[0.1, 0.1], [0.9, 0.9]]),
            PrivacyMask {
                name: String::new(),
                shape: MaskShape::Rect,
                points: vec![[0.1, 0.1]],
            },
            PrivacyMask::polygon(vec![[f32::NAN, 0.0], [1.0, f32::INFINITY], [0.0, 1.0]]),
        ];
        let raster = MaskRaster::new(&nothing[..3], 10, 10);
        assert!(raster.is_empty());
        MaskRaster::new(&nothing[3..], 10, 10);
        assert!(MaskRaster::new(&[], 0, 0).is_empty());
    }

    #[test]
    fn colour_planes_cover_every_sample_a_covered_pixel_shares() {
        // Pixel 3 of row 1 alone: its 2 × 2 colour sample is (1, 0).
        let raster = MaskRaster::new(&[PrivacyMask::rect(0.3, 0.25, 0.4, 0.5)], 10, 4);
        assert_eq!(raster.row(1), &[(3, 4)]);
        let chroma = raster.subsampled(2, 2);
        assert_eq!((chroma.width(), chroma.height()), (5, 2));
        assert_eq!(chroma.row(0), &[(1, 2)]);
        assert!(chroma.row(1).is_empty());
        // Odd sizes round up, and the last sample is kept inside the plane.
        let edge = MaskRaster::new(&[PrivacyMask::rect(0.9, 0.0, 1.0, 1.0)], 9, 3);
        let chroma = edge.subsampled(2, 2);
        assert_eq!((chroma.width(), chroma.height()), (5, 2));
        assert_eq!(chroma.row(1), &[(4, 5)]);
    }

    #[test]
    fn validation_names_what_is_wrong() {
        let good = [
            PrivacyMask::rect(0.1, 0.1, 0.4, 0.3),
            PrivacyMask::polygon(vec![[0.0, 0.0], [1.0, 0.0], [0.5, 1.0]]),
        ];
        assert_eq!(validate_privacy_masks(&good), Ok(()));
        assert_eq!(validate_privacy_masks(&[]), Ok(()));
        let cases = [
            (PrivacyMask::rect(0.1, 0.1, 1.2, 0.3), "inside the picture"),
            (PrivacyMask::rect(-0.1, 0.1, 0.2, 0.3), "inside the picture"),
            (
                PrivacyMask::rect(0.1, 0.1, 0.1, 0.3),
                "a width and a height",
            ),
            (
                PrivacyMask::polygon(vec![[0.0, 0.0], [1.0, 1.0]]),
                "at least three points",
            ),
            (
                PrivacyMask::polygon(vec![[0.0, 0.0], [0.5, 0.5], [1.0, 1.0]]),
                "cover an area",
            ),
            (
                PrivacyMask::polygon(vec![[0.5, 0.5]; MAX_MASK_POINTS + 1]),
                "at most 64 points",
            ),
            (
                PrivacyMask {
                    name: String::new(),
                    shape: MaskShape::Rect,
                    points: vec![[0.1, 0.1], [0.2, 0.2], [0.3, 0.3]],
                },
                "exactly two corners",
            ),
            (
                PrivacyMask {
                    name: "x".repeat(MAX_MASK_NAME + 1),
                    ..PrivacyMask::rect(0.1, 0.1, 0.2, 0.2)
                },
                "name is longer",
            ),
        ];
        for (mask, expected) in cases {
            let error = validate_privacy_masks(&[good[0].clone(), mask]).unwrap_err();
            assert!(error.starts_with("privacy mask 2: "), "{error}");
            assert!(error.contains(expected), "{error}");
        }
        let too_many = vec![good[0].clone(); MAX_PRIVACY_MASKS + 1];
        assert!(validate_privacy_masks(&too_many)
            .unwrap_err()
            .contains("at most 32"));
        assert!(validate_privacy_masks(&too_many[..MAX_PRIVACY_MASKS]).is_ok());
    }

    #[test]
    fn masks_read_and_write_the_documented_json() {
        let text = r#"[
            {"shape": "rect", "points": [[0.1, 0.2], [0.3, 0.4]]},
            {"name": "Neighbour", "shape": "polygon", "points": [[0, 0], [1, 0], [0, 1]]}
        ]"#;
        let masks: Vec<PrivacyMask> = serde_json::from_str(text).unwrap();
        assert_eq!(masks[0], PrivacyMask::rect(0.1, 0.2, 0.3, 0.4));
        assert_eq!(masks[1].name, "Neighbour");
        assert_eq!(masks[1].shape, MaskShape::Polygon);
        let written = serde_json::to_value(&masks[0]).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"shape": "rect", "points": [[0.1f32, 0.2f32], [0.3f32, 0.4f32]]})
        );
        assert!(
            serde_json::from_str::<PrivacyMask>(r#"{"shape": "circle", "points": []}"#).is_err()
        );
    }
}
