//! The picture a composite view encodes: an I420 canvas the cameras'
//! pictures are scaled onto, with their names drawn in the built-in 5 × 7
//! font ([`crate::export::watermark::font`]: no font files, no text
//! plugin).
//!
//! Everything is clipped to the canvas: a rectangle partly or wholly
//! outside it draws what is inside, and nothing here can panic or index out
//! of bounds, whatever it is given.

use crate::export::watermark::font;

use super::super::layout::{even, Rect};

/// A colour as BT.601 limited-range Y′CbCr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Yuv {
    pub y: u8,
    pub u: u8,
    pub v: u8,
}

impl Yuv {
    pub const BLACK: Yuv = Yuv {
        y: 16,
        u: 128,
        v: 128,
    };
    pub const WHITE: Yuv = Yuv {
        y: 235,
        u: 128,
        v: 128,
    };
    /// The canvas behind the tiles.
    pub const BACKGROUND: Yuv = Yuv {
        y: 24,
        u: 130,
        v: 126,
    };
    /// A tile whose camera has no picture yet.
    pub const PLACEHOLDER: Yuv = Yuv {
        y: 48,
        u: 132,
        v: 124,
    };
    /// Behind a label's text.
    pub const LABEL: Yuv = Yuv {
        y: 20,
        u: 128,
        v: 128,
    };

    /// `r`, `g`, `b` (full range) as Y′CbCr.
    pub fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
        let clamp = |value: i32| u8::try_from(value.clamp(0, 255)).unwrap_or(0);
        Yuv {
            y: clamp(((66 * r + 129 * g + 25 * b + 128) >> 8) + 16),
            u: clamp(((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128),
            v: clamp(((112 * r - 94 * g - 18 * b + 128) >> 8) + 128),
        }
    }
}

/// How a picture's colour is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Three planes: Y, U, V (each colour plane half size both ways).
    I420,
    /// Two planes: Y, then U and V interleaved (half size both ways).
    Nv12,
}

/// A picture to draw, as its planes and their strides (bytes a row).
/// For NV12 the third plane is unused.
#[derive(Debug, Clone, Copy)]
pub struct Image<'a> {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub planes: [&'a [u8]; 3],
    pub strides: [usize; 3],
}

/// Largest font pixel a label is drawn with, in canvas pixels.
pub const MAX_LABEL_SCALE: u32 = 16;

/// Usize of a `u32` (always fits on the platforms built for).
fn us(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// The first `count` bytes of `data` from `start`, if there.
fn span(data: &[u8], start: usize, count: usize) -> Option<&[u8]> {
    data.get(start..start.checked_add(count)?)
}

/// For each of `out` columns (or rows), the source column it shows when
/// `source` columns are stretched over `out`.
fn sample_map(out: u32, source: u32) -> Vec<usize> {
    let (out, source) = (u64::from(out), u64::from(source));
    (0..out)
        .map(|i| {
            let at = (i * source).checked_div(out).unwrap_or(0);
            usize::try_from(at.min(source.saturating_sub(1))).unwrap_or(0)
        })
        .collect()
}

/// An I420 picture, planes packed (strides are the widths).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Canvas {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl Canvas {
    /// A black canvas; the size is rounded down to even, at least 2 × 2.
    pub fn new(width: u32, height: u32) -> Self {
        let width = even(width).max(2);
        let height = even(height).max(2);
        let luma = us(width).saturating_mul(us(height));
        let mut canvas = Self {
            width,
            height,
            data: vec![0; luma.saturating_add(luma / 2)],
        };
        canvas.clear(Yuv::BLACK);
        canvas
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The whole picture, Y then U then V.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    fn luma_len(&self) -> usize {
        us(self.width).saturating_mul(us(self.height))
    }

    fn chroma_width(&self) -> usize {
        us(self.width / 2)
    }

    fn chroma_len(&self) -> usize {
        self.chroma_width().saturating_mul(us(self.height / 2))
    }

    /// The canvas as an [`Image`] (to draw it, scaled, onto another).
    pub fn image(&self) -> Image<'_> {
        let luma = self.luma_len();
        let chroma = self.chroma_len();
        let y = self.data.get(..luma).unwrap_or_default();
        let u = span(&self.data, luma, chroma).unwrap_or_default();
        let v = span(&self.data, luma.saturating_add(chroma), chroma).unwrap_or_default();
        Image {
            format: PixelFormat::I420,
            width: self.width,
            height: self.height,
            planes: [y, u, v],
            strides: [us(self.width), self.chroma_width(), self.chroma_width()],
        }
    }

    /// The colour at (`x`, `y`), if inside.
    pub fn pixel(&self, x: u32, y: u32) -> Option<Yuv> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let luma = self.luma_len();
        let chroma = self.chroma_len();
        let c = us(y / 2) * self.chroma_width() + us(x / 2);
        Some(Yuv {
            y: *self.data.get(us(y) * us(self.width) + us(x))?,
            u: *self.data.get(luma + c)?,
            v: *self.data.get(luma + chroma + c)?,
        })
    }

    /// Paint everything `color`.
    pub fn clear(&mut self, color: Yuv) {
        let (luma, chroma) = (self.luma_len(), self.chroma_len());
        let len = self.data.len();
        let (y, rest) = self.data.split_at_mut(luma.min(len));
        y.fill(color.y);
        let (u, v) = rest.split_at_mut(chroma.min(rest.len()));
        u.fill(color.u);
        v.fill(color.v);
    }

    /// `rect` clipped to the canvas: (x0, y0, x1, y1), `None` if nothing
    /// of it is inside.
    fn clip(&self, rect: Rect) -> Option<(u32, u32, u32, u32)> {
        let x0 = rect.x.min(self.width);
        let y0 = rect.y.min(self.height);
        let x1 = rect.right().min(self.width);
        let y1 = rect.bottom().min(self.height);
        (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
    }

    /// Paint `rect` (clipped) `color`.
    pub fn fill(&mut self, rect: Rect, color: Yuv) {
        let Some((x0, y0, x1, y1)) = self.clip(rect) else {
            return;
        };
        let width = us(self.width);
        for row in y0..y1 {
            let start = us(row) * width;
            if let Some(line) = self.data.get_mut(start + us(x0)..start + us(x1)) {
                line.fill(color.y);
            }
        }
        let (luma, chroma, cw) = (self.luma_len(), self.chroma_len(), self.chroma_width());
        let (cx0, cx1) = (us(x0 / 2), us(x1.div_ceil(2)).min(cw));
        for crow in us(y0 / 2)..us(y1.div_ceil(2)).min(us(self.height / 2)) {
            let start = crow * cw;
            for (offset, value) in [(luma, color.u), (luma + chroma, color.v)] {
                if let Some(line) = self
                    .data
                    .get_mut(offset + start + cx0..offset + start + cx1)
                {
                    line.fill(value);
                }
            }
        }
    }

    /// Draw `image` scaled into `dst` (nearest neighbour; clipped to the
    /// canvas). An image whose planes are shorter than its size says draws
    /// the rows it has. One already at its size is copied a row at a time.
    pub fn blit(&mut self, image: &Image<'_>, dst: Rect) {
        if image.width == 0 || image.height == 0 || dst.is_empty() {
            return;
        }
        let Some((x0, y0, x1, y1)) = self.clip(dst) else {
            return;
        };
        // Which source column and row each destination one shows, over the
        // whole destination (clipping must not change the scale).
        let xs = sample_map(dst.width, image.width);
        let ys = sample_map(dst.height, image.height);
        let width = us(self.width);
        let src_w = us(image.width);
        let [y_plane, second, third] = image.planes;
        let [y_stride, second_stride, third_stride] = image.strides;

        let same = dst.width == image.width && dst.height == image.height;

        // Luma.
        let (cols_from, cols_to) = (us(x0 - dst.x), us(x1 - dst.x));
        let col_map = xs.get(cols_from..cols_to).unwrap_or_default();
        for row in y0..y1 {
            let Some(&sy) = ys.get(us(row - dst.y)) else {
                continue;
            };
            let Some(source) = span(y_plane, sy.saturating_mul(y_stride), src_w) else {
                continue;
            };
            let start = us(row) * width;
            let Some(line) = self.data.get_mut(start + us(x0)..start + us(x1)) else {
                continue;
            };
            if same {
                if let Some(columns) = source.get(cols_from..cols_to) {
                    line.copy_from_slice(columns);
                    continue;
                }
            }
            for (out, sx) in line.iter_mut().zip(col_map) {
                if let Some(value) = source.get(*sx) {
                    *out = *value;
                }
            }
        }

        // Colour: each canvas colour sample shows the source one under its
        // top-left luma pixel.
        let (luma, chroma, cw) = (self.luma_len(), self.chroma_len(), self.chroma_width());
        let src_cw = us(image.width.div_ceil(2));
        let cx0 = x0 / 2;
        let cx1 = x1.div_ceil(2).min(self.width / 2);
        for crow in y0 / 2..y1.div_ceil(2).min(self.height / 2) {
            let row = (crow * 2).max(dst.y);
            let Some(&sy) = ys.get(us(row.saturating_sub(dst.y))) else {
                continue;
            };
            let src_row = sy / 2;
            if same && image.format == PixelFormat::I420 && dst.x.is_multiple_of(2) {
                let from = us(cx0 - dst.x / 2);
                let count = us(cx1.saturating_sub(cx0));
                let at = us(crow) * cw + us(cx0);
                let copied = [
                    (second, second_stride, luma),
                    (third, third_stride, luma + chroma),
                ]
                .into_iter()
                .all(|(plane, stride, base)| {
                    let source = span(plane, src_row.saturating_mul(stride) + from, count);
                    let out = self.data.get_mut(base + at..base + at + count);
                    match (source, out) {
                        (Some(source), Some(out)) => {
                            out.copy_from_slice(source);
                            true
                        }
                        _ => false,
                    }
                });
                if copied {
                    continue;
                }
            }
            for ccol in cx0..cx1 {
                let col = (ccol * 2).max(dst.x);
                let Some(&sx) = xs.get(us(col.saturating_sub(dst.x))) else {
                    continue;
                };
                let src_col = sx / 2;
                let (u, v) = match image.format {
                    PixelFormat::I420 => (
                        span(second, src_row.saturating_mul(second_stride), src_cw)
                            .and_then(|line| line.get(src_col)),
                        span(third, src_row.saturating_mul(third_stride), src_cw)
                            .and_then(|line| line.get(src_col)),
                    ),
                    PixelFormat::Nv12 => {
                        let line = span(
                            second,
                            src_row.saturating_mul(second_stride),
                            src_cw.saturating_mul(2),
                        );
                        (
                            line.and_then(|line| line.get(src_col * 2)),
                            line.and_then(|line| line.get(src_col * 2 + 1)),
                        )
                    }
                };
                let at = us(crow) * cw + us(ccol);
                if let (Some(u), Some(v)) = (u, v) {
                    if let Some(out) = self.data.get_mut(luma + at) {
                        *out = *u;
                    }
                    if let Some(out) = self.data.get_mut(luma + chroma + at) {
                        *out = *v;
                    }
                }
            }
        }
    }

    /// Light one luma pixel (text is drawn on the luma plane only, on a
    /// neutral box).
    fn light(&mut self, x: u32, y: u32, value: u8) {
        if x < self.width && y < self.height {
            if let Some(out) = self.data.get_mut(us(y) * us(self.width) + us(x)) {
                *out = value;
            }
        }
    }

    /// Draw `text` with its top-left corner at (`x`, `y`), each font pixel
    /// `scale` × `scale`, white on a dark box, no wider than `max_width`.
    /// Characters the font lacks are drawn as `?`; `scale` is at most
    /// [`MAX_LABEL_SCALE`]. Returns the box drawn.
    pub fn label(&mut self, text: &str, x: u32, y: u32, scale: u32, max_width: u32) -> Rect {
        let scale = scale.clamp(1, MAX_LABEL_SCALE);
        let pad = scale.saturating_mul(2);
        let advance = (font::WIDTH + 1).saturating_mul(scale);
        let room = max_width.saturating_sub(pad.saturating_mul(2));
        let fits = us(room / advance.max(1));
        let shown: Vec<char> = text
            .chars()
            .filter(|c| !c.is_control())
            .take(fits)
            .collect();
        if shown.is_empty() {
            return Rect::new(x, y, 0, 0);
        }
        let count = u32::try_from(shown.len()).unwrap_or(u32::MAX);
        let text_w = advance.saturating_mul(count).saturating_sub(scale);
        let text_h = font::HEIGHT.saturating_mul(scale);
        let boxed = Rect::new(
            even(x),
            even(y),
            even(
                text_w
                    .saturating_add(pad.saturating_mul(2))
                    .saturating_add(1),
            ),
            even(
                text_h
                    .saturating_add(pad.saturating_mul(2))
                    .saturating_add(1),
            ),
        );
        self.fill(boxed, Yuv::LABEL);
        let left = boxed.x.saturating_add(pad);
        let top = boxed.y.saturating_add(pad);
        for (index, c) in shown.into_iter().enumerate() {
            let cx = left.saturating_add(advance.saturating_mul(u32::try_from(index).unwrap_or(0)));
            for fy in 0..font::HEIGHT {
                for fx in 0..font::WIDTH {
                    if !font::lit(c, fx, fy) {
                        continue;
                    }
                    for dy in 0..scale {
                        for dx in 0..scale {
                            self.light(
                                cx.saturating_add(fx.saturating_mul(scale).saturating_add(dx)),
                                top.saturating_add(fy.saturating_mul(scale).saturating_add(dy)),
                                Yuv::WHITE.y,
                            );
                        }
                    }
                }
            }
        }
        boxed
    }

    /// Draw `text` centred in `rect`, as [`Canvas::label`].
    pub fn label_centred(&mut self, text: &str, rect: Rect, scale: u32) -> Rect {
        let scale = scale.clamp(1, MAX_LABEL_SCALE);
        let advance = (font::WIDTH + 1).saturating_mul(scale);
        let count =
            u32::try_from(text.chars().filter(|c| !c.is_control()).count()).unwrap_or(u32::MAX);
        let width = advance
            .saturating_mul(count)
            .saturating_add(scale.saturating_mul(4))
            .min(rect.width);
        let height = font::HEIGHT
            .saturating_mul(scale)
            .saturating_add(scale.saturating_mul(4));
        let x = rect.x.saturating_add(rect.width.saturating_sub(width) / 2);
        let y = rect
            .y
            .saturating_add(rect.height.saturating_sub(height) / 2);
        self.label(text, x, y, scale, rect.width)
    }
}

/// The label scale for a tile `height` pixels tall: 1 for small tiles, up
/// to 4 for a single camera on a large canvas.
pub fn label_scale(height: u32) -> u32 {
    (height / 180).clamp(1, 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `width` × `height` NV12 picture of one colour.
    fn nv12(width: u32, height: u32, color: Yuv) -> (Vec<u8>, Vec<u8>) {
        let y = vec![color.y; (width * height) as usize];
        let mut uv = Vec::new();
        for _ in 0..(width.div_ceil(2) * height.div_ceil(2)) {
            uv.push(color.u);
            uv.push(color.v);
        }
        (y, uv)
    }

    #[test]
    fn a_picture_at_its_size_is_copied_exactly_wherever_it_lands() {
        let mut source = Canvas::new(8, 6);
        for (at, value) in source.data.iter_mut().enumerate() {
            *value = u8::try_from(at).unwrap();
        }
        // Inside, and over the right and bottom edges.
        for (x, y) in [(2, 2), (12, 8)] {
            let mut canvas = Canvas::new(16, 12);
            canvas.blit(&source.image(), Rect::new(x, y, 8, 6));
            for (row, col) in (0..6).flat_map(|row| (0..8).map(move |col| (row, col))) {
                if let Some(pixel) = canvas.pixel(x + col, y + row) {
                    assert_eq!(Some(pixel), source.pixel(col, row), "{x},{y}: {col},{row}");
                }
            }
            assert_eq!(canvas.pixel(0, 0), Some(Yuv::BLACK));
        }
    }

    #[test]
    fn colours_convert_from_rgb() {
        assert_eq!(Yuv::from_rgb(0, 0, 0), Yuv::BLACK);
        assert_eq!(Yuv::from_rgb(255, 255, 255), Yuv::WHITE);
        let red = Yuv::from_rgb(255, 0, 0);
        assert_eq!((red.y, red.u, red.v), (82, 90, 240));
    }

    #[test]
    fn a_new_canvas_is_black_and_even() {
        let canvas = Canvas::new(101, 51);
        assert_eq!((canvas.width(), canvas.height()), (100, 50));
        assert_eq!(canvas.bytes().len(), 100 * 50 * 3 / 2);
        assert_eq!(canvas.pixel(0, 0), Some(Yuv::BLACK));
        assert_eq!(canvas.pixel(99, 49), Some(Yuv::BLACK));
        assert_eq!(canvas.pixel(100, 0), None);
        let tiny = Canvas::new(0, 1);
        assert_eq!((tiny.width(), tiny.height()), (2, 2));
    }

    #[test]
    fn an_nv12_picture_lands_scaled_where_it_is_put() {
        let mut canvas = Canvas::new(64, 32);
        canvas.clear(Yuv::BACKGROUND);
        let orange = Yuv::from_rgb(255, 128, 0);
        let (y, uv) = nv12(8, 4, orange);
        let image = Image {
            format: PixelFormat::Nv12,
            width: 8,
            height: 4,
            planes: [&y, &uv, &[]],
            strides: [8, 8, 0],
        };
        let dst = Rect::new(16, 8, 32, 16);
        canvas.blit(&image, dst);
        for (x, y) in [(16, 8), (47, 23), (30, 15), (17, 9)] {
            assert_eq!(canvas.pixel(x, y), Some(orange), "({x}, {y}) inside");
        }
        for (x, y) in [(15, 8), (48, 23), (16, 7), (47, 24), (0, 0)] {
            assert_eq!(
                canvas.pixel(x, y),
                Some(Yuv::BACKGROUND),
                "({x}, {y}) outside"
            );
        }
    }

    #[test]
    fn the_scale_picks_the_right_source_pixels() {
        // A 2 × 2 I420 picture: left column dark, right column light;
        // scaled to 8 × 4, the left half is dark, the right half light.
        let y = [10u8, 200, 10, 200];
        let (u, v) = ([100u8], [150u8]);
        let image = Image {
            format: PixelFormat::I420,
            width: 2,
            height: 2,
            planes: [&y, &u, &v],
            strides: [2, 1, 1],
        };
        let mut canvas = Canvas::new(8, 4);
        canvas.blit(&image, Rect::new(0, 0, 8, 4));
        for x in 0..8 {
            let want = if x < 4 { 10 } else { 200 };
            assert_eq!(canvas.pixel(x, 0).unwrap().y, want, "column {x}");
            assert_eq!(canvas.pixel(x, 3).unwrap().y, want, "column {x}");
        }
        assert_eq!(canvas.pixel(5, 2).unwrap().u, 100);
        assert_eq!(canvas.pixel(5, 2).unwrap().v, 150);
        // Padded strides are followed.
        let padded_y = [10u8, 200, 0, 0, 10, 200, 0, 0];
        let padded = Image {
            planes: [&padded_y, &u, &v],
            strides: [4, 1, 1],
            ..image
        };
        let mut again = Canvas::new(8, 4);
        again.blit(&padded, Rect::new(0, 0, 8, 4));
        assert_eq!(again, canvas);
    }

    #[test]
    fn a_canvas_draws_another_canvas() {
        let mut small = Canvas::new(4, 4);
        let green = Yuv::from_rgb(0, 255, 0);
        small.clear(green);
        let mut big = Canvas::new(16, 16);
        big.blit(&small.image(), Rect::new(4, 4, 8, 8));
        assert_eq!(big.pixel(4, 4), Some(green));
        assert_eq!(big.pixel(11, 11), Some(green));
        assert_eq!(big.pixel(12, 12), Some(Yuv::BLACK));
    }

    #[test]
    fn rectangles_outside_are_clipped_not_a_panic() {
        let mut canvas = Canvas::new(32, 32);
        let white = Yuv::WHITE;
        canvas.fill(Rect::new(24, 24, 100, 100), white);
        assert_eq!(canvas.pixel(31, 31), Some(white));
        assert_eq!(canvas.pixel(23, 23), Some(Yuv::BLACK));
        canvas.fill(Rect::new(1000, 1000, 10, 10), white);
        canvas.fill(Rect::new(u32::MAX - 1, 0, u32::MAX, u32::MAX), white);
        let (y, uv) = nv12(4, 4, white);
        let image = Image {
            format: PixelFormat::Nv12,
            width: 4,
            height: 4,
            planes: [&y, &uv, &[]],
            strides: [4, 4, 0],
        };
        canvas.blit(&image, Rect::new(30, 30, 64, 64));
        canvas.blit(&image, Rect::new(u32::MAX - 4, u32::MAX - 4, 8, 8));
        canvas.blit(&image, Rect::new(0, 0, 0, 10));
        // An image that claims more than it holds draws what it has.
        let short = Image {
            width: 400,
            height: 400,
            ..image
        };
        canvas.blit(&short, Rect::new(0, 0, 32, 32));
        let empty = Image {
            planes: [&[], &[], &[]],
            ..image
        };
        canvas.blit(&empty, Rect::new(0, 0, 32, 32));
        assert_eq!(canvas.bytes().len(), 32 * 32 * 3 / 2);
    }

    #[test]
    fn a_label_lights_pixels_inside_its_box() {
        let mut canvas = Canvas::new(200, 60);
        canvas.clear(Yuv::BACKGROUND);
        let boxed = canvas.label("Gate 1", 10, 10, 2, 200);
        assert!(boxed.width > 0 && boxed.height > 0);
        assert!(boxed.right() <= 200 && boxed.bottom() <= 60);
        let mut lit = 0;
        let mut dark = 0;
        for y in 0..60 {
            for x in 0..200 {
                let pixel = canvas.pixel(x, y).unwrap();
                let inside =
                    x >= boxed.x && x < boxed.right() && y >= boxed.y && y < boxed.bottom();
                if pixel.y == Yuv::WHITE.y {
                    assert!(inside, "text outside its box at ({x}, {y})");
                    lit += 1;
                } else if inside {
                    assert_eq!(pixel.y, Yuv::LABEL.y);
                    dark += 1;
                } else {
                    assert_eq!(pixel, Yuv::BACKGROUND);
                }
            }
        }
        assert!(lit > 40, "{lit} lit");
        assert!(dark > lit);
    }

    #[test]
    fn labels_are_safe_with_any_text_and_any_place() {
        let mut canvas = Canvas::new(64, 32);
        // Not ASCII: drawn as question marks.
        let boxed = canvas.label("Café 門", 0, 0, 1, 64);
        assert!(boxed.width > 0);
        let mut question = Canvas::new(64, 32);
        question.label("Caf? ?", 0, 0, 1, 64);
        assert_eq!(canvas, question);
        // Too long: cut to fit.
        let long = canvas.label(&"x".repeat(500), 0, 0, 1, 64);
        assert!(long.right() <= 64);
        // Off the canvas, huge scales, nothing to show: no panic.
        canvas.label("far away", u32::MAX - 3, u32::MAX - 3, 3, u32::MAX);
        canvas.label("huge", 0, 0, u32::MAX, u32::MAX);
        assert_eq!(canvas.label("", 0, 0, 1, 64).width, 0);
        assert_eq!(canvas.label("abc", 0, 0, 1, 0).width, 0);
        assert_eq!(canvas.label("\n\t", 0, 0, 1, 64).width, 0);
        let centred = canvas.label_centred("Motion View - no activity", Rect::new(0, 0, 64, 32), 1);
        assert!(centred.right() <= 64);
    }

    #[test]
    fn the_label_scale_follows_the_tile_size() {
        assert_eq!(label_scale(0), 1);
        assert_eq!(label_scale(240), 1);
        assert_eq!(label_scale(360), 2);
        assert_eq!(label_scale(720), 4);
        assert_eq!(label_scale(4320), 4);
    }
}
