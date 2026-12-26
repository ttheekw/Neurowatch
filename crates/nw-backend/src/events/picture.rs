//! An event's saved picture made from its decoded frame: the whole picture
//! (as always), with the event's box drawn, or cropped to the object with a
//! margin (Settings → Recording → Event pictures, `events.draw_box` and
//! `events.crop_to_object`).
//!
//! The frame is the one the snapshot service decoded, so a camera's privacy
//! masks are already in it (only its masked connection gives pictures):
//! drawing and cropping only ever use those pixels.
//!
//! Every saved event picture says what it shows in a JPEG comment ([`Note`]):
//! the shape of the camera picture in it, the part of the camera picture it
//! shows when cropped, and whether the box is drawn. A viewer that outlines
//! the event's box over the picture uses it to put the box in the right
//! place, or to leave it out when the picture has it already.
use image::{Rgb, RgbImage};

/// Saved event pictures are this size, the camera picture centred between
/// black bars when its shape is not 16:9.
pub const WIDTH: u32 = 640;
pub const HEIGHT: u32 = 360;
/// Space around the object when cropping, on each side, as a share of the
/// object's width and height.
pub const CROP_MARGIN: f32 = 0.25;
/// A crop is never less tall than this share of the camera picture: a small
/// or far object is shown at most about four times as large, with what is
/// around it, rather than as a blur.
pub const MIN_CROP_HEIGHT: f32 = 0.25;
/// The drawn box's colour: the events' activity colour (orange), with a
/// dark edge so it shows on light and orange scenes alike.
const BOX_COLOUR: Rgb<u8> = Rgb([249, 115, 22]);
const EDGE_COLOUR: Rgb<u8> = Rgb([0, 0, 0]);
/// JPEG qualities tried in turn until the picture fits its size limit.
const QUALITIES: [u8; 4] = [80, 70, 55, 40];
/// Starts every [`Note`]; other comments are not read.
const NOTE_PREFIX: &str = "NeuroWatch event picture";

/// How event pictures are made (`events` settings). Both off by default: the
/// whole picture, as before.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    /// Draw the event's box on the picture.
    pub draw_box: bool,
    /// Crop the picture to the object, with a margin.
    pub crop: bool,
}

impl Style {
    pub fn of(config: &crate::config::EventsConfig) -> Self {
        Self {
            draw_box: config.draw_box,
            crop: config.crop_to_object,
        }
    }

    /// The whole picture with nothing drawn: made as it always was.
    pub fn plain(self) -> bool {
        !self.draw_box && !self.crop
    }
}

/// What a saved event picture shows (its JPEG comment).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Note {
    /// The shape (width / height) of the camera picture as shown in it.
    pub aspect: Option<f64>,
    /// The part of the camera picture shown, normalised `[x, y, width,
    /// height]`; `None`: all of it.
    pub region: Option<[f32; 4]>,
    /// The event's box is drawn on it.
    pub boxed: bool,
    /// The event's box is of another moment than this picture: not to be
    /// outlined on it.
    pub box_elsewhere: bool,
}

impl Note {
    /// `NeuroWatch event picture; aspect=1.7778; region=0.1000,0.2000,0.3000,0.4000; box=drawn`
    /// (only the parts it has).
    pub fn text(&self) -> String {
        let mut text = NOTE_PREFIX.to_owned();
        if let Some(aspect) = self.aspect.filter(|a| a.is_finite() && *a > 0.0) {
            text.push_str(&format!("; aspect={aspect:.4}"));
        }
        if let Some([x, y, w, h]) = self.region {
            text.push_str(&format!("; region={x:.4},{y:.4},{w:.4},{h:.4}"));
        }
        if self.boxed {
            text.push_str("; box=drawn");
        } else if self.box_elsewhere {
            text.push_str("; box=elsewhere");
        }
        text
    }

    /// The note `text` gives, or `None` when it is not one. Parts that do
    /// not read are left out.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split(';').map(str::trim);
        if parts.next()? != NOTE_PREFIX {
            return None;
        }
        let mut note = Self::default();
        for part in parts {
            match part.split_once('=') {
                Some(("aspect", value)) => {
                    note.aspect = value
                        .parse::<f64>()
                        .ok()
                        .filter(|a| a.is_finite() && *a > 0.0);
                }
                Some(("region", value)) => {
                    let values: Vec<f32> =
                        value.split(',').filter_map(|v| v.parse().ok()).collect();
                    note.region = <[f32; 4]>::try_from(values)
                        .ok()
                        .filter(|rect| usable_rect(*rect));
                }
                Some(("box", "drawn")) => note.boxed = true,
                Some(("box", "elsewhere")) => note.box_elsewhere = true,
                _ => {}
            }
        }
        Some(note)
    }
}

/// A normalised `[x, y, width, height]` inside the picture, of some size.
fn usable_rect(rect: [f32; 4]) -> bool {
    rect.iter()
        .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
        && rect[2] > 0.0
        && rect[3] > 0.0
        && rect[0] + rect[2] <= 1.0 + 1e-3
        && rect[1] + rect[3] <= 1.0 + 1e-3
}

/// `jpeg` with `note` as a comment right after its start; unchanged when
/// it is not a JPEG or would grow past `max_bytes`.
pub fn with_note(jpeg: Vec<u8>, note: &Note, max_bytes: usize) -> Vec<u8> {
    let text = note.text();
    let length = text.len() + 2;
    if !jpeg.starts_with(&[0xFF, 0xD8]) || jpeg.len() + length + 2 > max_bytes {
        return jpeg;
    }
    let (Ok(length), Some(rest)) = (u16::try_from(length), jpeg.get(2..)) else {
        return jpeg;
    };
    let mut out = Vec::with_capacity(jpeg.len() + usize::from(length) + 2);
    out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xFE]);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out.extend_from_slice(rest);
    out
}

/// The [`Note`] in `jpeg`'s comments (read up to its image data), if any.
pub fn note_of(jpeg: &[u8]) -> Option<Note> {
    if !jpeg.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut at = 2;
    loop {
        let &[0xFF, marker, high, low] = jpeg.get(at..at + 4)? else {
            return None;
        };
        // Start of scan or end of image: no more headers.
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([high, low]));
        let body = jpeg.get(at + 4..(at + 2 + length).max(at + 4))?;
        if length < 2 {
            return None;
        }
        if marker == 0xFE {
            if let Some(note) = Note::parse(&String::from_utf8_lossy(body)) {
                return Some(note);
            }
        }
        at += 2 + length;
    }
}

/// The part of a picture of shape `aspect` (width / height) to crop for an
/// object in `rect` (both normalised): the object with [`CROP_MARGIN`]
/// around it, at least [`MIN_CROP_HEIGHT`] tall, widened towards 16:9 as far
/// as the picture allows, centred on the object and moved inside the
/// picture. `None` when that is the whole picture.
pub fn crop_region(rect: [f32; 4], aspect: f64) -> Option<[f32; 4]> {
    if !usable_rect(rect) || !aspect.is_finite() || aspect <= 0.0 {
        return None;
    }
    let aspect = aspect as f32;
    let output = WIDTH as f32 / HEIGHT as f32;
    // In units of the picture's height: it is `aspect` wide and 1 tall.
    let [x, y, w, h] = rect;
    let (centre_x, centre_y) = ((x + w / 2.0) * aspect, y + h / 2.0);
    let mut width = w * aspect * (1.0 + 2.0 * CROP_MARGIN);
    let mut height = (h * (1.0 + 2.0 * CROP_MARGIN)).max(MIN_CROP_HEIGHT);
    if width / height < output {
        width = (height * output).min(aspect.max(width));
    } else {
        height = (width / output).min(1.0f32.max(height));
    }
    width = width.min(aspect);
    height = height.min(1.0);
    if width >= aspect * 0.999 && height >= 0.999 {
        return None;
    }
    let left = (centre_x - width / 2.0).clamp(0.0, aspect - width);
    let top = (centre_y - height / 2.0).clamp(0.0, 1.0 - height);
    Some([left / aspect, top, width / aspect, height])
}

/// The saved picture of an event from its decoded `frame` (square pixels,
/// the whole camera picture), its object in `rect` (normalised, of this
/// very frame), made as `style` says, and what it shows. Without a box,
/// neither drawn nor cropped: the whole picture. Fits in `max_bytes`.
pub fn render(
    frame: &RgbImage,
    rect: Option<[f32; 4]>,
    style: Style,
    max_bytes: usize,
) -> Result<(Vec<u8>, Note), String> {
    render_noting(frame, rect, false, style, max_bytes)
}

/// [`render`], its note saying `box_elsewhere` (see [`Note::box_elsewhere`]).
pub fn render_noting(
    frame: &RgbImage,
    rect: Option<[f32; 4]>,
    box_elsewhere: bool,
    style: Style,
    max_bytes: usize,
) -> Result<(Vec<u8>, Note), String> {
    let (frame_width, frame_height) = frame.dimensions();
    if frame_width == 0 || frame_height == 0 {
        return Err("the event picture is empty".into());
    }
    let rect = rect.filter(|rect| usable_rect(*rect));
    let aspect = f64::from(frame_width) / f64::from(frame_height);
    let region = match rect {
        Some(rect) if style.crop => crop_region(rect, aspect),
        _ => None,
    };
    let [rx, ry, rw, rh] = region.unwrap_or([0.0, 0.0, 1.0, 1.0]);
    // The region in whole pixels, at least one.
    let left = ((rx * frame_width as f32).round() as u32).min(frame_width - 1);
    let top = ((ry * frame_height as f32).round() as u32).min(frame_height - 1);
    let width = ((rw * frame_width as f32).round() as u32).clamp(1, frame_width - left);
    let height = ((rh * frame_height as f32).round() as u32).clamp(1, frame_height - top);
    let shown = image::imageops::crop_imm(frame, left, top, width, height).to_image();
    // Fitted into the picture, between black bars.
    let scale = (WIDTH as f32 / width as f32).min(HEIGHT as f32 / height as f32);
    let fit_width = ((width as f32 * scale).round() as u32).clamp(1, WIDTH);
    let fit_height = ((height as f32 * scale).round() as u32).clamp(1, HEIGHT);
    let fitted = image::imageops::resize(
        &shown,
        fit_width,
        fit_height,
        image::imageops::FilterType::Triangle,
    );
    let (offset_x, offset_y) = ((WIDTH - fit_width) / 2, (HEIGHT - fit_height) / 2);
    let mut picture = RgbImage::new(WIDTH, HEIGHT);
    image::imageops::replace(
        &mut picture,
        &fitted,
        i64::from(offset_x),
        i64::from(offset_y),
    );
    let mut boxed = false;
    if let (Some([bx, by, bw, bh]), true) = (rect, style.draw_box) {
        // The box in the picture's pixels: where it falls in the region.
        let to_x = |v: f32| offset_x as f32 + (v - rx) / rw * fit_width as f32;
        let to_y = |v: f32| offset_y as f32 + (v - ry) / rh * fit_height as f32;
        boxed = draw_box(
            &mut picture,
            (to_x(bx), to_y(by), to_x(bx + bw), to_y(by + bh)),
            (offset_x, offset_y, fit_width, fit_height),
        );
    }
    let note = Note {
        aspect: Some(f64::from(width) / f64::from(height)),
        region,
        boxed,
        box_elsewhere,
    };
    // Room for the note too.
    let room = max_bytes.saturating_sub(note.text().len() + 4);
    for quality in QUALITIES {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
            .encode_image(&picture)
            .map_err(|_| "the event picture could not be written".to_owned())?;
        if jpeg.len() <= room {
            return Ok((with_note(jpeg, &note, max_bytes), note));
        }
    }
    Err("the event picture is too large".into())
}

/// Outline `(left, top, right, bottom)` (pixels) on `picture`, kept inside
/// `area` (`x, y, width, height`, where the camera picture is): a coloured
/// line with a dark edge on both sides. `false` when nothing of it is in
/// the area.
fn draw_box(
    picture: &mut RgbImage,
    (left, top, right, bottom): (f32, f32, f32, f32),
    (area_x, area_y, area_width, area_height): (u32, u32, u32, u32),
) -> bool {
    let (min_x, min_y) = (area_x as f32, area_y as f32);
    let (max_x, max_y) = (
        (area_x + area_width) as f32 - 1.0,
        (area_y + area_height) as f32 - 1.0,
    );
    let (left, right) = (left.max(min_x).round(), right.min(max_x).round());
    let (top, bottom) = (top.max(min_y).round(), bottom.min(max_y).round());
    if !(left.is_finite() && top.is_finite()) || right - left < 1.0 || bottom - top < 1.0 {
        return false;
    }
    let (left, top, right, bottom) = (left as i64, top as i64, right as i64, bottom as i64);
    let inside = |x: i64, y: i64| {
        x >= i64::from(area_x)
            && y >= i64::from(area_y)
            && x < i64::from(area_x + area_width)
            && y < i64::from(area_y + area_height)
    };
    // From the outside in: edge, three lines of colour, edge.
    for (ring, colour) in [
        (-1, EDGE_COLOUR),
        (0, BOX_COLOUR),
        (1, BOX_COLOUR),
        (2, BOX_COLOUR),
        (3, EDGE_COLOUR),
    ] {
        let (l, t, r, b) = (left + ring, top + ring, right - ring, bottom - ring);
        if r < l || b < t {
            continue;
        }
        let mut put = |x: i64, y: i64| {
            if inside(x, y) {
                picture.put_pixel(x as u32, y as u32, colour);
            }
        };
        for x in l..=r {
            put(x, t);
            put(x, b);
        }
        for y in t..=b {
            put(l, y);
            put(r, y);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: usize = crate::snapshot::MAX_JPEG_BYTES;

    /// A frame of a blue scene whose left half is black, as a privacy mask
    /// leaves it.
    fn masked_frame(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgb([0, 0, 0])
            } else {
                Rgb([40, 120, 200])
            }
        })
    }

    fn decode(jpeg: &[u8]) -> RgbImage {
        image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
            .unwrap()
            .to_rgb8()
    }

    /// The box's orange, give or take the JPEG's blur.
    fn orange(pixel: &Rgb<u8>) -> bool {
        let [r, g, b] = pixel.0;
        r >= 150 && (40..=180).contains(&g) && b <= 100
    }

    fn near(pixel: &Rgb<u8>, colour: Rgb<u8>, by: i32) -> bool {
        pixel
            .0
            .iter()
            .zip(colour.0)
            .all(|(a, b)| (i32::from(*a) - i32::from(b)).abs() <= by)
    }

    #[test]
    fn a_note_says_when_the_box_is_of_another_moment() {
        let note = Note {
            aspect: Some(2.0),
            box_elsewhere: true,
            ..Note::default()
        };
        let text = "NeuroWatch event picture; aspect=2.0000; box=elsewhere";
        assert_eq!(note.text(), text);
        assert_eq!(Note::parse(text), Some(note));
        let frame = RgbImage::from_pixel(64, 36, Rgb([9, 9, 9]));
        let (jpeg, made) = render_noting(&frame, None, true, Style::default(), 100_000).unwrap();
        assert!(made.box_elsewhere && note_of(&jpeg).unwrap().box_elsewhere);
    }

    #[test]
    fn notes_round_trip_and_ignore_other_comments() {
        let note = Note {
            aspect: Some(4.0 / 3.0),
            region: Some([0.1, 0.2, 0.3, 0.4]),
            boxed: true,
            box_elsewhere: false,
        };
        let text = note.text();
        assert_eq!(
            text,
            "NeuroWatch event picture; aspect=1.3333; region=0.1000,0.2000,0.3000,0.4000; box=drawn"
        );
        let read = Note::parse(&text).unwrap();
        assert!((read.aspect.unwrap() - 4.0 / 3.0).abs() < 1e-3);
        assert_eq!(read.region, note.region);
        assert!(read.boxed);
        assert_eq!(
            Note::parse("NeuroWatch event picture"),
            Some(Note::default())
        );
        assert_eq!(Note::parse("Made with something else"), None);
        let odd =
            Note::parse("NeuroWatch event picture; region=0.9,0.9,0.5,0.5; aspect=-1; box=no")
                .unwrap();
        assert_eq!(odd, Note::default(), "unusable parts are left out");

        // Written as a comment after the JPEG's start, and read back.
        let (jpeg, _) = render(&masked_frame(64, 36), None, Style::default(), MAX).unwrap();
        let plain = {
            // Without its note.
            let mut plain = jpeg[..2].to_vec();
            let length = usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]));
            plain.extend_from_slice(&jpeg[4 + length..]);
            plain
        };
        assert_eq!(note_of(&plain), None);
        let noted = with_note(plain.clone(), &note, MAX);
        assert_eq!(note_of(&noted).unwrap().region, note.region);
        assert_eq!(decode(&noted).dimensions(), decode(&plain).dimensions());
        assert_eq!(
            with_note(plain.clone(), &note, plain.len()),
            plain,
            "never past the size limit"
        );
        assert_eq!(with_note(b"not a jpeg".to_vec(), &note, MAX), b"not a jpeg");
        assert_eq!(note_of(b"not a jpeg"), None);
        assert_eq!(note_of(&[0xFF, 0xD8, 0xFF, 0xFE, 0x00]), None, "cut short");
    }

    #[test]
    fn a_crop_is_the_object_with_a_margin_at_the_pictures_shape() {
        let aspect = 16.0 / 9.0;
        // A person in the middle: taller than wide, so widened to 16:9.
        let region = crop_region([0.45, 0.3, 0.1, 0.4], aspect).unwrap();
        let [x, y, w, h] = region;
        assert!(
            (h - 0.6).abs() < 1e-4,
            "{region:?}: 40% tall with 25% each side"
        );
        assert!(((w * 16.0) / (h * 9.0) - 16.0 / 9.0).abs() < 1e-3, "16:9");
        assert!((x + w / 2.0 - 0.5).abs() < 1e-4 && (y + h / 2.0 - 0.5).abs() < 1e-4);
        // The box is inside, with room around it.
        assert!(x < 0.45 && x + w > 0.55 && y < 0.3 && y + h > 0.7);

        // At a corner: moved inside the picture, the object still in it.
        let [x, y, w, h] = crop_region([0.9, 0.85, 0.1, 0.15], aspect).unwrap();
        assert!(x + w <= 1.0 + 1e-5 && y + h <= 1.0 + 1e-5 && x >= 0.0 && y >= 0.0);
        assert!(x <= 0.9 && y <= 0.85);

        // A tiny object: at least a quarter of the picture tall.
        let [_, _, _, h] = crop_region([0.5, 0.5, 0.01, 0.01], aspect).unwrap();
        assert!((h - MIN_CROP_HEIGHT).abs() < 1e-4);

        // An object filling the picture: the whole picture.
        assert_eq!(crop_region([0.0, 0.0, 1.0, 1.0], aspect), None);
        assert_eq!(crop_region([0.05, 0.05, 0.9, 0.9], aspect), None);
        // In a portrait picture: as wide as the picture, the object whole.
        let [x, y, w, h] = crop_region([0.4, 0.3, 0.2, 0.4], 9.0 / 16.0).unwrap();
        assert!(x.abs() < 1e-5 && (w - 1.0).abs() < 1e-5, "{x} {w}");
        assert!((h - 0.6).abs() < 1e-4 && y <= 0.3 && y + h >= 0.7);
        // A tall object in a 4:3 picture needs its whole width at 16:9.
        assert_eq!(crop_region([0.4, 0.0, 0.2, 0.95], 4.0 / 3.0), None);
        // Unusable boxes give no crop.
        assert_eq!(crop_region([0.9, 0.9, 0.5, 0.5], aspect), None);
        assert_eq!(crop_region([0.1, 0.1, 0.0, 0.5], aspect), None);
        assert_eq!(crop_region([0.1, 0.1, 0.2, 0.2], f64::NAN), None);
    }

    #[test]
    fn the_plain_picture_is_the_whole_frame_and_says_its_shape() {
        // 4:3: between bars, as the decoder makes it.
        let frame = RgbImage::from_pixel(640, 480, Rgb([40, 120, 200]));
        let (jpeg, note) =
            render(&frame, Some([0.2, 0.2, 0.2, 0.2]), Style::default(), MAX).unwrap();
        assert!(!note.boxed && note.region.is_none());
        assert!((note.aspect.unwrap() - 4.0 / 3.0).abs() < 1e-6);
        assert_eq!(note_of(&jpeg), Some(Note::parse(&note.text()).unwrap()));
        let picture = decode(&jpeg);
        assert_eq!(picture.dimensions(), (WIDTH, HEIGHT));
        assert!(near(picture.get_pixel(5, 180), Rgb([0, 0, 0]), 12), "bar");
        assert!(near(picture.get_pixel(320, 180), Rgb([40, 120, 200]), 12));
        // No box drawn: the area where it would be is the scene.
        assert!(near(
            picture.get_pixel(80 + 96, 72),
            Rgb([40, 120, 200]),
            12
        ));
    }

    #[test]
    fn the_box_is_drawn_where_the_object_is() {
        let frame = RgbImage::from_pixel(1280, 720, Rgb([40, 120, 200]));
        let rect = [0.25, 0.25, 0.5, 0.5];
        let style = Style {
            draw_box: true,
            crop: false,
        };
        let (jpeg, note) = render(&frame, Some(rect), style, MAX).unwrap();
        assert!(note.boxed && note.region.is_none());
        assert!(note_of(&jpeg).unwrap().boxed);
        let picture = decode(&jpeg);
        // The box's left side runs down x = 160, its top along y = 90 (the
        // middle of the line one pixel in).
        assert!(
            orange(picture.get_pixel(161, 180)),
            "{:?}",
            picture.get_pixel(161, 180)
        );
        assert!(orange(picture.get_pixel(320, 91)));
        assert!(orange(picture.get_pixel(479, 200)));
        assert!(orange(picture.get_pixel(320, 269)));
        // Inside and outside it: the scene.
        assert!(near(picture.get_pixel(320, 180), Rgb([40, 120, 200]), 12));
        assert!(near(picture.get_pixel(60, 40), Rgb([40, 120, 200]), 12));
        // No box: nothing drawn, whatever the style.
        let (_, note) = render(&frame, None, style, MAX).unwrap();
        assert!(!note.boxed);
        let (_, note) = render(&frame, Some([0.9, 0.9, 0.5, 0.5]), style, MAX).unwrap();
        assert!(!note.boxed, "an unusable box is not drawn");
    }

    #[test]
    fn a_cropped_picture_shows_the_object_large_with_its_box() {
        // A white square object at (1000..1100, 300..400) in a 1920×1080 frame.
        let frame = RgbImage::from_fn(1920, 1080, |x, y| {
            if (1000..1100).contains(&x) && (300..400).contains(&y) {
                Rgb([255, 255, 255])
            } else {
                Rgb([40, 120, 200])
            }
        });
        let rect = [
            1000.0 / 1920.0,
            300.0 / 1080.0,
            100.0 / 1920.0,
            100.0 / 1080.0,
        ];
        for draw_box in [false, true] {
            let style = Style {
                draw_box,
                crop: true,
            };
            let (jpeg, note) = render(&frame, Some(rect), style, MAX).unwrap();
            assert!(jpeg.len() <= MAX);
            assert_eq!(note.boxed, draw_box);
            let region = note.region.expect("cropped");
            let saved = note_of(&jpeg).unwrap().region.unwrap();
            assert!(saved.iter().zip(region).all(|(a, b)| (a - b).abs() < 1e-3));
            assert!((note.aspect.unwrap() - 16.0 / 9.0).abs() < 0.01);
            let picture = decode(&jpeg);
            assert_eq!(picture.dimensions(), (WIDTH, HEIGHT));
            // The object, a quarter of the crop's height, fills the middle.
            assert!(near(picture.get_pixel(320, 180), Rgb([255, 255, 255]), 16));
            let object_height = (100.0 / 1080.0) / region[3] * HEIGHT as f32;
            assert!(object_height > 80.0, "shown larger: {object_height}");
            // Around it, the scene; drawn or not, the box is just outside.
            assert!(near(picture.get_pixel(20, 20), Rgb([40, 120, 200]), 16));
            let edge_x = (320.0 - object_height / 2.0).round() as u32 + 1;
            let on_edge = picture.get_pixel(edge_x, 180);
            assert_eq!(orange(on_edge), draw_box, "{on_edge:?}");
        }
        // Without a box there is nothing to crop to: the whole picture.
        let (_, note) = render(
            &frame,
            None,
            Style {
                draw_box: true,
                crop: true,
            },
            MAX,
        )
        .unwrap();
        assert_eq!(note.region, None);
    }

    /// The frame comes masked; a box or crop never brings anything back
    /// inside the mask: only black and the box's own colours are there.
    #[test]
    fn masked_parts_stay_masked_when_drawn_on_and_cropped() {
        let frame = masked_frame(1280, 720);
        // An object across the mask's edge.
        let rect = [0.4, 0.4, 0.2, 0.2];
        for style in [
            Style {
                draw_box: true,
                crop: false,
            },
            Style {
                draw_box: false,
                crop: true,
            },
            Style {
                draw_box: true,
                crop: true,
            },
        ] {
            let (jpeg, note) = render(&frame, Some(rect), style, MAX).unwrap();
            let picture = decode(&jpeg);
            let [rx, _, rw, _] = note.region.unwrap_or([0.0, 0.0, 1.0, 1.0]);
            // Where the mask's edge (x = 0.5 of the frame) is in the picture.
            let edge = ((0.5 - rx) / rw * WIDTH as f32) as u32;
            let mut drawn = 0;
            for (x, y, pixel) in picture.enumerate_pixels() {
                // Leave the JPEG's blur around the edge.
                if x + 6 >= edge {
                    continue;
                }
                // Black, the box's orange or its dark edge: never the
                // scene's blue.
                assert!(
                    pixel.0[2] <= 70,
                    "{style:?}: the masked part shows {pixel:?} at ({x}, {y})"
                );
                drawn += usize::from(orange(pixel));
            }
            assert_eq!(drawn > 0, style.draw_box, "{style:?}: the box's left side");
        }
    }

    #[test]
    fn a_busy_picture_still_fits_its_size_limit() {
        // Noise compresses badly: a lower quality is chosen, never a bigger file.
        let mut seed = 7u32;
        let frame = RgbImage::from_fn(1280, 720, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [a, b, c, _] = seed.to_le_bytes();
            Rgb([a, b, c])
        });
        let style = Style {
            draw_box: true,
            crop: false,
        };
        match render(&frame, Some([0.1, 0.1, 0.3, 0.3]), style, MAX) {
            Ok((jpeg, _)) => assert!(jpeg.len() <= MAX),
            Err(error) => assert_eq!(error, "the event picture is too large"),
        }
        assert!(
            render(&frame, None, style, 1000).is_err(),
            "a tiny limit refuses it"
        );
    }
}
