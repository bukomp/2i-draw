use std::collections::VecDeque;
use std::path::Path;

use anyhow::Result;
use image::{Rgba, RgbaImage};

/// A single canvas pixel: `Some(i)` indexes into [`PALETTE`], `None` is empty/transparent.
pub type Px = Option<u8>;

/// 16-color, pico-8-inspired palette. Index 0..16.
pub const PALETTE: [(u8, u8, u8, u8); 16] = [
    (0, 0, 0, 255),       // 0  black
    (29, 43, 83, 255),    // 1  dark blue
    (126, 37, 83, 255),   // 2  dark purple
    (0, 135, 81, 255),    // 3  dark green
    (171, 82, 54, 255),   // 4  brown
    (95, 87, 79, 255),    // 5  dark grey
    (194, 195, 199, 255), // 6  light grey
    (255, 241, 232, 255), // 7  white
    (255, 0, 77, 255),    // 8  red
    (255, 163, 0, 255),   // 9  orange
    (255, 236, 39, 255),  // 10 yellow
    (0, 228, 54, 255),    // 11 green
    (41, 173, 255, 255),  // 12 blue
    (131, 118, 156, 255), // 13 lavender
    (255, 119, 168, 255), // 14 pink
    (255, 204, 170, 255), // 15 peach
];

const UNDO_CAP: usize = 100;

/// Brush footprint in canvas pixels: `size` is the side of a square brush or
/// the diameter of a round one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Brush {
    pub size: u8,
    pub round: bool,
}

/// A stored canvas state used for undo/redo, run-length encoded: a pixel-mode
/// canvas holds millions of pixels, mostly in flat runs.
struct Snap {
    width: u16,
    height: u16,
    runs: Vec<(u32, Px)>,
}

impl Snap {
    fn of(canvas: &Canvas) -> Self {
        let mut runs: Vec<(u32, Px)> = Vec::new();
        for &px in &canvas.cells {
            match runs.last_mut() {
                Some((n, last)) if *last == px && *n < u32::MAX => *n += 1,
                _ => runs.push((1, px)),
            }
        }
        Snap {
            width: canvas.width,
            height: canvas.height,
            runs,
        }
    }

    fn cells(&self) -> Vec<Px> {
        let mut cells = Vec::with_capacity(self.width as usize * self.height as usize);
        for &(n, px) in &self.runs {
            cells.resize(cells.len() + n as usize, px);
        }
        cells
    }
}

pub struct Canvas {
    pub width: u16,  // pixels
    pub height: u16, // pixels
    cells: Vec<Px>,  // row-major, len = width*height
    undo_stack: Vec<Snap>,
    redo_stack: Vec<Snap>,
    /// Runtime, editable palette (RGBA, indexed by the same u8 indices stored in cells).
    /// Initialized to [`PALETTE`]; not touched by resize/undo/redo/snapshot.
    pub palette: [(u8, u8, u8, u8); 16],
    /// Bounding box `[x0, y0, x1, y1]` (inclusive) of pixels changed since the
    /// last [`Canvas::take_dirty`]; lets the pixel renderer redraw only that part.
    dirty: Option<[i32; 4]>,
}

impl Canvas {
    pub fn new(width: u16, height: u16) -> Self {
        let len = width as usize * height as usize;
        Self {
            width,
            height,
            cells: vec![None; len],
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            palette: PALETTE,
            dirty: None,
        }
    }

    fn mark(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        self.dirty = Some(match self.dirty {
            None => [x0, y0, x1, y1],
            Some([a, b, c, d]) => [a.min(x0), b.min(y0), c.max(x1), d.max(y1)],
        });
    }

    fn mark_all(&mut self) {
        if self.width > 0 && self.height > 0 {
            self.mark(0, 0, self.width as i32 - 1, self.height as i32 - 1);
        }
    }

    /// The area changed since the previous call, if any.
    pub fn take_dirty(&mut self) -> Option<[i32; 4]> {
        self.dirty.take()
    }

    fn index(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || y < 0 {
            return None;
        }
        let (x, y) = (x as u32, y as u32);
        if x >= self.width as u32 || y >= self.height as u32 {
            return None;
        }
        Some(y as usize * self.width as usize + x as usize)
    }

    pub fn get(&self, x: i32, y: i32) -> Px {
        self.index(x, y).and_then(|i| self.cells[i])
    }

    pub fn set(&mut self, x: i32, y: i32, px: Px) {
        if let Some(i) = self.index(x, y) {
            if self.cells[i] != px {
                self.cells[i] = px;
                self.mark(x, y, x, y);
            }
        }
    }

    /// Stamp the brush centered on (x,y) (even sizes are biased top-left): a
    /// `size`×`size` square, or the disc of diameter `size` inside it.
    pub fn paint(&mut self, x: i32, y: i32, brush: Brush, px: Px) {
        let size = brush.size.max(1) as i32;
        let before = (size - 1) / 2;
        let after = size / 2;
        // Disc test in doubled coordinates, so the half-pixel center of an
        // even-sized brush stays an integer: (2d - c2)² ≤ (2r)² = size².
        let c2 = after - before;
        for dy in -before..=after {
            for dx in -before..=after {
                if brush.round {
                    let (ex, ey) = (2 * dx - c2, 2 * dy - c2);
                    if ex * ex + ey * ey > size * size {
                        continue;
                    }
                }
                self.set(x + dx, y + dy, px);
            }
        }
    }

    /// Bresenham line from (x0,y0) to (x1,y1), calling paint at each point.
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, brush: Brush, px: Px) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let (mut x, mut y) = (x0, y0);

        loop {
            self.paint(x, y, brush, px);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Iterative flood fill (BFS) of the region whose current value equals get(x,y),
    /// replacing with px. No-op if target == px or OOB.
    pub fn flood_fill(&mut self, x: i32, y: i32, px: Px) {
        let target = match self.index(x, y) {
            Some(_) => self.get(x, y),
            None => return,
        };
        if target == px {
            return;
        }

        let mut queue: VecDeque<(i32, i32)> = VecDeque::new();
        queue.push_back((x, y));
        let mut bounds = [x, y, x, y];

        while let Some((cx, cy)) = queue.pop_front() {
            // must bounds-check via index: get() reads OOB as None, which would
            // match a None target and expand the BFS outside the canvas forever
            let Some(i) = self.index(cx, cy) else { continue };
            if self.cells[i] != target {
                continue;
            }
            self.cells[i] = px;
            bounds = [
                bounds[0].min(cx),
                bounds[1].min(cy),
                bounds[2].max(cx),
                bounds[3].max(cy),
            ];
            queue.push_back((cx + 1, cy));
            queue.push_back((cx - 1, cy));
            queue.push_back((cx, cy + 1));
            queue.push_back((cx, cy - 1));
        }
        self.mark(bounds[0], bounds[1], bounds[2], bounds[3]);
    }

    /// All None.
    pub fn clear(&mut self) {
        for c in self.cells.iter_mut() {
            *c = None;
        }
        self.mark_all();
    }

    /// Resize preserving existing content top-left anchored; does NOT touch undo stacks.
    pub fn resize(&mut self, width: u16, height: u16) {
        let mut new_cells = vec![None; width as usize * height as usize];
        let copy_w = self.width.min(width) as usize;
        let copy_h = self.height.min(height) as usize;
        for y in 0..copy_h {
            for x in 0..copy_w {
                let src = y * self.width as usize + x;
                let dst = y * width as usize + x;
                new_cells[dst] = self.cells[src];
            }
        }
        self.width = width;
        self.height = height;
        self.cells = new_cells;
        self.mark_all();
    }

    /// Push current cells onto undo stack (cap 100, drop oldest), clear redo stack.
    /// Call BEFORE a mutating operation begins.
    pub fn snapshot(&mut self) {
        self.undo_stack.push(Snap::of(self));
        if self.undo_stack.len() > UNDO_CAP {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    /// Restore from undo stack (current goes to redo); false if empty. If the stored
    /// snapshot has different dimensions than current, restore then re-resize to current dims.
    pub fn undo(&mut self) -> bool {
        let Some(snap) = self.undo_stack.pop() else {
            return false;
        };
        let cur_w = self.width;
        let cur_h = self.height;
        self.redo_stack.push(Snap::of(self));
        self.restore(snap, cur_w, cur_h);
        true
    }

    /// Replace the content with `snap`, keeping the current dimensions.
    fn restore(&mut self, snap: Snap, cur_w: u16, cur_h: u16) {
        self.cells = snap.cells();
        self.width = snap.width;
        self.height = snap.height;
        if self.width != cur_w || self.height != cur_h {
            self.resize(cur_w, cur_h);
        }
        self.mark_all();
    }

    pub fn redo(&mut self) -> bool {
        let Some(snap) = self.redo_stack.pop() else {
            return false;
        };
        let cur_w = self.width;
        let cur_h = self.height;
        self.undo_stack.push(Snap::of(self));
        self.restore(snap, cur_w, cur_h);
        true
    }

    /// Read a w×h region row-major, top-left (x,y); out-of-bounds pixels read as None. No mutation.
    pub fn copy_rect(&self, x: i32, y: i32, w: u16, h: u16) -> Vec<Px> {
        let mut out = Vec::with_capacity(w as usize * h as usize);
        for dy in 0..h as i32 {
            for dx in 0..w as i32 {
                out.push(self.get(x + dx, y + dy));
            }
        }
        out
    }

    /// Set every pixel in the region to None (OOB parts ignored).
    pub fn clear_rect(&mut self, x: i32, y: i32, w: u16, h: u16) {
        for dy in 0..h as i32 {
            for dx in 0..w as i32 {
                self.set(x + dx, y + dy, None);
            }
        }
    }

    /// Write a row-major w×h buffer at (x,y). None entries are SKIPPED (transparent),
    /// OOB writes ignored. cells.len() must be treated as w*h (use .get() defensively).
    pub fn stamp(&mut self, x: i32, y: i32, w: u16, h: u16, cells: &[Px]) {
        for dy in 0..h as i32 {
            for dx in 0..w as i32 {
                let idx = dy as usize * w as usize + dx as usize;
                if let Some(Some(px)) = cells.get(idx) {
                    self.set(x + dx, y + dy, Some(*px));
                }
            }
        }
    }

    /// Export as PNG, each canvas pixel becoming a `scale`×`scale` block (8 for the
    /// coarse half-block canvas, 1 for the pixel canvas).
    /// None pixels -> opaque dark background rgb(24,24,32).
    pub fn export_png(&self, path: &Path, scale: u32) -> Result<()> {
        let scale = scale.max(1);
        const BG: Rgba<u8> = Rgba([24, 24, 32, 255]);

        let img_w = self.width as u32 * scale;
        let img_h = self.height as u32 * scale;
        let mut img = RgbaImage::from_pixel(img_w.max(1), img_h.max(1), BG);

        for y in 0..self.height {
            for x in 0..self.width {
                let px = self.get(x as i32, y as i32);
                let color = match px {
                    Some(i) => {
                        let (r, g, b, a) = self.palette[i as usize % self.palette.len()];
                        Rgba([r, g, b, a])
                    }
                    None => BG,
                };
                let base_x = x as u32 * scale;
                let base_y = y as u32 * scale;
                for dy in 0..scale {
                    for dx in 0..scale {
                        img.put_pixel(base_x + dx, base_y + dy, color);
                    }
                }
            }
        }

        img.save(path)?;
        Ok(())
    }

    /// Render the canvas as ASCII art: one output char per `bw`×`bh` block of pixels
    /// — the pixels of one terminal cell, so 1×2 for the half-block canvas.
    /// Luminance ramp " .:-=+*#%@";
    /// lum(px) = (0.2126 r + 0.7152 g + 0.0722 b) / 255 * (a / 255), None = 0.
    /// Char = RAMP[round(avg_lum_of_block * 9)]; if any pixel of the block is painted
    /// but the index lands on 0, use '.' instead of ' ' (dark colors must stay visible).
    /// Returns height.div_ceil(bh) lines of exactly width.div_ceil(bw) chars.
    pub fn to_ascii(&self, bw: u16, bh: u16) -> Vec<String> {
        const RAMP: &[u8] = b" .:-=+*#%@";

        let lum: Vec<f32> = self
            .palette
            .iter()
            .map(|&(r, g, b, a)| {
                let l = (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0;
                l * (a as f32 / 255.0)
            })
            .collect();

        let (bw, bh) = (bw.max(1) as usize, bh.max(1) as usize);
        let (w, h) = (self.width as usize, self.height as usize);
        let out_w = w.div_ceil(bw);
        let out_h = h.div_ceil(bh);
        let mut lines = Vec::with_capacity(out_h);

        for oy in 0..out_h {
            let mut line = String::with_capacity(out_w);
            for ox in 0..out_w {
                let mut sum = 0.0f32;
                let mut painted = false;
                // pixels past the canvas edge count as empty
                for y in oy * bh..((oy + 1) * bh).min(h) {
                    for x in ox * bw..((ox + 1) * bw).min(w) {
                        if let Some(i) = self.cells[y * w + x] {
                            painted = true;
                            sum += lum[i as usize % lum.len()];
                        }
                    }
                }
                let avg = sum / (bw * bh) as f32;
                let idx = (avg * 9.0).round().clamp(0.0, 9.0) as usize;
                let ch = if painted && idx == 0 {
                    '.'
                } else {
                    RAMP[idx] as char
                };
                line.push(ch);
            }
            lines.push(line);
        }

        lines
    }
}

/// h in [0,360), s and v in [0,1] → rgb.
pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);

    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;

    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };

    let r = ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (r, g, b)
}

/// rgb → (h in [0,360), s, v in [0,1]).
pub fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;

    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;

    let h = if delta.abs() < 1e-6 {
        0.0
    } else if max == rf {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if max == gf {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    let h = h.rem_euclid(360.0);

    let s = if max.abs() < 1e-6 { 0.0 } else { delta / max };
    let v = max;

    (h, s.clamp(0.0, 1.0), v.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: Brush = Brush { size: 1, round: false };

    fn count(c: &Canvas) -> usize {
        c.cells.iter().filter(|p| p.is_some()).count()
    }

    #[test]
    fn square_brush_fills_its_whole_footprint() {
        for size in 1..=4u8 {
            let mut c = Canvas::new(16, 16);
            c.paint(8, 8, Brush { size, round: false }, Some(1));
            assert_eq!(count(&c), size as usize * size as usize);
        }
    }

    #[test]
    fn round_brush_is_a_disc() {
        let mut c = Canvas::new(64, 64);
        c.paint(32, 32, Brush { size: 20, round: true }, Some(1));
        // corners of the bounding square stay empty, the extremes are painted
        assert_eq!(c.get(23, 23), None);
        assert_eq!(c.get(42, 42), None);
        assert_eq!(c.get(23, 32), Some(1));
        assert_eq!(c.get(42, 33), Some(1));
        assert_eq!(c.get(22, 32), None);
        let area = count(&c) as f32;
        assert!((area - 314.0).abs() < 20.0, "disc area was {area}");
        // tiny round brushes still paint something sensible
        let mut c = Canvas::new(8, 8);
        c.paint(4, 4, Brush { size: 1, round: true }, Some(1));
        assert_eq!(count(&c), 1);
        c.paint(4, 4, Brush { size: 2, round: true }, Some(1));
        assert_eq!(count(&c), 4);
    }

    #[test]
    fn undo_redo_round_trip_through_rle() {
        let mut c = Canvas::new(40, 30);
        c.line(0, 0, 39, 29, Brush { size: 3, round: true }, Some(4));
        let before = c.cells.clone();
        c.snapshot();
        c.flood_fill(39, 0, Some(9));
        c.paint(5, 20, SQUARE, None);
        let after = c.cells.clone();
        assert_ne!(before, after);
        assert!(c.undo());
        assert_eq!(c.cells, before);
        assert!(c.redo());
        assert_eq!(c.cells, after);
    }

    #[test]
    fn undo_keeps_dimensions_grown_since_the_snapshot() {
        let mut c = Canvas::new(4, 4);
        c.paint(3, 3, SQUARE, Some(2));
        c.snapshot();
        c.resize(8, 6);
        c.paint(7, 5, SQUARE, Some(3));
        assert!(c.undo());
        assert_eq!((c.width, c.height), (8, 6));
        assert_eq!(c.get(3, 3), Some(2));
        assert_eq!(c.get(7, 5), None);
    }

    #[test]
    fn dirty_box_covers_exactly_what_changed() {
        let mut c = Canvas::new(100, 100);
        c.take_dirty();
        assert_eq!(c.take_dirty(), None);
        c.paint(10, 20, Brush { size: 3, round: false }, Some(1));
        c.paint(50, 60, SQUARE, Some(1));
        assert_eq!(c.take_dirty(), Some([9, 19, 50, 60]));
        // repainting the same color changes nothing
        c.paint(50, 60, SQUARE, Some(1));
        assert_eq!(c.take_dirty(), None);
        c.flood_fill(0, 0, Some(1));
        assert_eq!(c.take_dirty(), Some([0, 0, 99, 99]));
    }

    #[test]
    fn ascii_averages_each_cell_block() {
        let mut c = Canvas::new(4, 4);
        c.paint(0, 0, SQUARE, Some(7)); // near-white, upper half of the first 1×2 block
        let half = c.to_ascii(1, 2);
        assert_eq!(half.len(), 2);
        assert_eq!(half[0], "=   ");
        // a fully covered 2×2 block of near-white is the top of the ramp
        c.paint(2, 2, Brush { size: 2, round: false }, Some(7));
        let blocks = c.to_ascii(2, 2);
        assert_eq!(blocks, vec![": ".to_string(), " @".to_string()]);
    }
}
