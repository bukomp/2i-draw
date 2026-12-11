//! Pixel canvas: when the terminal speaks the kitty graphics protocol, the
//! canvas is drawn as real pixels instead of half-block characters.
//!
//! The visible part of the canvas is cut into tiles of a few terminal cells;
//! each tile is one image placed over its cells, and only tiles whose pixels
//! changed are sent again. The images sit *beneath* the cell layer (see
//! [`Z_UNDER_CELLS`]), so the widgets ratatui draws on top — popups — cover
//! them like any other cell content.

use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::io::{self, Write};
use std::time::Duration;

use flate2::{write::ZlibEncoder, Compression};
use ratatui::crossterm::terminal::window_size;
use ratatui::layout::Rect;

use crate::app::{App, Tool};
use crate::ui;

// ---------------------------------------------------------------------------
// Terminal capabilities
// ---------------------------------------------------------------------------

/// What the terminal answered when asked at startup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    /// kitty graphics protocol.
    pub graphics: bool,
    /// SGR-Pixels mouse reporting (mode 1016): pointer position in pixels.
    pub pixel_mouse: bool,
    /// Pixel size of one cell, if it could be determined.
    pub cell: Option<(u16, u16)>,
    /// The terminal reports its cell size on request (`CSI 16 t`).
    pub cell_query: bool,
    /// The terminal's default background color, if it told.
    pub background: Option<(u8, u8, u8)>,
}

/// kitty graphics query (a 1×1 image that is checked but not stored), DECRQM
/// for mode 1016, the cell-size report, the default background color, and
/// primary device attributes — every terminal answers the last one, so its
/// reply marks the end of the replies.
const PROBE: &[u8] =
    b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[?1016$p\x1b[16t\x1b]11;?\x1b\\\x1b[c";
const CELL_QUERY: &[u8] = b"\x1b[16t\x1b[c";

#[derive(Debug, Default, PartialEq, Eq)]
struct Replies {
    graphics: bool,
    pixel_mouse: bool,
    cell: Option<(u16, u16)>,
    background: Option<(u8, u8, u8)>,
    /// The device-attributes reply arrived: nothing more will follow.
    done: bool,
}

/// `rgb:RRRR/GGGG/BBBB` (1 to 4 hex digits per channel) → 8-bit color.
fn parse_x11_color(spec: &str) -> Option<(u8, u8, u8)> {
    let mut channels = spec.strip_prefix("rgb:")?.split('/').map(|c| {
        let value = u32::from_str_radix(c, 16).ok()?;
        let max = match c.len() {
            n @ 1..=4 => (1u32 << (4 * n)) - 1,
            _ => return None,
        };
        Some((value * 255 / max) as u8)
    });
    match (channels.next(), channels.next(), channels.next(), channels.next()) {
        (Some(Some(r)), Some(Some(g)), Some(Some(b)), None) => Some((r, g, b)),
        _ => None,
    }
}

/// Pick the replies to [`PROBE`] out of raw terminal input, skipping whatever
/// else is in there (typed keys, mouse reports).
fn parse_replies(buf: &[u8]) -> Replies {
    let mut out = Replies::default();
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] != 0x1b {
            i += 1;
            continue;
        }
        match buf[i + 1] {
            b'[' => {
                let start = i + 2;
                let Some(len) = buf[start..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
                    break; // incomplete sequence
                };
                let body = std::str::from_utf8(&buf[start..start + len]).unwrap_or("");
                match buf[start + len] {
                    b'c' if body.starts_with('?') => out.done = true,
                    // CSI 6 ; height ; width t
                    b't' => {
                        let mut n = body.split(';').map(|p| p.parse::<u16>().ok());
                        if let (Some(Some(6)), Some(Some(h)), Some(Some(w))) =
                            (n.next(), n.next(), n.next())
                        {
                            if w > 0 && h > 0 {
                                out.cell = Some((w, h));
                            }
                        }
                    }
                    // CSI ? 1016 ; state $ y — 1 set, 2 reset, 3 always set
                    b'y' => {
                        if let Some(state) = body
                            .strip_prefix("?1016;")
                            .and_then(|r| r.strip_suffix('$'))
                        {
                            out.pixel_mouse = matches!(state, "1" | "2" | "3");
                        }
                    }
                    _ => {}
                }
                i = start + len + 1;
            }
            // OSC 11 ; rgb:… terminated by BEL or ST
            b']' => {
                let start = i + 2;
                let Some(len) = buf[start..]
                    .iter()
                    .position(|&b| b == 0x07 || b == 0x1b)
                else {
                    break;
                };
                if buf[start + len] == 0x1b && start + len + 1 >= buf.len() {
                    break; // the ST is cut in half
                }
                if let Some(color) = std::str::from_utf8(&buf[start..start + len])
                    .ok()
                    .and_then(|body| body.strip_prefix("11;"))
                {
                    out.background = parse_x11_color(color);
                }
                i = start + len + 1;
            }
            b'_' => {
                let start = i + 2;
                let Some(len) = buf[start..].windows(2).position(|w| w == b"\x1b\\") else {
                    break;
                };
                if &buf[start..start + len] == b"Gi=31;OK" {
                    out.graphics = true;
                }
                i = start + len + 2;
            }
            _ => i += 1,
        }
    }
    out
}

/// Write `query` to the terminal and collect its replies. Must run in raw mode
/// and while nothing else reads the terminal; input typed meanwhile is dropped.
#[cfg(unix)]
fn ask(query: &[u8], timeout: Duration) -> Replies {
    use std::time::Instant;

    // the replies arrive on stdin, so both ends have to be the terminal
    if unsafe { libc::isatty(0) != 1 || libc::isatty(1) != 1 } {
        return Replies::default();
    }
    let mut out = io::stdout().lock();
    if out.write_all(query).and_then(|_| out.flush()).is_err() {
        return Replies::default();
    }
    drop(out);

    let deadline = Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let replies = parse_replies(&buf);
        if replies.done {
            return replies;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return replies;
        }
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // poll rather than a blocking read: a terminal may not answer at all
        let ready = unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(1000) as i32) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return replies;
        }
        if ready == 0 {
            continue; // the deadline check above ends the wait
        }
        let mut chunk = [0u8; 256];
        let n = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            return replies;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
    }
}

#[cfg(not(unix))]
fn ask(_query: &[u8], _timeout: Duration) -> Replies {
    Replies::default()
}

/// Cell size from the window size the kernel knows about. Some terminals
/// include their padding in it, which can round a cell up by a pixel, so a
/// direct answer from the terminal is preferred.
fn cell_from_window() -> Option<(u16, u16)> {
    let ws = window_size().ok()?;
    if ws.columns == 0 || ws.rows == 0 {
        return None;
    }
    let (w, h) = (ws.width / ws.columns, ws.height / ws.rows);
    (w > 0 && h > 0).then_some((w, h))
}

/// Ask the terminal what it can do. Call once, in raw mode, before the event
/// loop starts reading input.
pub fn probe() -> Caps {
    // tmux and screen do not pass graphics through, and take the query's
    // escape code for a title to show; the Linux console has no graphics.
    let term = std::env::var("TERM").unwrap_or_default();
    if std::env::var_os("TMUX").is_some()
        || term == "linux"
        || term.starts_with("screen")
        || term.starts_with("tmux")
    {
        return Caps::default();
    }
    let r = ask(PROBE, Duration::from_millis(1000));
    Caps {
        graphics: r.graphics,
        pixel_mouse: r.pixel_mouse,
        cell: r.cell.or_else(cell_from_window),
        cell_query: r.cell.is_some(),
        background: r.background,
    }
}

/// Current pixel size of a cell; call after the terminal was resized (the font
/// size may have changed). Same calling conditions as [`probe`].
pub fn cell_size(caps: &Caps) -> Option<(u16, u16)> {
    let asked = if caps.cell_query {
        ask(CELL_QUERY, Duration::from_millis(200)).cell
    } else {
        None
    };
    asked.or_else(cell_from_window)
}

// ---------------------------------------------------------------------------
// kitty graphics protocol
// ---------------------------------------------------------------------------

/// Delete every image on the (alternate) screen, freeing its data.
pub const DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// z-index below INT32_MIN/2: the image is drawn under the text *and* under
/// cells with a non-default background, so popups hide it.
const Z_UNDER_CELLS: i32 = -1_073_741_825;
const IMAGE_ID_BASE: u32 = 4200;
/// Tile size in cells. Smaller tiles mean less data per brush stroke, larger
/// ones fewer images.
const TILE_COLS: u16 = 16;
const TILE_ROWS: u16 = 8;
/// Checkerboard squares of 8 pixels behind empty canvas.
const CHECKER: u8 = 3;

fn base64(data: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(TABLE[(n >> 18) as usize & 63]);
        out.push(TABLE[(n >> 12) as usize & 63]);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] } else { b'=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] } else { b'=' });
    }
    out
}

/// Where a tile goes: top-left cell and the cells it spans.
struct Placement {
    id: u32,
    col: u16,
    row: u16,
    cols: u16,
    rows: u16,
}

/// Append the escape codes that (re)place image `p.id`, a `w`×`h` RGB bitmap,
/// over its cells. Sending an id again replaces the previous image.
fn put_image(out: &mut Vec<u8>, p: &Placement, w: u32, h: u32, rgb: &[u8]) -> io::Result<()> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(rgb)?;
    let payload = base64(&z.finish()?);

    write!(out, "\x1b[{};{}H", p.row + 1, p.col + 1)?;
    // q=2: no replies (they would arrive as keyboard input); C=1: leave the
    // cursor alone. The payload goes in chunks of at most 4096 bytes, only
    // the first carrying the keys.
    let mut chunks = payload.chunks(4096).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let more = chunks.peek().is_some() as u8;
        if first {
            write!(
                out,
                "\x1b_Ga=T,q=2,f=24,o=z,i={},p=1,s={w},v={h},c={},r={},z={Z_UNDER_CELLS},C=1,m={more};",
                p.id, p.cols, p.rows
            )?;
            first = false;
        } else {
            write!(out, "\x1b_Gm={more};")?;
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Renderer
// ---------------------------------------------------------------------------

/// Everything that decides where tiles sit on screen.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    term: (u16, u16),
    area: Rect,
    cell: (u16, u16),
}

/// The brush outline (or a crosshair) drawn at the cursor.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Cursor {
    x: i32,
    y: i32,
    /// Diameter of the brush to outline; 0 draws a crosshair instead.
    ring: i32,
}

impl Cursor {
    fn of(app: &App) -> Cursor {
        let brushy = matches!(app.tool, Tool::Brush | Tool::Eraser);
        Cursor {
            x: app.cursor.0,
            y: app.cursor.1,
            // an outline of a tiny brush is just a blob: crosshair instead
            ring: if brushy && app.brush_size >= 6 { app.brush_size as i32 } else { 0 },
        }
    }

    fn reach(&self) -> i32 {
        if self.ring > 0 {
            self.ring / 2 + 2
        } else {
            6
        }
    }

    fn bounds(&self) -> [i32; 4] {
        let r = self.reach();
        [self.x - r, self.y - r, self.x + r, self.y + r]
    }

    /// Whether the pixel at offset (dx,dy) from the cursor belongs to the mark.
    fn hit(&self, dx: i32, dy: i32) -> bool {
        if self.ring == 0 {
            return (dy == 0 && (2..=6).contains(&dx.abs()))
                || (dx == 0 && (2..=6).contains(&dy.abs()));
        }
        // the ring of pixels just outside the disc Canvas::paint would stamp
        // (same doubled coordinates)
        let c2 = self.ring / 2 - (self.ring - 1) / 2;
        let (ex, ey) = (2 * dx - c2, 2 * dy - c2);
        let d2 = ex * ex + ey * ey;
        d2 > self.ring * self.ring && d2 <= (self.ring + 2) * (self.ring + 2)
    }
}

/// What is drawn on top of the canvas pixels; compared between frames to find
/// what has to be redrawn.
#[derive(Clone, PartialEq)]
struct Scene {
    view: (u16, u16),
    palette: [(u8, u8, u8, u8); 16],
    selection: Option<[i32; 4]>,
    floating: Option<[i32; 4]>,
    cursor: Cursor,
}

impl Scene {
    fn of(app: &App) -> Scene {
        let rect = |x: i32, y: i32, w: u16, h: u16| [x, y, x + w as i32 - 1, y + h as i32 - 1];
        Scene {
            view: (app.view_x, app.view_y),
            palette: app.canvas.palette,
            selection: app.selection.map(|s| rect(s.x, s.y, s.w, s.h)),
            floating: app.floating.as_ref().map(|f| rect(f.x, f.y, f.w, f.h)),
            cursor: Cursor::of(app),
        }
    }
}

fn overlaps(a: &[i32; 4], b: &[i32; 4]) -> bool {
    a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3]
}

/// Draws the canvas of a pixel-mode [`App`] onto the terminal.
pub struct Renderer {
    layout: Option<Layout>,
    /// Per tile: hash of the pixels the terminal currently shows for it.
    sent: Vec<Option<u64>>,
    prev: Option<Scene>,
    rgb: Vec<u8>,
}

impl Renderer {
    pub fn new() -> Renderer {
        Renderer {
            layout: None,
            sent: Vec::new(),
            prev: None,
            rgb: Vec::new(),
        }
    }

    /// Forget what the terminal shows (it was cleared or resized): the next
    /// frame sends every tile again.
    pub fn invalidate(&mut self) {
        self.layout = None;
    }

    /// Bring the terminal's images up to date with `app`. Call after each
    /// ratatui frame; `term` is that frame's area. Writes nothing when
    /// nothing changed.
    pub fn render(&mut self, app: &mut App, term: Rect) -> io::Result<()> {
        let mut out: Vec<u8> = Vec::new();
        self.frame(app, term, &mut out)?;
        if out.is_empty() {
            return Ok(());
        }
        // one atomic screen update, so a redraw of many tiles does not tear
        let mut stdout = io::stdout().lock();
        stdout.write_all(SYNC_BEGIN)?;
        stdout.write_all(&out)?;
        stdout.write_all(SYNC_END)?;
        stdout.flush()
    }

    /// Append to `out` the escape codes for this frame.
    fn frame(&mut self, app: &mut App, term: Rect, out: &mut Vec<u8>) -> io::Result<()> {
        let area = app.canvas_area;
        let layout = Layout {
            term: (term.width, term.height),
            area,
            cell: app.cell_px,
        };
        let tiles_x = area.width.div_ceil(TILE_COLS) as usize;
        let tiles_y = area.height.div_ceil(TILE_ROWS) as usize;

        let mut all = false;
        if self.layout != Some(layout) {
            // tiles moved or changed size: start over
            out.extend_from_slice(DELETE_ALL);
            self.layout = Some(layout);
            self.sent.clear();
            self.sent.resize(tiles_x * tiles_y, None);
            all = true;
        }

        let scene = Scene::of(app);
        let mut dirty: Vec<[i32; 4]> = Vec::new();
        dirty.extend(app.canvas.take_dirty());
        match &self.prev {
            Some(p) if p.view == scene.view && p.palette == scene.palette => {
                if p.selection != scene.selection {
                    dirty.extend(p.selection);
                    dirty.extend(scene.selection);
                }
                if p.floating != scene.floating {
                    dirty.extend(p.floating);
                    dirty.extend(scene.floating);
                }
                if p.cursor != scene.cursor {
                    dirty.push(p.cursor.bounds());
                    dirty.push(scene.cursor.bounds());
                }
            }
            _ => all = true,
        }
        if !all && dirty.is_empty() {
            self.prev = Some(scene);
            return Ok(());
        }

        let (cw, ch) = (layout.cell.0 as i32, layout.cell.1 as i32);
        for ty in 0..tiles_y {
            for tx in 0..tiles_x {
                let col = tx as u16 * TILE_COLS;
                let row = ty as u16 * TILE_ROWS;
                let cols = TILE_COLS.min(area.width - col);
                let rows = TILE_ROWS.min(area.height - row);
                let (w, h) = (cols as i32 * cw, rows as i32 * ch);
                let x0 = scene.view.0 as i32 + col as i32 * cw;
                let y0 = scene.view.1 as i32 + row as i32 * ch;
                let rect = [x0, y0, x0 + w - 1, y0 + h - 1];
                if !all && !dirty.iter().any(|d| overlaps(d, &rect)) {
                    continue;
                }

                render_tile(app, &scene, rect, &mut self.rgb);
                let mut hasher = DefaultHasher::new();
                hasher.write(&self.rgb);
                let hash = Some(hasher.finish());
                let index = ty * tiles_x + tx;
                if self.sent[index] == hash {
                    continue; // e.g. an undo that did not touch this tile
                }
                self.sent[index] = hash;
                let placement = Placement {
                    id: IMAGE_ID_BASE + index as u32,
                    col: area.x + col,
                    row: area.y + row,
                    cols,
                    rows,
                };
                put_image(out, &placement, w as u32, h as u32, &self.rgb)?;
            }
        }
        self.prev = Some(scene);
        Ok(())
    }
}

/// Fill `rgb` with the pixels of canvas rect `[x0, y0, x1, y1]` as they should
/// appear on screen: canvas and floating layer, selection tint, cursor mark.
fn render_tile(app: &App, scene: &Scene, rect: [i32; 4], rgb: &mut Vec<u8>) {
    let [x0, y0, x1, y1] = rect;
    let cursor = scene.cursor;
    let reach = cursor.reach();
    rgb.clear();
    rgb.reserve(((x1 - x0 + 1) * (y1 - y0 + 1) * 3) as usize);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let in_sel = app.selection.is_some_and(|s| s.contains(x, y));
            let (mut r, mut g, mut b) = ui::pixel_rgb(
                ui::effective_px(app, x, y),
                x,
                y,
                in_sel,
                &scene.palette,
                CHECKER,
            );
            let (dx, dy) = (x - cursor.x, y - cursor.y);
            if dx.abs() <= reach && dy.abs() <= reach && cursor.hit(dx, dy) {
                // black on light pixels, white on dark ones
                let light = 2126 * r as u32 + 7152 * g as u32 + 722 * b as u32 > 1_100_000;
                (r, g, b) = if light { (0, 0, 0) } else { (255, 255, 255) };
            }
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Brush;
    use std::io::Read;

    #[test]
    fn replies_from_a_graphics_terminal() {
        let r = parse_replies(
            b"\x1b_Gi=31;OK\x1b\\\x1b[?1016;2$y\x1b[6;20;10t\x1b]11;rgb:1a1a/1b1b/2626\x1b\\\x1b[?62;4;22c",
        );
        assert_eq!(
            r,
            Replies {
                graphics: true,
                pixel_mouse: true,
                cell: Some((10, 20)),
                background: Some((0x1a, 0x1b, 0x26)),
                done: true
            }
        );
        // BEL-terminated, short channels
        let r = parse_replies(b"\x1b]11;rgb:f/00/8\x07\x1b[?1c");
        assert_eq!(r.background, Some((255, 0, 136)));
        assert!(r.done);
    }

    #[test]
    fn replies_from_a_plain_terminal() {
        // no graphics reply, mode 1016 unknown, no cell size report
        let r = parse_replies(b"\x1b[?1016;0$y\x1b[?1;2c");
        assert_eq!(r, Replies { done: true, ..Replies::default() });
        // a graphics error is not support
        assert!(!parse_replies(b"\x1b_Gi=31;EINVAL:nope\x1b\\\x1b[?1c").graphics);
    }

    #[test]
    fn replies_tolerate_noise_and_partial_input() {
        // typed text and a mouse report before the replies
        let r = parse_replies(b"ab\x1b[<35;10;20M\x1b_Gi=31;OK\x1b\\\x1b[6;18;9t\x1b[?6");
        assert!(r.graphics);
        assert_eq!(r.cell, Some((9, 18)));
        assert!(!r.done, "device attributes reply is still incomplete");
        assert_eq!(parse_replies(b"\x1b_Gi=31;O"), Replies::default());
    }

    #[test]
    fn base64_matches_rfc_4648() {
        let cases: [(&[u8], &[u8]); 4] =
            [(b"", b""), (b"f", b"Zg=="), (b"fo", b"Zm8="), (b"foobar", b"Zm9vYmFy")];
        for (plain, encoded) in cases {
            assert_eq!(base64(plain), encoded);
        }
    }

    fn unbase64(data: &[u8]) -> Vec<u8> {
        let val = |c: u8| match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            _ => 63,
        } as u32;
        let mut out = Vec::new();
        for q in data.chunks(4) {
            let pad = q.iter().filter(|&&c| c == b'=').count();
            let n = q.iter().fold(0u32, |n, &c| n << 6 | if c == b'=' { 0 } else { val(c) });
            out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8][..3 - pad]);
        }
        out
    }

    /// The images in a stream of escape codes: (keys of the first chunk, pixels).
    fn images(stream: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut found: Vec<(String, Vec<u8>)> = Vec::new();
        let mut rest = stream;
        while let Some(at) = rest.windows(3).position(|w| w == b"\x1b_G") {
            rest = &rest[at + 3..];
            let end = rest.windows(2).position(|w| w == b"\x1b\\").unwrap();
            let (cmd, tail) = (&rest[..end], &rest[end + 2..]);
            rest = tail;
            let semi = cmd.iter().position(|&b| b == b';').unwrap_or(cmd.len());
            let keys = String::from_utf8(cmd[..semi].to_vec()).unwrap();
            let data = cmd.get(semi + 1..).unwrap_or(&[]);
            assert!(data.len() <= 4096);
            if keys.starts_with("a=T") {
                found.push((keys, data.to_vec()));
            } else if keys.starts_with("m=") {
                found.last_mut().unwrap().1.extend_from_slice(data);
            }
        }
        for (_, data) in &mut found {
            let mut pixels = Vec::new();
            flate2::read::ZlibDecoder::new(&unbase64(data)[..])
                .read_to_end(&mut pixels)
                .unwrap();
            *data = pixels;
        }
        found
    }

    fn pixel_app() -> App {
        let mut app = App::new();
        app.enable_pixels((10, 20));
        app.canvas_area = Rect::new(19, 1, 40, 12);
        app.canvas.resize(400, 240);
        app
    }

    #[test]
    fn first_frame_sends_every_tile_and_then_only_changes() {
        let mut app = pixel_app();
        let term = Rect::new(0, 0, 60, 14);
        let mut r = Renderer::new();

        let mut out = Vec::new();
        r.frame(&mut app, term, &mut out).unwrap();
        assert!(out.starts_with(DELETE_ALL));
        let all = images(&out);
        // 40×12 cells in 16×8 tiles: 3 across (16, 16, 8 cells), 2 down (8, 4)
        assert_eq!(all.len(), 6);
        assert!(all[0].0.contains(",s=160,v=160,c=16,r=8,"));
        assert!(all[5].0.contains(",s=80,v=80,c=8,r=4,"));
        assert_eq!(all[0].1.len(), 160 * 160 * 3);
        assert!(out.windows(7).any(|w| w == b"\x1b[2;20H"), "first tile at the canvas origin");

        // nothing changed: nothing to send
        let mut out = Vec::new();
        r.frame(&mut app, term, &mut out).unwrap();
        assert!(out.is_empty());

        // a dab in the fourth tile (second row, first column) resends just that one
        app.canvas.paint(100, 200, Brush { size: 8, round: true }, Some(8));
        let mut out = Vec::new();
        r.frame(&mut app, term, &mut out).unwrap();
        let sent = images(&out);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0.contains(&format!("i={},", IMAGE_ID_BASE + 3)));
        // the painted pixel is palette color 8 at (100, 200-160) within the tile
        let at = (40 * 160 + 100) * 3;
        assert_eq!(&sent[0].1[at..at + 3], &[255, 0, 77]);
    }

    #[test]
    fn moving_the_cursor_redraws_old_and_new_spot() {
        let mut app = pixel_app();
        let term = Rect::new(0, 0, 60, 14);
        let mut r = Renderer::new();
        app.cursor = (20, 20);
        r.frame(&mut app, term, &mut Vec::new()).unwrap();

        app.cursor = (350, 220); // from the first tile to the last
        let mut out = Vec::new();
        r.frame(&mut app, term, &mut out).unwrap();
        let ids: Vec<bool> = [0u32, 5]
            .iter()
            .map(|t| images(&out).iter().any(|(k, _)| k.contains(&format!("i={},", IMAGE_ID_BASE + t))))
            .collect();
        assert_eq!(ids, [true, true]);
        assert_eq!(images(&out).len(), 2);
    }

    #[test]
    fn panning_or_resizing_redraws_everything() {
        let mut app = pixel_app();
        app.canvas.resize(800, 480);
        app.canvas.paint(500, 300, Brush { size: 8, round: true }, Some(8));
        let term = Rect::new(0, 0, 60, 14);
        let mut r = Renderer::new();
        r.frame(&mut app, term, &mut Vec::new()).unwrap();

        // after a pan the dab is in view: only tiles whose pixels differ are sent
        app.view_x = 200;
        app.view_y = 100;
        let mut out = Vec::new();
        r.frame(&mut app, term, &mut out).unwrap();
        assert!(!out.starts_with(DELETE_ALL));
        assert!(!images(&out).is_empty());

        // a different terminal size moves the tiles: everything goes again
        let mut out = Vec::new();
        r.frame(&mut app, Rect::new(0, 0, 61, 14), &mut out).unwrap();
        assert!(out.starts_with(DELETE_ALL));
        assert_eq!(images(&out).len(), 6);
    }

    #[test]
    fn cursor_ring_hugs_the_brush() {
        let c = Cursor { x: 0, y: 0, ring: 20 };
        let mut canvas = crate::canvas::Canvas::new(64, 64);
        canvas.paint(32, 32, Brush { size: 20, round: true }, Some(1));
        let mut ring = 0;
        for dy in -c.reach()..=c.reach() {
            for dx in -c.reach()..=c.reach() {
                if c.hit(dx, dy) {
                    ring += 1;
                    assert_eq!(canvas.get(32 + dx, 32 + dy), None, "ring overlaps the brush");
                }
            }
        }
        assert!(ring > 40, "ring has {ring} pixels");
    }
}
