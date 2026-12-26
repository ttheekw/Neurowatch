//! Where each camera goes on a composite view: a grid sized to the number
//! of cameras shown (1×1, 2×1, 2×2, 3×2, 3×3, … up to 6×6), every tile
//! on even pixel coordinates (I420 halves the colour planes), and a
//! camera's picture letterboxed into its tile.
//!
//! Pure arithmetic with checked steps: nothing here can panic or index out
//! of bounds, whatever sizes it is given.

/// Most cameras a composite view shows (6×6); the rest are left out, in
/// configuration order.
pub const MAX_TILES: usize = 36;

/// A rectangle on the canvas, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// The column just right of it (saturating).
    pub fn right(&self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// The row just below it (saturating).
    pub fn bottom(&self) -> u32 {
        self.y.saturating_add(self.height)
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// `value` rounded down to an even number.
pub fn even(value: u32) -> u32 {
    value & !1
}

/// The grid for `n` cameras: (columns, rows). Columns are the smallest
/// square side that holds them, rows as many as needed: 1 → 1×1, 2 → 2×1,
/// 3–4 → 2×2, 5–6 → 3×2, 7–9 → 3×3, … `n` above [`MAX_TILES`] counts as
/// [`MAX_TILES`]; 0 is an empty grid.
pub fn grid(n: usize) -> (u32, u32) {
    let n = n.min(MAX_TILES);
    if n == 0 {
        return (0, 0);
    }
    let mut cols = 1usize;
    while cols.saturating_mul(cols) < n {
        cols += 1;
    }
    let rows = n.div_ceil(cols);
    (
        u32::try_from(cols).unwrap_or(u32::MAX),
        u32::try_from(rows).unwrap_or(u32::MAX),
    )
}

/// The tiles of `n` cameras on a `width` × `height` canvas, row by row.
///
/// Every tile is the same even size, the grid is centred, and a last row
/// that is not full is centred too. At most [`MAX_TILES`] tiles. A canvas
/// too small for the grid gives empty tiles (nothing is drawn in them).
pub fn tiles(n: usize, width: u32, height: u32) -> Vec<Rect> {
    let n = n.min(MAX_TILES);
    let (cols, rows) = grid(n);
    if cols == 0 || rows == 0 {
        return Vec::new();
    }
    let (width, height) = (even(width), even(height));
    let cell_w = even(width / cols);
    let cell_h = even(height / rows);
    let used_h = cell_h.saturating_mul(rows);
    let top = even(height.saturating_sub(used_h) / 2);
    let cols_usize = usize::try_from(cols).unwrap_or(1).max(1);
    let mut out = Vec::with_capacity(n);
    for index in 0..n {
        let row = index / cols_usize;
        let col = index % cols_usize;
        // Tiles in this row: a full row, or what is left for the last.
        let in_row = (n - row * cols_usize).min(cols_usize);
        let in_row = u32::try_from(in_row).unwrap_or(cols);
        let left = even(width.saturating_sub(cell_w.saturating_mul(in_row)) / 2);
        let col = u32::try_from(col).unwrap_or(0);
        let row = u32::try_from(row).unwrap_or(0);
        out.push(Rect::new(
            left.saturating_add(cell_w.saturating_mul(col)),
            top.saturating_add(cell_h.saturating_mul(row)),
            cell_w,
            cell_h,
        ));
    }
    out
}

/// `big` large tiles from the top left with `small` ones around them: (the
/// large ones, the small ones). Two large ones share the upper half, any
/// other number a square of the canvas's shape, so pictures as wide as the
/// canvas fill them. Without small ones the large ones have it all.
pub fn focus(big: usize, small: usize, width: u32, height: u32) -> (Vec<Rect>, Vec<Rect>) {
    let (width, height) = (even(width), even(height));
    if small == 0 {
        return (tiles(big, width, height), Vec::new());
    }
    // The canvas in `n` × `n` cells, the large tiles in `cols` × `rows` of
    // them; the fewest cells with room for the small ones, so those are as
    // large as can be.
    let choices: &[(u32, u32, u32)] = if big == 2 {
        &[(4, 4, 2), (6, 6, 3), (8, 8, 4), (10, 10, 5)]
    } else {
        &[(4, 3, 3), (8, 6, 6), (9, 6, 6)]
    };
    let room = |(n, cols, rows): (u32, u32, u32)| n * n - cols * rows;
    let (n, cols, rows) = choices
        .iter()
        .copied()
        .find(|choice| usize::try_from(room(*choice)).unwrap_or(0) >= small)
        .unwrap_or((10, 5, 5));
    let (cell_w, cell_h) = (even(width / n), even(height / n));
    let large = if big == 2 {
        let side = Rect::new(0, 0, cell_w * (cols / 2), cell_h * rows);
        vec![
            side,
            Rect {
                x: side.width,
                ..side
            },
        ]
    } else {
        tiles(big, cell_w * cols, cell_h * rows)
    };
    // Down the right side, then along the bottom.
    let right = (0..rows).flat_map(|row| (cols..n).map(move |col| (col, row)));
    let bottom = (rows..n).flat_map(|row| (0..n).map(move |col| (col, row)));
    let places: Vec<(u32, u32)> = right.chain(bottom).take(small).collect();
    // Rows nothing is in are shared out above and below.
    let used = places.iter().map(|(_, row)| row + 1).max().unwrap_or(0);
    let top = even((n - used.max(rows)) * cell_h / 2);
    let around = places
        .into_iter()
        .map(|(col, row)| Rect::new(cell_w * col, top + cell_h * row, cell_w, cell_h))
        .collect();
    let large = large
        .into_iter()
        .map(|rect| Rect {
            y: rect.y + top,
            ..rect
        })
        .collect();
    (large, around)
}

/// Where a `source_w` × `source_h` picture goes in `cell`: as large as fits
/// with its shape kept, centred, on even pixels. A picture of unknown size
/// fills the cell.
pub fn letterbox(source_w: u32, source_h: u32, cell: Rect) -> Rect {
    if source_w == 0 || source_h == 0 || cell.is_empty() {
        return Rect::new(
            even(cell.x),
            even(cell.y),
            even(cell.width),
            even(cell.height),
        );
    }
    let (sw, sh) = (u64::from(source_w), u64::from(source_h));
    let (cw, ch) = (u64::from(cell.width), u64::from(cell.height));
    // Wider than the cell: as wide as it; else as tall as it.
    let (w, h) = if sw * ch >= sh * cw {
        (cw, cw * sh / sw)
    } else {
        (ch * sw / sh, ch)
    };
    let w = even(u32::try_from(w.min(cw)).unwrap_or(cell.width));
    let h = even(u32::try_from(h.min(ch)).unwrap_or(cell.height));
    Rect::new(
        even(cell.x.saturating_add(cell.width.saturating_sub(w) / 2)),
        even(cell.y.saturating_add(cell.height.saturating_sub(h) / 2)),
        w,
        h,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_grows_with_the_cameras_shown() {
        let expected: [(usize, (u32, u32)); 14] = [
            (0, (0, 0)),
            (1, (1, 1)),
            (2, (2, 1)),
            (3, (2, 2)),
            (4, (2, 2)),
            (5, (3, 2)),
            (6, (3, 2)),
            (7, (3, 3)),
            (9, (3, 3)),
            (10, (4, 3)),
            (16, (4, 4)),
            (17, (5, 4)),
            (25, (5, 5)),
            (36, (6, 6)),
        ];
        for (n, grid_of_n) in expected {
            assert_eq!(grid(n), grid_of_n, "{n} cameras");
        }
        assert_eq!(grid(37), (6, 6), "capped at {MAX_TILES}");
        assert_eq!(grid(usize::MAX), (6, 6));
        // Every count up to the cap fits its grid, without a spare row.
        for n in 1..=MAX_TILES {
            let (cols, rows) = grid(n);
            let cells = (cols * rows) as usize;
            assert!(cells >= n, "{n}");
            assert!(cells - n < cols as usize, "{n}: a whole row spare");
            assert!(cols >= rows, "{n}: landscape");
        }
    }

    #[test]
    fn focus_gives_every_camera_a_place_of_its_own() {
        // Nothing under the large one: as much room above as below.
        let (large, _) = focus(1, 3, 1280, 720);
        assert_eq!(large, [Rect::new(0, 90, 960, 540)]);
        for (width, height) in [(640, 360), (1280, 720), (1920, 1080)] {
            for big in 1..=4 {
                for small in 0..=MAX_TILES - big {
                    let (large, around) = focus(big, small, width, height);
                    assert_eq!((large.len(), around.len()), (big, small));
                    let all: Vec<Rect> = large.iter().chain(&around).copied().collect();
                    for (i, a) in all.iter().enumerate() {
                        assert!(!a.is_empty() && a.right() <= width && a.bottom() <= height);
                        assert_eq!((a.x | a.y | a.width | a.height) % 2, 0);
                        for b in all.iter().skip(i + 1) {
                            let apart = a.right() <= b.x
                                || b.right() <= a.x
                                || a.bottom() <= b.y
                                || b.bottom() <= a.y;
                            assert!(apart, "{big}+{small}: {a:?} {b:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tiles_are_even_inside_the_canvas_and_do_not_overlap() {
        for (width, height) in [(1280, 720), (1920, 1080), (640, 360), (1001, 557)] {
            for n in 0..=MAX_TILES {
                let rects = tiles(n, width, height);
                assert_eq!(rects.len(), n);
                for (i, rect) in rects.iter().enumerate() {
                    assert!(!rect.is_empty(), "{n} at {width}x{height}");
                    assert_eq!(rect.x % 2, 0);
                    assert_eq!(rect.y % 2, 0);
                    assert_eq!(rect.width % 2, 0);
                    assert_eq!(rect.height % 2, 0);
                    assert!(rect.right() <= width && rect.bottom() <= height, "{rect:?}");
                    for other in rects.iter().skip(i + 1) {
                        let apart = rect.right() <= other.x
                            || other.right() <= rect.x
                            || rect.bottom() <= other.y
                            || other.bottom() <= rect.y;
                        assert!(apart, "{rect:?} overlaps {other:?}");
                    }
                }
            }
        }
        assert_eq!(tiles(50, 1280, 720).len(), MAX_TILES);
    }

    #[test]
    fn one_camera_fills_the_canvas_and_a_short_last_row_is_centred() {
        assert_eq!(tiles(1, 1280, 720), vec![Rect::new(0, 0, 1280, 720)]);
        let three = tiles(3, 1280, 720);
        assert_eq!(three[0], Rect::new(0, 0, 640, 360));
        assert_eq!(three[1], Rect::new(640, 0, 640, 360));
        assert_eq!(three[2], Rect::new(320, 360, 640, 360), "centred below");
        let five = tiles(5, 1280, 720);
        // 1280 / 3 = 426 wide; the full row (1278) starts at 0, the last
        // row's two tiles (852) are centred: 214 on either side.
        assert_eq!(five[0], Rect::new(0, 0, 426, 360));
        assert_eq!(five[3], Rect::new(214, 360, 426, 360));
        assert_eq!(five[4].right(), 1280 - 214);
    }

    #[test]
    fn a_canvas_too_small_gives_empty_tiles_not_a_panic() {
        for rect in tiles(36, 4, 4) {
            assert!(rect.is_empty());
        }
        assert!(tiles(3, 0, 0).iter().all(Rect::is_empty));
        assert_eq!(tiles(0, 1280, 720), Vec::new());
    }

    #[test]
    fn letterboxing_keeps_the_picture_shape() {
        let cell = Rect::new(100, 50, 640, 360);
        // The same shape fills the cell.
        assert_eq!(letterbox(1920, 1080, cell), cell);
        // 4:3 in a 16:9 cell: bars left and right.
        let boxed = letterbox(640, 480, cell);
        assert_eq!((boxed.width, boxed.height), (480, 360));
        assert_eq!((boxed.x, boxed.y), (180, 50));
        // A tall picture: as tall as the cell, centred.
        let tall = letterbox(1080, 1920, cell);
        assert_eq!(tall.height, 360);
        assert_eq!(tall.width, 202);
        assert!(tall.x >= cell.x && tall.right() <= cell.right());
        // A wide panorama: bars above and below.
        let wide = letterbox(3840, 1080, cell);
        assert_eq!(wide.width, 640);
        assert_eq!(wide.height, 180);
        assert_eq!(wide.y, 140);
        for rect in [boxed, tall, wide] {
            assert_eq!(
                rect.x % 2 + rect.y % 2 + rect.width % 2 + rect.height % 2,
                0
            );
            // The shape is kept within rounding.
            assert!(rect.width <= cell.width && rect.height <= cell.height);
        }
        let ratio = |w: u32, h: u32| f64::from(w) / f64::from(h);
        assert!((ratio(boxed.width, boxed.height) - ratio(640, 480)).abs() < 0.02);
        assert!((ratio(wide.width, wide.height) - ratio(3840, 1080)).abs() < 0.05);
    }

    #[test]
    fn letterboxing_an_unknown_size_fills_the_cell() {
        let cell = Rect::new(2, 4, 100, 60);
        assert_eq!(letterbox(0, 0, cell), cell);
        assert_eq!(letterbox(640, 0, cell), cell);
        assert_eq!(letterbox(640, 480, Rect::default()), Rect::default());
        // Huge numbers do not overflow.
        let huge = letterbox(u32::MAX, 1, Rect::new(0, 0, u32::MAX - 1, u32::MAX - 1));
        assert!(huge.width <= u32::MAX - 1);
    }

    /// The desktop lays an opened SMARTV out itself: the same places.
    #[test]
    fn the_desktop_and_the_picture_agree() {
        #[derive(serde::Deserialize)]
        struct Case {
            big: usize,
            small: usize,
            width: u32,
            height: u32,
            large: Vec<[u32; 4]>,
            around: Vec<[u32; 4]>,
        }
        let plain = |rects: Vec<Rect>| -> Vec<[u32; 4]> {
            rects
                .iter()
                .map(|r| [r.x, r.y, r.width, r.height])
                .collect()
        };
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("fixtures/smart_layout.json")).unwrap();
        for case in cases {
            let (large, around) = if case.big == 0 {
                (Vec::new(), tiles(case.small, case.width, case.height))
            } else {
                focus(case.big, case.small, case.width, case.height)
            };
            let what = format!("{} large, {} small", case.big, case.small);
            assert_eq!(plain(large), case.large, "{what}");
            assert_eq!(plain(around), case.around, "{what}");
        }
    }
}
