//! The pure picture analysis: a small picture made from a camera's frame
//! ([`Prepared`]), the measures taken of it ([`Features`]), how well it
//! matches the reference picture ([`Match`]), and every detector's vote on
//! it ([`analyze`]).
//!
//! Pictures are analysed at 160 × 90 (and 80 × 45 for the view's
//! structure), in luma and saturation only, skipping pixels a privacy mask
//! blacks out. Nothing here reads files, waits or allocates more than a few
//! small buffers; every pixel is read through `get` or iterators.

use image::RgbImage;
use nw_core::picture_health::Sensitivity;
use nw_core::privacy::{MaskRaster, PrivacyMask};
use serde::{Deserialize, Serialize};

use super::detect::{self, Inputs, Vote};

/// Width of the analysis picture.
pub const WIDTH: usize = 160;
/// Height of the analysis picture.
pub const HEIGHT: usize = 90;
/// Width of the coarse level the view's structure is compared on.
pub const COARSE_W: usize = WIDTH / 2;
/// Height of the coarse level.
pub const COARSE_H: usize = HEIGHT / 2;
/// Side of a block, in analysis pixels: a 16 × 9 grid.
pub const BLOCK: usize = 10;
pub const BLOCKS_X: usize = WIDTH / BLOCK;
pub const BLOCKS_Y: usize = HEIGHT / BLOCK;
/// The coarse level's blocks the view's match is judged on: a 4 × 3 grid.
pub const MATCH_BLOCKS_X: usize = 4;
pub const MATCH_BLOCKS_Y: usize = 3;
/// Fewest pixels a privacy mask may leave for a picture to be judged.
pub const MIN_VALID: f32 = 0.25;
/// A Sobel response above this is an edge.
const EDGE: f32 = 24.0;
/// A pixel this much more saturated than grey is coloured.
const COLOURED: u8 = 24;
/// A coarse block whose mean squared gradient reaches this has texture.
const TEXTURE_ENERGY: f32 = 4.0;
/// How far the view is searched for having moved, in coarse pixels.
pub const SHIFT_X: i32 = 8;
pub const SHIFT_Y: i32 = 5;

/// A camera picture made small for analysis: luma, saturation and whether a
/// privacy mask leaves each pixel visible, row by row.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub luma: Vec<u8>,
    pub sat: Vec<u8>,
    pub valid: Vec<bool>,
}

impl Frame {
    /// `image` box-filtered to [`WIDTH`] × [`HEIGHT`], with `masks`'
    /// pixels marked not valid. `None` for an empty picture.
    pub fn from_rgb(image: &RgbImage, masks: &[PrivacyMask]) -> Option<Self> {
        let (sw, sh) = (image.width() as usize, image.height() as usize);
        if sw == 0 || sh == 0 {
            return None;
        }
        let raw = image.as_raw();
        let raster = MaskRaster::new(masks, WIDTH as u32, HEIGHT as u32);
        let mut luma = Vec::with_capacity(WIDTH * HEIGHT);
        let mut sat = Vec::with_capacity(WIDTH * HEIGHT);
        let mut valid = Vec::with_capacity(WIDTH * HEIGHT);
        for oy in 0..HEIGHT {
            let y0 = oy * sh / HEIGHT;
            let y1 = ((oy + 1) * sh / HEIGHT).max(y0 + 1).min(sh);
            for ox in 0..WIDTH {
                let x0 = ox * sw / WIDTH;
                let x1 = ((ox + 1) * sw / WIDTH).max(x0 + 1).min(sw);
                let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
                for y in y0..y1 {
                    let start = (y * sw + x0) * 3;
                    let end = (y * sw + x1) * 3;
                    let Some(row) = raw.get(start..end) else {
                        continue;
                    };
                    for [pr, pg, pb] in row.as_chunks::<3>().0 {
                        r += u64::from(*pr);
                        g += u64::from(*pg);
                        b += u64::from(*pb);
                        n += 1;
                    }
                }
                let n = n.max(1);
                let (r, g, b) = (r / n, g / n, b / n);
                let y = (77 * r + 150 * g + 29 * b) >> 8;
                let max = r.max(g).max(b);
                let min = r.min(g).min(b);
                luma.push(u8::try_from(y.min(255)).unwrap_or(255));
                sat.push(u8::try_from((max - min).min(255)).unwrap_or(255));
                valid.push(!raster.covers(ox as u32, oy as u32));
            }
        }
        Some(Self { luma, sat, valid })
    }

    fn luma_at(&self, x: usize, y: usize) -> f32 {
        f32::from(self.luma.get(y * WIDTH + x).copied().unwrap_or(0))
    }

    fn valid_at(&self, x: usize, y: usize) -> bool {
        x < WIDTH && y < HEIGHT && self.valid.get(y * WIDTH + x).copied().unwrap_or(false)
    }
}

/// The measures of a picture, over its valid pixels only.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Features {
    /// Share of the picture no privacy mask covers.
    pub valid_frac: f32,
    pub mean_y: f32,
    pub std_y: f32,
    /// Mean saturation (max − min of R, G, B).
    pub mean_s: f32,
    /// Share of pixels that are clearly coloured.
    pub colorful: f32,
    /// Mean Sobel response (|gx| + |gy|).
    pub sobel_mean: f32,
    /// Root mean square Sobel response: falls with blur, unlike the mean.
    pub sobel_rms: f32,
    /// Share of pixels on an edge.
    pub edge_frac: f32,
    /// Sharpness that gain and offset do not change: `sobel_rms / std_y`.
    pub nge: f32,
    /// Fine detail that gain and offset do not change: the root mean square
    /// Laplacian over `std_y`. It falls much faster with blur than `nge`
    /// (an edge blurred `w` wide keeps `w^-1.5` of it, against `w^-0.5`).
    pub fine: f32,
    /// Each block's luma standard deviation (16 × 9, row by row); `None`
    /// for a block mostly under a privacy mask.
    #[serde(skip)]
    pub block_std: Vec<Option<f32>>,
    /// Each block's mean luma, likewise.
    #[serde(skip)]
    pub block_mean: Vec<Option<f32>>,
}

impl Features {
    pub fn of(frame: &Frame) -> Self {
        let mut count = 0u32;
        let (mut sum_y, mut sum_yy, mut sum_s, mut coloured) = (0f64, 0f64, 0f64, 0u32);
        for ((y, s), valid) in frame.luma.iter().zip(&frame.sat).zip(&frame.valid) {
            if !valid {
                continue;
            }
            count += 1;
            let y = f64::from(*y);
            sum_y += y;
            sum_yy += y * y;
            sum_s += f64::from(*s);
            if *s > COLOURED {
                coloured += 1;
            }
        }
        let total = (WIDTH * HEIGHT) as f32;
        let mut features = Features {
            valid_frac: count as f32 / total,
            ..Features::default()
        };
        if count > 0 {
            let n = f64::from(count);
            let mean = sum_y / n;
            features.mean_y = mean as f32;
            features.std_y = (sum_yy / n - mean * mean).max(0.0).sqrt() as f32;
            features.mean_s = (sum_s / n) as f32;
            features.colorful = coloured as f32 / count as f32;
        }
        let (mut edges, mut sobel_n, mut sobel_sum, mut sobel_sq) = (0u32, 0u32, 0f64, 0f64);
        let mut laplace_sq = 0f64;
        for y in 1..HEIGHT - 1 {
            for x in 1..WIDTH - 1 {
                let Some(response) = sobel(frame, x, y) else {
                    continue;
                };
                sobel_n += 1;
                sobel_sum += f64::from(response.0);
                sobel_sq += f64::from(response.1);
                laplace_sq += f64::from(response.2 * response.2);
                if response.0 > EDGE {
                    edges += 1;
                }
            }
        }
        if sobel_n > 0 {
            let n = f64::from(sobel_n);
            features.sobel_mean = (sobel_sum / n) as f32;
            features.sobel_rms = (sobel_sq / n).sqrt() as f32;
            features.fine = ((laplace_sq / n).sqrt() as f32) / features.std_y.max(1.0);
            features.edge_frac = edges as f32 / sobel_n as f32;
        }
        features.nge = features.sobel_rms / features.std_y.max(1.0);
        (features.block_std, features.block_mean) = block_stats(frame);
        features
    }
}

/// The Sobel response at `(x, y)`: `(|gx| + |gy|, gx² + gy²)`, and the
/// 4-neighbour Laplacian, when it and its eight neighbours are visible (a
/// mask's edge is no detail).
fn sobel(frame: &Frame, x: usize, y: usize) -> Option<(f32, f32, f32)> {
    for dy in 0..3 {
        for dx in 0..3 {
            if !frame.valid_at(x + dx - 1, y + dy - 1) {
                return None;
            }
        }
    }
    let p = |dx: usize, dy: usize| frame.luma_at(x + dx - 1, y + dy - 1);
    let gx = (p(2, 0) + 2.0 * p(2, 1) + p(2, 2)) - (p(0, 0) + 2.0 * p(0, 1) + p(0, 2));
    let gy = (p(0, 2) + 2.0 * p(1, 2) + p(2, 2)) - (p(0, 0) + 2.0 * p(1, 0) + p(2, 0));
    let laplace = p(1, 0) + p(0, 1) + p(2, 1) + p(1, 2) - 4.0 * p(1, 1);
    Some((gx.abs() + gy.abs(), gx * gx + gy * gy, laplace))
}

/// Each block's luma standard deviation and mean.
type BlockStats = (Vec<Option<f32>>, Vec<Option<f32>>);

fn block_stats(frame: &Frame) -> BlockStats {
    let mut stds = Vec::with_capacity(BLOCKS_X * BLOCKS_Y);
    let mut means = Vec::with_capacity(BLOCKS_X * BLOCKS_Y);
    for by in 0..BLOCKS_Y {
        for bx in 0..BLOCKS_X {
            let (mut n, mut sum, mut sq) = (0u32, 0f32, 0f32);
            for y in by * BLOCK..(by + 1) * BLOCK {
                for x in bx * BLOCK..(bx + 1) * BLOCK {
                    if frame.valid_at(x, y) {
                        let v = frame.luma_at(x, y);
                        n += 1;
                        sum += v;
                        sq += v * v;
                    }
                }
            }
            if (n as usize) * 2 < BLOCK * BLOCK {
                stds.push(None);
                means.push(None);
                continue;
            }
            let mean = sum / n as f32;
            stds.push(Some((sq / n as f32 - mean * mean).max(0.0).sqrt()));
            means.push(Some(mean));
        }
    }
    (stds, means)
}

/// The view's structure: luma gradients on a blurred 80 × 45 level, which
/// survive blur, noise and exposure changes.
#[derive(Debug, Clone, PartialEq)]
pub struct Coarse {
    pub gx: Vec<f32>,
    pub gy: Vec<f32>,
    /// Whether each gradient is made of visible pixels only.
    pub ok: Vec<bool>,
}

impl Coarse {
    pub fn of(frame: &Frame) -> Self {
        let n = COARSE_W * COARSE_H;
        let mut level = vec![0f32; n];
        let mut seen = vec![false; n];
        for (i, (value, visible)) in level.iter_mut().zip(seen.iter_mut()).enumerate() {
            let (cx, cy) = (i % COARSE_W, i / COARSE_W);
            let (x, y) = (cx * 2, cy * 2);
            let all = frame.valid_at(x, y)
                && frame.valid_at(x + 1, y)
                && frame.valid_at(x, y + 1)
                && frame.valid_at(x + 1, y + 1);
            if all {
                *value = (frame.luma_at(x, y)
                    + frame.luma_at(x + 1, y)
                    + frame.luma_at(x, y + 1)
                    + frame.luma_at(x + 1, y + 1))
                    / 4.0;
                *visible = true;
            }
        }
        let at = |values: &[f32], x: usize, y: usize| values.get(y * COARSE_W + x).copied();
        let seen_at = |x: usize, y: usize| seen.get(y * COARSE_W + x).copied().unwrap_or(false);
        // A 3 × 3 blur over visible neighbours.
        let mut blurred = vec![0f32; n];
        for (i, value) in blurred.iter_mut().enumerate() {
            let (x, y) = (i % COARSE_W, i / COARSE_W);
            if !seen_at(x, y) {
                continue;
            }
            let (mut sum, mut count) = (0f32, 0f32);
            for ny in y.saturating_sub(1)..=(y + 1).min(COARSE_H - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(COARSE_W - 1) {
                    if seen_at(nx, ny) {
                        sum += at(&level, nx, ny).unwrap_or(0.0);
                        count += 1.0;
                    }
                }
            }
            *value = sum / count.max(1.0);
        }
        let mut gx = vec![0f32; n];
        let mut gy = vec![0f32; n];
        let mut ok = vec![false; n];
        for i in 0..n {
            let (x, y) = (i % COARSE_W, i / COARSE_W);
            if x == 0 || y == 0 || x + 1 >= COARSE_W || y + 1 >= COARSE_H {
                continue;
            }
            let usable = seen_at(x - 1, y)
                && seen_at(x + 1, y)
                && seen_at(x, y - 1)
                && seen_at(x, y + 1)
                && seen_at(x, y);
            if !usable {
                continue;
            }
            let b = |x: usize, y: usize| at(&blurred, x, y).unwrap_or(0.0);
            if let (Some(gx), Some(gy), Some(ok)) = (gx.get_mut(i), gy.get_mut(i), ok.get_mut(i)) {
                *gx = (b(x + 1, y) - b(x - 1, y)) / 2.0;
                *gy = (b(x, y + 1) - b(x, y - 1)) / 2.0;
                *ok = true;
            }
        }
        Self { gx, gy, ok }
    }

    fn gradient(&self, x: i32, y: i32) -> Option<(f32, f32)> {
        if x < 0 || y < 0 || x >= COARSE_W as i32 || y >= COARSE_H as i32 {
            return None;
        }
        let i = y as usize * COARSE_W + x as usize;
        if !self.ok.get(i).copied().unwrap_or(false) {
            return None;
        }
        Some((
            self.gx.get(i).copied().unwrap_or(0.0),
            self.gy.get(i).copied().unwrap_or(0.0),
        ))
    }
}

/// A picture ready to be compared: its small frame, measures and structure.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    pub frame: Frame,
    pub features: Features,
    pub coarse: Coarse,
}

impl Prepared {
    pub fn of(frame: Frame) -> Self {
        let features = Features::of(&frame);
        let coarse = Coarse::of(&frame);
        Self {
            frame,
            features,
            coarse,
        }
    }

    pub fn from_rgb(image: &RgbImage, masks: &[PrivacyMask]) -> Option<Self> {
        Frame::from_rgb(image, masks).map(Self::of)
    }

    /// Whether the picture is clean enough to become a reference by itself:
    /// not flat, lit, neither dark nor washed out, mostly visible.
    pub fn clean_for_reference(&self) -> bool {
        let f = &self.features;
        let scene = Scene::of(f);
        !scene.flat && f.std_y >= 12.0 && (40.0..=220.0).contains(&f.mean_y) && f.valid_frac >= 0.5
    }
}

/// What kind of picture it is, as the detectors need to know.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scene {
    /// Night without light, or a covered lens.
    pub dark: bool,
    /// Bright and with detail enough to judge sharpness.
    pub lit: bool,
    /// Grey: an IR night picture, or a monochrome camera.
    pub mono: bool,
    /// Clearly in colour.
    pub colorful: bool,
    /// No detail at all: one flat colour.
    pub flat: bool,
}

impl Scene {
    pub fn of(f: &Features) -> Self {
        Self {
            dark: f.mean_y < 30.0,
            lit: f.mean_y >= 45.0 && f.std_y >= 10.0,
            mono: f.mean_s < 3.5 && f.colorful < 0.01,
            colorful: f.mean_s >= 10.0 && f.colorful >= 0.10,
            flat: f.std_y < 5.0 && f.edge_frac < 0.003,
        }
    }
}

/// How well the current picture's structure matches the reference's.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Match {
    /// Gradient correlation with no shift, over the whole picture.
    pub c0: f32,
    /// The median of each textured block's correlation with no shift: a
    /// passing car or person changes a few blocks only.
    pub m0: Option<f32>,
    /// The best correlation at a shift of 2 coarse pixels or more…
    pub best: f32,
    /// …and that shift, `[x, y]`: where the reference's content is now.
    pub shift: [i32; 2],
    /// The best correlation at any shift.
    pub best_any: f32,
    /// Blocks of the reference with texture enough to compare.
    pub textured_blocks: usize,
}

/// The gradient correlation of `reference` with `current` moved by
/// `(dx, dy)` over the reference's coarse pixels in `area`
/// (`x0, y0, x1, y1`, end exclusive), and the reference's mean energy there.
fn correlation(
    reference: &Coarse,
    current: &Coarse,
    dx: i32,
    dy: i32,
    area: (usize, usize, usize, usize),
) -> (f32, f32) {
    let (x0, y0, x1, y1) = area;
    let (mut num, mut er, mut ec, mut n) = (0f64, 0f64, 0f64, 0u32);
    for y in y0..y1 {
        for x in x0..x1 {
            let Some((rx, ry)) = reference.gradient(x as i32, y as i32) else {
                continue;
            };
            let Some((cx, cy)) = current.gradient(x as i32 + dx, y as i32 + dy) else {
                continue;
            };
            num += f64::from(rx * cx + ry * cy);
            er += f64::from(rx * rx + ry * ry);
            ec += f64::from(cx * cx + cy * cy);
            n += 1;
        }
    }
    if n == 0 {
        return (0.0, 0.0);
    }
    let energy = (er / f64::from(n)) as f32;
    if er <= 1e-6 || ec <= 1e-6 {
        return (0.0, energy);
    }
    ((num / (er * ec).sqrt()) as f32, energy)
}

impl Match {
    pub fn of(reference: &Coarse, current: &Coarse) -> Self {
        let whole = (0, 0, COARSE_W, COARSE_H);
        let (c0, _) = correlation(reference, current, 0, 0, whole);
        let mut best = f32::MIN;
        let mut best_any = c0;
        let mut shift = [0, 0];
        for dy in -SHIFT_Y..=SHIFT_Y {
            for dx in -SHIFT_X..=SHIFT_X {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let (c, _) = correlation(reference, current, dx, dy, whole);
                best_any = best_any.max(c);
                if dx.abs().max(dy.abs()) >= 2 && c > best {
                    best = c;
                    shift = [dx, dy];
                }
            }
        }
        let bw = COARSE_W / MATCH_BLOCKS_X;
        let bh = COARSE_H / MATCH_BLOCKS_Y;
        let mut blocks = Vec::with_capacity(MATCH_BLOCKS_X * MATCH_BLOCKS_Y);
        for by in 0..MATCH_BLOCKS_Y {
            for bx in 0..MATCH_BLOCKS_X {
                let area = (bx * bw, by * bh, (bx + 1) * bw, (by + 1) * bh);
                let (c, energy) = correlation(reference, current, 0, 0, area);
                if energy >= TEXTURE_ENERGY {
                    blocks.push(c);
                }
            }
        }
        let textured_blocks = blocks.len();
        blocks.sort_by(f32::total_cmp);
        let m0 = median(&blocks);
        Self {
            c0,
            m0,
            best: best.max(-1.0),
            shift,
            best_any,
            textured_blocks,
        }
    }
}

/// The median of sorted `values`.
fn median(values: &[f32]) -> Option<f32> {
    let mid = values.len() / 2;
    if values.is_empty() {
        None
    } else if values.len() % 2 == 1 {
        values.get(mid).copied()
    } else {
        Some((values.get(mid - 1).copied()? + values.get(mid).copied()?) / 2.0)
    }
}

/// How readily each detector reports: ratios are scaled by `k`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    pub k: f32,
    /// Confirmations needed on top of each finding's own.
    pub extra_confirmations: u8,
}

impl Thresholds {
    pub fn for_sensitivity(sensitivity: Sensitivity) -> Self {
        match sensitivity {
            Sensitivity::Low => Self {
                k: 0.8,
                extra_confirmations: 1,
            },
            Sensitivity::Normal => Self {
                k: 1.0,
                extra_confirmations: 0,
            },
            Sensitivity::High => Self {
                k: 1.2,
                extra_confirmations: 0,
            },
        }
    }
}

impl Default for Thresholds {
    fn default() -> Self {
        Self::for_sensitivity(Sensitivity::Normal)
    }
}

/// Every detector's vote on one picture, with what they saw.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    pub features: Features,
    pub scene: Scene,
    pub matching: Match,
    pub covered: Vote,
    pub moved: Vote,
    pub focus: Vote,
    pub night: Vote,
    pub glare: Vote<detect::Glare>,
}

impl Analysis {
    /// Whether the picture is flat and dark: covered, or a night without
    /// any light ([`super::tracker`] tells them apart by how it came).
    pub fn dark_flat(&self) -> bool {
        self.scene.flat && self.features.mean_y <= 30.0
    }
}

/// Compare `current` with `reference`. `color_capable`: the camera has
/// been seen in colour, so a grey picture of it is its night mode.
pub fn analyze(
    reference: &Prepared,
    color_capable: bool,
    current: &Prepared,
    thresholds: &Thresholds,
) -> Analysis {
    let matching = Match::of(&reference.coarse, &current.coarse);
    let inputs = Inputs {
        reference,
        current,
        ref_scene: Scene::of(&reference.features),
        cur_scene: Scene::of(&current.features),
        matching: &matching,
        color_capable,
        t: thresholds,
    };
    let enough = current.features.valid_frac >= MIN_VALID;
    let gate = |vote: Vote| if enough { vote } else { Vote::Inconclusive };
    let covered = gate(detect::covered::vote(&inputs));
    let covered_now = covered.is_candidate();
    let glare = if enough {
        detect::glare::vote(&inputs)
    } else {
        Vote::Inconclusive
    };
    Analysis {
        features: current.features.clone(),
        scene: inputs.cur_scene,
        matching,
        moved: gate(detect::moved::vote(&inputs)),
        focus: gate(if covered_now {
            Vote::Inconclusive
        } else {
            detect::focus::vote(&inputs)
        }),
        night: gate(detect::night::vote(&inputs)),
        glare,
        covered,
    }
}

#[cfg(test)]
pub(crate) mod test_frames {
    //! Synthetic camera pictures: a seeded textured scene, and what a
    //! camera does to it (moved, blurred, darker, grey, covered, glare).
    use image::{Rgb, RgbImage};

    pub const W: u32 = 320;
    pub const H: u32 = 180;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn below(&mut self, n: u32) -> u32 {
            self.next() % n.max(1)
        }
    }

    /// A daytime scene: a sky-to-ground gradient, coloured rectangles,
    /// checkerboards and a little sensor noise. The same seed gives the same
    /// picture.
    pub fn scene(seed: u64) -> RgbImage {
        let mut rng = Lcg(seed.wrapping_add(17));
        let mut image = RgbImage::from_fn(W, H, |_, y| {
            let t = y as f32 / H as f32;
            Rgb([
                (110.0 + 40.0 * t) as u8,
                (150.0 + 20.0 * t) as u8,
                (210.0 - 120.0 * t) as u8,
            ])
        });
        for _ in 0..40 {
            let (w, h) = (8 + rng.below(70), 6 + rng.below(50));
            let (x0, y0) = (rng.below(W), rng.below(H));
            let colour = Rgb([
                rng.below(256) as u8,
                rng.below(256) as u8,
                rng.below(256) as u8,
            ]);
            for y in y0..(y0 + h).min(H) {
                for x in x0..(x0 + w).min(W) {
                    image.put_pixel(x, y, colour);
                }
            }
        }
        for _ in 0..6 {
            let (x0, y0) = (rng.below(W - 40), rng.below(H - 30));
            let cell = 2 + rng.below(3);
            for y in y0..y0 + 30 {
                for x in x0..x0 + 40 {
                    let on = ((x - x0) / cell + (y - y0) / cell) % 2 == 0;
                    let v = if on { 230 } else { 30 };
                    image.put_pixel(x, y, Rgb([v, v, v]));
                }
            }
        }
        noise(&image, 3, seed)
    }

    /// `image` with uniform noise of up to ± `amount` on each channel.
    pub fn noise(image: &RgbImage, amount: i32, seed: u64) -> RgbImage {
        let mut rng = Lcg(seed ^ 0x9e37_79b9);
        let mut out = image.clone();
        for pixel in out.pixels_mut() {
            for c in pixel.0.iter_mut() {
                let n = rng.below((2 * amount + 1) as u32) as i32 - amount;
                *c = (i32::from(*c) + n).clamp(0, 255) as u8;
            }
        }
        out
    }

    /// The view moved: its content `dx`, `dy` pixels over (at 320 × 180),
    /// what comes into view a plain wall.
    pub fn shift(image: &RgbImage, dx: i32, dy: i32) -> RgbImage {
        RgbImage::from_fn(W, H, |x, y| {
            let (sx, sy) = (x as i32 - dx, y as i32 - dy);
            if sx < 0 || sy < 0 || sx >= W as i32 || sy >= H as i32 {
                Rgb([120, 120, 120])
            } else {
                *image.get_pixel(sx as u32, sy as u32)
            }
        })
    }

    /// A box blur of radius `r`.
    pub fn box_blur(image: &RgbImage, r: i32) -> RgbImage {
        RgbImage::from_fn(W, H, |x, y| {
            let mut sum = [0u32; 3];
            let mut n = 0;
            for yy in (y as i32 - r).max(0)..=(y as i32 + r).min(H as i32 - 1) {
                for xx in (x as i32 - r).max(0)..=(x as i32 + r).min(W as i32 - 1) {
                    let p = image.get_pixel(xx as u32, yy as u32);
                    for c in 0..3 {
                        sum[c] += u32::from(p.0[c]);
                    }
                    n += 1;
                }
            }
            Rgb([(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8])
        })
    }

    pub fn gain_offset(image: &RgbImage, gain: f32, offset: f32) -> RgbImage {
        map(image, |v| v * gain + offset)
    }

    pub fn gamma(image: &RgbImage, gamma: f32) -> RgbImage {
        map(image, |v| 255.0 * (v / 255.0).powf(gamma))
    }

    fn map(image: &RgbImage, f: impl Fn(f32) -> f32) -> RgbImage {
        let mut out = image.clone();
        for pixel in out.pixels_mut() {
            for c in pixel.0.iter_mut() {
                *c = f(f32::from(*c)).round().clamp(0.0, 255.0) as u8;
            }
        }
        out
    }

    /// The same picture in grey (an IR picture, or night mode).
    pub fn to_gray(image: &RgbImage) -> RgbImage {
        let mut out = image.clone();
        for pixel in out.pixels_mut() {
            let [r, g, b] = pixel.0;
            let y = ((77 * u32::from(r) + 150 * u32::from(g) + 29 * u32::from(b)) >> 8) as u8;
            pixel.0 = [y, y, y];
        }
        out
    }

    pub fn fill(colour: [u8; 3]) -> RgbImage {
        RgbImage::from_pixel(W, H, Rgb(colour))
    }

    /// `image` with its left `fraction` painted `colour`.
    pub fn patch(image: &RgbImage, fraction: f32, colour: [u8; 3]) -> RgbImage {
        let edge = (W as f32 * fraction) as u32;
        let mut out = image.clone();
        for y in 0..H {
            for x in 0..edge {
                out.put_pixel(x, y, Rgb(colour));
            }
        }
        out
    }

    /// `image` with a filled rectangle.
    pub fn rect(image: &RgbImage, x0: u32, y0: u32, w: u32, h: u32, colour: [u8; 3]) -> RgbImage {
        let mut out = image.clone();
        for y in y0..(y0 + h).min(H) {
            for x in x0..(x0 + w).min(W) {
                out.put_pixel(x, y, Rgb(colour));
            }
        }
        out
    }

    /// Bright round blobs of radius `r` at `centres`.
    pub fn glare_blobs(image: &RgbImage, centres: &[(i32, i32)], r: i32) -> RgbImage {
        let mut out = image.clone();
        for &(cx, cy) in centres {
            for y in (cy - r).max(0)..(cy + r).min(H as i32) {
                for x in (cx - r).max(0)..(cx + r).min(W as i32) {
                    if (x - cx).pow(2) + (y - cy).pow(2) <= r * r {
                        out.put_pixel(x as u32, y as u32, Rgb([255, 255, 255]));
                    }
                }
            }
        }
        out
    }

    /// `count` bright diagonal strands, 3 pixels thick and long, as a web
    /// lit by the camera's IR shows.
    pub fn strands(image: &RgbImage, count: u32) -> RgbImage {
        let mut out = image.clone();
        for i in 0..count {
            let x0 = 20 + i as i32 * 90;
            for t in 0..120 {
                let (x, y) = (x0 + t / 3, 20 + t);
                for dx in 0..4 {
                    let (px, py) = (x + dx, y);
                    if px >= 0 && py >= 0 && (px as u32) < W && (py as u32) < H {
                        out.put_pixel(px as u32, py as u32, Rgb([255, 255, 255]));
                    }
                }
            }
        }
        out
    }

    /// A JPEG round trip at quality 85, as the reference and the current
    /// picture both go through.
    pub fn jpeg(image: &RgbImage) -> RgbImage {
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 85)
            .encode_image(image)
            .unwrap();
        image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
            .unwrap()
            .to_rgb8()
    }
}

#[cfg(test)]
mod tests {
    use super::test_frames::*;
    use super::*;

    fn prepared(image: &RgbImage) -> Prepared {
        Prepared::from_rgb(image, &[]).unwrap()
    }

    #[test]
    fn a_frame_is_made_small_with_masked_pixels_marked() {
        let masks = vec![PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)];
        let frame = Frame::from_rgb(&scene(1), &masks).unwrap();
        assert_eq!(frame.luma.len(), WIDTH * HEIGHT);
        assert!(!frame.valid_at(10, 10));
        assert!(frame.valid_at(150, 10));
        let features = Features::of(&frame);
        assert!((features.valid_frac - 0.5).abs() < 0.02, "{features:?}");
        // An odd size, smaller than the analysis picture, still works.
        let tiny = RgbImage::from_pixel(7, 5, image::Rgb([10, 20, 30]));
        assert!(Frame::from_rgb(&tiny, &[]).is_some());
        assert!(Frame::from_rgb(&RgbImage::new(0, 0), &[]).is_none());
    }

    #[test]
    fn the_scene_is_lit_coloured_and_detailed() {
        let p = prepared(&scene(1));
        let s = Scene::of(&p.features);
        assert!(
            s.lit && s.colorful && !s.mono && !s.flat && !s.dark,
            "{:?}",
            p.features
        );
        assert!(p.features.nge > 0.25 && p.features.edge_frac > 0.02);
        assert!(p.features.fine > 0.0);
        // Gain and offset leave sharpness alone.
        let darker = prepared(&gain_offset(&scene(1), 0.6, 20.0));
        let ratio = darker.features.fine / p.features.fine;
        assert!((0.85..1.15).contains(&ratio), "{ratio}");
        assert!(p.clean_for_reference());
        let gray = prepared(&to_gray(&scene(1)));
        assert!(Scene::of(&gray.features).mono);
        let flat = prepared(&fill([5, 5, 5]));
        assert!(Scene::of(&flat.features).flat && !flat.clean_for_reference());
    }

    #[test]
    fn the_same_view_matches_itself_after_jpeg_and_noise() {
        let reference = prepared(&jpeg(&scene(2)));
        let current = prepared(&jpeg(&noise(&scene(2), 4, 99)));
        let m = Match::of(&reference.coarse, &current.coarse);
        assert!(m.c0 > 0.85, "{m:?}");
        assert!(m.m0.unwrap() > 0.8, "{m:?}");
        assert!(m.textured_blocks >= 10);
        let a = analyze(&reference, true, &current, &Thresholds::default());
        assert_eq!(a.covered, Vote::Clean);
        assert_eq!(a.moved, Vote::Clean);
        assert_eq!(a.focus, Vote::Clean);
        assert_eq!(a.night, Vote::Clean);
        assert!(!a.glare.is_candidate());
    }

    #[test]
    fn mostly_masked_pictures_are_not_judged() {
        let masks = vec![PrivacyMask::rect(0.0, 0.0, 0.9, 1.0)];
        let reference = Prepared::from_rgb(&scene(3), &masks).unwrap();
        let current = Prepared::from_rgb(&fill([0, 0, 0]), &masks).unwrap();
        let a = analyze(&reference, true, &current, &Thresholds::default());
        for vote in [a.covered, a.moved, a.focus, a.night] {
            assert_eq!(vote, Vote::Inconclusive);
        }
        assert_eq!(a.glare, Vote::Inconclusive);
    }

    #[test]
    fn sensitivity_scales_thresholds() {
        let low = Thresholds::for_sensitivity(Sensitivity::Low);
        let high = Thresholds::for_sensitivity(Sensitivity::High);
        assert!(low.k < 1.0 && high.k > 1.0);
        assert_eq!(low.extra_confirmations, 1);
        assert_eq!(Thresholds::default().extra_confirmations, 0);
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }
}
