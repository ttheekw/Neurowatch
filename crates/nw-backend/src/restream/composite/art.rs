//! What a composite view draws besides pictures: smooth lettering, the
//! NeuroWatch mark, the screen shown when there is nothing to show, and the
//! easing of its movements.
//!
//! Everything kept between frames is bounded: lettering in a few sizes
//! ([`MAX_SIZES`]) and one finished background.

use std::sync::OnceLock;
use std::time::Duration;

use super::canvas::{Canvas, Yuv};
use crate::restream::layout::Rect;

/// Coverage of printable ASCII (`assets/make_glyphs.py`).
static GLYPHS: &[u8] = include_bytes!("assets/glyphs.bin");
const FIRST: u32 = 32;
const COUNT: usize = 95;
/// Letter sizes kept ready; all are made again beyond this.
const MAX_SIZES: usize = 12;
/// How long one ring takes to travel out from the mark.
const RING: Duration = Duration::from_millis(3600);

const INK: (u8, u8, u8) = (0xf1, 0xf5, 0xf9);
const MUTED: (u8, u8, u8) = (0x94, 0xa3, 0xb8);
/// NeuroWatch's blue: rings, and the frame of a camera brought forward.
pub const ACCENT: (u8, u8, u8) = (0x3b, 0x82, 0xf6);

pub fn color((r, g, b): (u8, u8, u8)) -> Yuv {
    Yuv::from_rgb(r, g, b)
}

/// Slow at both ends: `t` in 0..=1 to 0..=1.
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

/// `value` in 0..=1 as an opacity.
fn alpha(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0) as u8
}

#[derive(Debug, Clone, Default)]
struct Glyph {
    width: usize,
    coverage: Vec<u8>,
}

/// The lettering as drawn once, large.
struct Master {
    height: usize,
    glyphs: Vec<Glyph>,
}

fn master() -> &'static Master {
    static MASTER: OnceLock<Master> = OnceLock::new();
    MASTER.get_or_init(|| {
        let height = GLYPHS.first().copied().map_or(1, usize::from).max(1);
        let mut at = 1 + COUNT;
        let glyphs = (0..COUNT)
            .map(|index| {
                let width = GLYPHS.get(1 + index).copied().map_or(0, usize::from);
                let pixels = width * height;
                let packed = GLYPHS.get(at..at + pixels.div_ceil(2)).unwrap_or_default();
                at += pixels.div_ceil(2);
                let mut coverage: Vec<u8> = packed
                    .iter()
                    .flat_map(|byte| [(byte >> 4) * 17, (byte & 15) * 17])
                    .collect();
                coverage.resize(pixels, 0);
                Glyph { width, coverage }
            })
            .collect();
        Master { height, glyphs }
    })
}

/// `glyph` (`height` tall) resized to `to_w` × `to_h`, every source pixel
/// counted by how much of it a pixel covers.
fn resized(glyph: &Glyph, height: usize, to_w: usize, to_h: usize) -> Glyph {
    let shares = |from: usize, to: usize| -> Vec<Vec<(usize, f32)>> {
        let step = from as f32 / to.max(1) as f32;
        (0..to)
            .map(|index| {
                let (start, end) = (index as f32 * step, (index + 1) as f32 * step);
                (start as usize..(end.ceil() as usize).min(from))
                    .map(|at| {
                        let covered = end.min(at as f32 + 1.0) - start.max(at as f32);
                        (at, covered.max(0.0) / step)
                    })
                    .collect()
            })
            .collect()
    };
    let (columns, rows) = (shares(glyph.width, to_w), shares(height, to_h));
    let mut coverage = Vec::with_capacity(to_w * to_h);
    for row in &rows {
        for column in &columns {
            let mut sum = 0.0;
            for (y, down) in row {
                for (x, across) in column {
                    let value = glyph.coverage.get(y * glyph.width + x).copied();
                    sum += f32::from(value.unwrap_or(0)) * down * across;
                }
            }
            coverage.push(sum.round().clamp(0.0, 255.0) as u8);
        }
    }
    Glyph {
        width: to_w,
        coverage,
    }
}

/// The lettering in the sizes a view uses.
#[derive(Default)]
pub struct Lettering {
    sizes: Vec<(u32, Vec<Glyph>)>,
}

impl Lettering {
    fn sized(&mut self, height: u32) -> &[Glyph] {
        let height = height.clamp(8, 200);
        let at = match self.sizes.iter().position(|(size, _)| *size == height) {
            Some(at) => at,
            None => {
                if self.sizes.len() >= MAX_SIZES {
                    self.sizes.clear();
                }
                let master = master();
                let to_h = height as usize;
                let glyphs = master
                    .glyphs
                    .iter()
                    .map(|glyph| {
                        let width = (glyph.width * to_h).div_ceil(master.height).max(1);
                        resized(glyph, master.height, width, to_h)
                    })
                    .collect();
                self.sizes.push((height, glyphs));
                self.sizes.len() - 1
            }
        };
        self.sizes.get(at).map_or(&[], |(_, glyphs)| glyphs)
    }

    /// `text` as glyphs no wider than `room`; what the lettering lacks is `?`.
    fn fitting<'a>(glyphs: &'a [Glyph], text: &str, room: u32) -> (Vec<&'a Glyph>, u32) {
        let mut width = 0usize;
        let mut out = Vec::new();
        for c in text.chars().filter(|c| !c.is_control()) {
            let index = u32::from(c).wrapping_sub(FIRST) as usize;
            let question = ('?' as u32 - FIRST) as usize;
            let Some(glyph) = glyphs.get(index).or_else(|| glyphs.get(question)) else {
                continue;
            };
            if width + glyph.width > room as usize {
                break;
            }
            width += glyph.width;
            out.push(glyph);
        }
        (out, u32::try_from(width).unwrap_or(u32::MAX))
    }

    pub fn width(&mut self, text: &str, height: u32) -> u32 {
        Self::fitting(self.sized(height), text, u32::MAX).1
    }

    /// Draw `text` (`height` tall) from its top-left corner; cut at `room`.
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        (x, y): (u32, u32),
        height: u32,
        room: u32,
        ink: Yuv,
    ) {
        let (glyphs, _) = Self::fitting(self.sized(height), text, room);
        let mut left = x;
        for glyph in glyphs {
            let columns = glyph.width.max(1);
            for (at, covered) in glyph.coverage.iter().enumerate() {
                if *covered > 0 {
                    let (dx, dy) = ((at % columns) as u32, (at / columns) as u32);
                    canvas.blend(left.saturating_add(dx), y.saturating_add(dy), ink, *covered);
                }
            }
            left = left.saturating_add(glyph.width as u32);
        }
    }

    /// Draw `text` centred on `x`, no wider than `room`.
    fn centred(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        (x, y): (u32, u32),
        height: u32,
        room: u32,
        ink: Yuv,
    ) {
        let width = self.width(text, height).min(room);
        self.draw(
            canvas,
            text,
            (x.saturating_sub(width / 2), y),
            height,
            room,
            ink,
        );
    }

    /// A camera's name in the corner of its tile, on a see-through plate.
    pub fn name(&mut self, canvas: &mut Canvas, name: &str, tile: Rect) {
        let height = (tile.height / 14).clamp(13, 34);
        // Too small to read: the picture says more than a cut-off name.
        if tile.height < 72 || tile.width < 100 {
            return;
        }
        let pad = height / 3;
        let margin = pad.max(4);
        let room = tile.width.saturating_sub((pad + margin) * 2);
        let width = self.width(name, height).min(room);
        if width == 0 {
            return;
        }
        let plate = Rect::new(
            tile.x + margin,
            tile.y + margin,
            width + pad * 2,
            height + pad / 2,
        );
        canvas.shade(plate, Yuv::from_rgb(0x0b, 0x0f, 0x17), 170);
        self.draw(
            canvas,
            name,
            (plate.x + pad, plate.y + pad / 4),
            height,
            room,
            color(INK),
        );
    }
}

/// The NeuroWatch mark, `size` pixels tall, centred on (`cx`, `cy`):
/// `resources/icons/neurowatch.svg`, drawn from its shapes so it is sharp
/// at every size. `strength` fades it (0..=1).
pub fn mark(canvas: &mut Canvas, (cx, cy): (u32, u32), size: u32, strength: f32) {
    let unit = size as f32 / 256.0;
    let half = size / 2;
    let layers = [
        (0x1b, 0x2b, 0x4b),
        (0x25, 0x63, 0xeb),
        (0x60, 0xa5, 0xfa),
        (0x0b, 0x0f, 0x17),
    ]
    .map(color);
    for y in cy.saturating_sub(half)..cy.saturating_add(half) {
        for x in cx.saturating_sub(half)..cx.saturating_add(half) {
            let dx = (x as f32 + 0.5 - cx as f32) / unit;
            let dy = (y as f32 + 0.5 - cy as f32) / unit;
            // How far outside the hexagon's edge line, and from the centre.
            let edge = dx.abs().max(dx.abs() * 0.5 + dy.abs() * 0.866_025) - 103.92;
            let centre = dx.hypot(dy);
            let outside = [edge, edge.abs() - 5.0, centre - 38.4, centre - 15.6];
            for (away, layer) in outside.into_iter().zip(layers) {
                let covered = alpha((0.5 - away * unit).clamp(0.0, 1.0) * strength);
                if covered > 0 {
                    canvas.blend(x, y, layer, covered);
                }
            }
        }
    }
}

/// A camera without a picture: a calm tile with the mark and why.
pub fn no_picture(canvas: &mut Canvas, letters: &mut Lettering, tile: Rect, text: &str) {
    canvas.fill(tile, Yuv::PLACEHOLDER);
    let size = (tile.height / 4).min(tile.width / 4).min(120);
    let middle = tile.x + tile.width / 2;
    let centre = tile.y + tile.height / 2;
    if size < 14 {
        return;
    }
    mark(
        canvas,
        (middle, centre.saturating_sub(size / 4)),
        size,
        0.55,
    );
    let height = (tile.height / 16).clamp(12, 28);
    if tile.height >= 72 {
        letters.centred(
            canvas,
            text,
            (middle, centre + size / 2),
            height,
            tile.width.saturating_sub(8),
            color(MUTED),
        );
    }
}

/// The screen of a view with no camera to show: the mark sending out quiet
/// rings (so it is plainly alive), the view's name and what it waits for.
#[derive(Default)]
pub struct Slate {
    /// The still part, made once per text and size.
    still: Option<(&'static str, Canvas)>,
}

impl Slate {
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        letters: &mut Lettering,
        title: &str,
        text: &'static str,
        elapsed: Duration,
    ) {
        let (width, height) = (canvas.width(), canvas.height());
        let centre = (width / 2, height * 2 / 5);
        let size = (height / 4).max(16);
        let fits = |(of, still): &(&str, Canvas)| {
            *of == text && (still.width(), still.height()) == (width, height)
        };
        if !self.still.as_ref().is_some_and(fits) {
            let mut still = Canvas::new(width, height);
            still.gradient(
                Yuv::from_rgb(0x0b, 0x12, 0x22),
                Yuv::from_rgb(0x06, 0x09, 0x10),
            );
            mark(&mut still, centre, size, 1.0);
            let room = width.saturating_sub(16);
            let below = centre.1 + size * 9 / 10;
            letters.centred(
                &mut still,
                title,
                (centre.0, below),
                (height / 14).max(14),
                room,
                color(INK),
            );
            letters.centred(
                &mut still,
                text,
                (centre.0, below + height / 11),
                (height / 26).max(11),
                room,
                color(MUTED),
            );
            self.still = Some((text, still));
        }
        if let Some((_, still)) = &self.still {
            canvas.blit(&still.image(), Rect::new(0, 0, width, height));
        }
        let (from, to) = (size as f32 * 0.56, size as f32 * 0.88);
        let turn = elapsed.as_millis() % RING.as_millis().max(1);
        let turn = turn as f32 / RING.as_millis().max(1) as f32;
        let ink = color(ACCENT);
        let reach = to.ceil() as u32 + 2;
        let rings = [turn, (turn + 0.5).fract()].map(|out| {
            let shown = (out * 6.0).min(1.0) * (1.0 - out);
            (from + (to - from) * out, shown * 0.7)
        });
        let thick = (height as f32 / 480.0).max(0.8);
        for y in centre.1.saturating_sub(reach)..centre.1 + reach {
            for x in centre.0.saturating_sub(reach)..centre.0 + reach {
                let dx = x as f32 + 0.5 - centre.0 as f32;
                let dy = y as f32 + 0.5 - centre.1 as f32;
                let away = dx.hypot(dy);
                for (radius, shown) in rings {
                    let covered = (thick + 0.5 - (away - radius).abs()).clamp(0.0, 1.0);
                    if covered > 0.0 {
                        canvas.blend(x, y, ink, alpha(covered * shown));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_starts_and_ends_where_it_should_and_never_goes_back() {
        assert_eq!((ease(0.0), ease(1.0)), (0.0, 1.0));
        assert_eq!((ease(-1.0), ease(9.0)), (0.0, 1.0));
        let steps: Vec<f32> = (0..=20).map(|i| ease(i as f32 / 20.0)).collect();
        assert!(steps.windows(2).all(|pair| pair[0] <= pair[1]), "{steps:?}");
    }

    #[test]
    fn lettering_is_smooth_fits_its_room_and_keeps_few_sizes() {
        let mut letters = Lettering::default();
        let mut canvas = Canvas::new(400, 80);
        letters.draw(&mut canvas, "Yard \u{1F600}", (4, 4), 40, 390, Yuv::WHITE);
        let shades: std::collections::HashSet<u8> = (0..400)
            .flat_map(|x| (0..80).map(move |y| (x, y)))
            .filter_map(|(x, y)| canvas.pixel(x, y).map(|pixel| pixel.y))
            .collect();
        assert!(shades.contains(&235) && shades.len() > 8, "soft edges");
        assert!(letters.width("Front door", 30) > letters.width("Front", 30));
        let mut narrow = Canvas::new(400, 80);
        letters.draw(&mut narrow, "WWWWWWWW", (0, 0), 40, 100, Yuv::WHITE);
        assert!((102..400).all(|x| (0..80).all(|y| narrow.pixel(x, y).unwrap().y == 16)));
        for height in 0..100 {
            letters.width("a", height);
        }
        assert!(letters.sizes.len() <= MAX_SIZES);
    }

    #[test]
    fn the_empty_screen_shows_the_mark_and_moves() {
        let (mut slate, mut letters) = (Slate::default(), Lettering::default());
        for (width, height) in [(640, 360), (1280, 720), (16, 16)] {
            let mut canvas = Canvas::new(width, height);
            let mut at = |ms| {
                slate.draw(
                    &mut canvas,
                    &mut letters,
                    "Motion View",
                    "All quiet",
                    Duration::from_millis(ms),
                );
                canvas.clone()
            };
            let (first, second) = (at(500), at(1500));
            if height > 16 {
                assert_ne!(first, second, "the rings travel");
                let iris = first.pixel(width / 2 + height / 40, height * 2 / 5);
                let blue = color((0x60, 0xa5, 0xfa));
                assert!(iris.unwrap().y.abs_diff(blue.y) < 12, "{iris:?}");
            }
        }
    }
}
