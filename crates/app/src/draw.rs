//! Frames: the reader's state drawn into a ratatui buffer, and the bytes each
//! frame sends to the terminal.

use std::io::{self, Write};
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::backend::CrosstermBackend;
use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::{Frame, Terminal};
use yoyomi_core::{At, CellSize, Grid, ImageId, Layer, Rgb, Scene, Upload, cells_for};
use yoyomi_render::{MAX_CELLS, place, placeholder, unplace};
use yoyomi_view::Shown;

use crate::app::{App, ImageBox};
use crate::search;

/// The shortcut tips on the right of the status bar.
const TIPS: &str = "j/k page e in-browser s spread R rotate tab chapters  ? help  q quit ";

/// The tips on the start screen.
const START_TIPS: &str = "enter open  o browse  d remove  ? help  q quit ";

const HELP: &str = "\
yy: terminal reader (.cbz/.cbr/.cb7/.cbt/.epub/.fb2/.docx/.doc/.pdf/.djvu)
Book text: images with kitty or sixel graphics, plain text elsewhere (webtoon needs images).

  j / k          next / prev page or spread (webtoon: one viewport; 2j for two)
  J / K          next / prev page or spread (webtoon: half a viewport)
  g / G          first / last page     (42G → page 42)
  f              open active book in native macOS fullscreen (f returns)
  z              toggle terminal focus mode (hide titles and status bar)
  t              toggle continuous webtoon mode (single pane)
  T              toggle theater mode: webtoon with every page as wide as the pane
  w              switch pane
  v              toggle split          (keeps the active pane)
  s              toggle two-page spread (single pane)
  m              toggle right to left spreads, as manga reads (the book sets the default)
  tab            chapter menu          (book headings, ComicInfo.xml or folders)
  b              toggle bookmark on this page
  F              bookmarks menu
  S              screenshot page → PNG (YOYOMI_SHOT_DIR or cwd)
  R              rotate 90° cw
  i              toggle inversion (books: text pages; comics, PDF, DJVU: whole page)
  + / -          zoom in / out (webtoon, theater: longer / shorter glide)
  [ / ]          theater: narrower / wider pages
  0              reset zoom
  arrows         pan while zoomed · scroll plain-text pages
  /              search: book text, OCR (tesseract) for images · n / p next / prev hit
  esc            end the search and its marks (hits on book and PDF pages show yellow)
  mouse wheel    next / prev page (webtoon: scroll)
  mouse          drag selects and copies text on book and PDF pages · click follows a link,
                 hovering shows where it goes, right click copies it without tracking parameters
  o / O          open file in pane / in split
  x              close pane
  e              open current book in browser (127.0.0.1:5xxxx)
  r              re-render
  ?              this help · any key to close
  q / ctrl+c     save reading positions and quit
  Q              forget the positions of the open books and quit";

/// Begins and ends a synchronized update: the terminal shows the frame whole.
const BEGIN_UPDATE: &[u8] = b"\x1b[?2026h";
const END_UPDATE: &[u8] = b"\x1b[?2026l";
/// A tmux passthrough string with nothing inside, which tmux takes without
/// writing a byte to the terminal.
const EMPTY_PASSTHROUGH: &[u8] = b"\x1bPtmux;\x1b\\";

/// A sixel image to draw at screen cell (`x`, `y`) once the cells are out.
pub struct Paint {
    x: u16,
    y: u16,
    data: Arc<[u8]>,
}

/// A kitty slice placed with its first row in screen cell (`x`, `y`), at
/// pixel offset (`x_offset`, `y_offset`) inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    id: ImageId,
    x: u16,
    y: u16,
    width: u32,
    top: u32,
    height: u32,
    x_offset: u32,
    y_offset: u32,
}

/// Writes one frame inside a synchronized update: the kitty uploads of the
/// images it draws and the clipboard copy, then ratatui's diff of the cells,
/// then the sixel images and the kitty slices that changed, each drawn with
/// the cursor saved and put back. The other uploads, of frames ready ahead,
/// and the deletes of images that left the screen follow the update, so the
/// terminal shows the frame before it parses them.
pub fn write_frame<W: Write>(terminal: &mut Terminal<CrosstermBackend<W>>, app: &mut App) -> io::Result<()> {
    app.delete_freed();
    let drawn = drawn_images(app);
    let placements = placements(app);
    let (now, ahead): (Vec<Upload>, Vec<Upload>) = app.uploads.drain(..).partition(|upload| drawn.contains(&upload.id));
    let anew = drawn_anew(app, &drawn);
    let mut update = SyncUpdate { terminal, ended: false };
    let out = update.terminal.backend_mut();
    // tmux throws away its output for a terminal that reads slower than the
    // frames arrive, passthrough included, until the reader goes quiet, and
    // then redraws the cells it keeps; an upload in that window is lost.
    // After a passthrough string tmux keeps its output until the terminal
    // took it, so every frame starts with an empty one.
    if app.kitty_in_tmux() {
        out.write_all(EMPTY_PASSTHROUGH)?;
    }
    out.write_all(BEGIN_UPDATE)?;
    for upload in anew.iter().filter(|upload| !now.iter().any(|sent| same_upload(sent, upload))).chain(&now) {
        out.write_all(&upload.bytes)?;
        // An upload replaces the image and drops its placement.
        app.placed.retain(|placed| placed.id != upload.id);
    }
    if let Some(clipboard) = app.take_clipboard() {
        out.write_all(&clipboard)?;
    }
    let mut paints = Vec::new();
    update.terminal.draw(|frame| paints = draw(app, frame))?;
    app.sixel_fresh = false;
    let out = update.terminal.backend_mut();
    for paint in paints {
        write!(out, "\x1b7\x1b[{};{}H", paint.y + 1, paint.x + 1)?;
        out.write_all(&paint.data)?;
        out.write_all(b"\x1b8")?;
    }
    place_slices(out, &mut app.placed, placements)?;
    update.end()?;
    let out = update.terminal.backend_mut();
    for upload in ahead {
        out.write_all(&upload.bytes)?;
        app.placed.retain(|placed| placed.id != upload.id);
    }
    out.flush()
}

/// Writes what turns the kitty placements `placed` into `placements`: the
/// removal of each one this frame does not show, and each slice that is new
/// or moved. The terminal keeps the images.
fn place_slices(out: &mut impl Write, placed: &mut Vec<Placement>, placements: Vec<Placement>) -> io::Result<()> {
    for gone in placed.iter().filter(|old| !placements.iter().any(|new| new.id == old.id)) {
        out.write_all(&unplace(gone.id))?;
    }
    for new in placements.iter().filter(|new| !placed.contains(new)) {
        write!(out, "\x1b7\x1b[{};{}H", new.y + 1, new.x + 1)?;
        out.write_all(&place(new.id, new.width, new.top, new.height, new.x_offset, new.y_offset))?;
        out.write_all(b"\x1b8")?;
    }
    *placed = placements;
    Ok(())
}

/// The kitty slices of the scenes `draw` draws that fit their image box. A
/// scene drawn for a larger box waits for its render.
fn placements(app: &App) -> Vec<Placement> {
    let cell = app.cell();
    let mut placements = Vec::new();
    for (i, shown) in drawn_scenes(app) {
        let image = app.scene_box(i);
        for layer in &shown.scene.layers {
            let Layer::KittySlice { id, left, width, top, height, at, offset } = *layer else { continue };
            // A pixel of slack for cells of a fractional size.
            let fits = |cells: u16, from: u16, px: u32, size: f64| f64::from(from) * size + f64::from(px) <= f64::from(cells) * size + 1.0;
            if fits(image.cols, at.col, left + width, cell.w) && fits(image.rows, at.row, offset + height, cell.h) {
                let (col, x_offset) = cell_at(left, cell.w);
                let (x, y) = (image.x + at.col + col, image.y + at.row);
                placements.push(Placement { id, x, y, width, top, height, x_offset, y_offset: offset });
            }
        }
    }
    placements
}

/// The cell that pixel `px` of a row of cells `size` pixels wide lies in,
/// and the pixels from the cell's left edge to it. Cell `c` starts at pixel
/// `c * size` rounded, as the strip counts rows.
fn cell_at(px: u32, size: f64) -> (u16, u32) {
    let edge = |cell: u32| (f64::from(cell) * size).round() as u32;
    let mut cell = (f64::from(px) / size).floor() as u32;
    while cell > 0 && edge(cell) > px {
        cell -= 1;
    }
    while edge(cell + 1) <= px {
        cell += 1;
    }
    (cell as u16, px - edge(cell))
}

/// The kitty images of the scenes `draw` draws.
fn drawn_images(app: &App) -> Vec<ImageId> {
    drawn_scenes(app).flat_map(|(_, shown)| kitty_ids(&shown.scene)).collect()
}

/// The panes whose scenes `draw` draws, with their scenes: none under an
/// overlay, and none in place of an error.
fn drawn_scenes(app: &App) -> impl Iterator<Item = (usize, &Shown)> {
    let overlay = app.help || app.pick_for.is_some() || app.menu.is_some();
    let panes = if overlay { 0 } else { app.pane_count() };
    (0..panes).filter(|&i| app.body_errors(i).is_empty()).filter_map(|i| Some((i, app.shown(i)?)))
}

/// The kitty images `scene` draws.
pub(crate) fn kitty_ids(scene: &Scene) -> impl Iterator<Item = ImageId> + '_ {
    scene.layers.iter().filter_map(|layer| match layer {
        Layer::KittyRows { id, .. } | Layer::KittySlice { id, .. } => Some(*id),
        _ => None,
    })
}

/// Under tmux, the uploads of the `drawn` images the previous frame did not
/// draw, sent again with the frame that draws them: tmux drops passthrough
/// that arrives while it redraws the window, and the next frame that draws
/// the image's cells anew delivers it.
fn drawn_anew(app: &mut App, drawn: &[ImageId]) -> Vec<Upload> {
    let on_screen: Vec<Upload> =
        (0..app.pane_count()).flat_map(|i| app.shown_uploads(i)).filter(|upload| drawn.contains(&upload.id)).cloned().collect();
    let anew = on_screen.iter().filter(|upload| !app.drawn.iter().any(|before| same_upload(before, upload))).cloned().collect();
    app.drawn = on_screen;
    anew
}

/// Whether two uploads carry the same image. An id that went to another
/// image comes with other bytes.
fn same_upload(a: &Upload, b: &Upload) -> bool {
    a.id == b.id && Arc::ptr_eq(&a.bytes, &b.bytes)
}

/// A synchronized update in progress. Dropped before `end`, by an error or a
/// panic, it still ends the update, so the terminal never holds a frame.
struct SyncUpdate<'a, W: Write> {
    terminal: &'a mut Terminal<CrosstermBackend<W>>,
    ended: bool,
}

impl<W: Write> SyncUpdate<'_, W> {
    fn end(&mut self) -> io::Result<()> {
        self.ended = true;
        let out = self.terminal.backend_mut();
        out.write_all(END_UPDATE)?;
        out.flush()
    }
}

impl<W: Write> Drop for SyncUpdate<'_, W> {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.end();
        }
    }
}

/// Draws the reader into `frame` and returns the sixel images to paint after
/// it.
pub fn draw(app: &App, frame: &mut Frame) -> Vec<Paint> {
    let area = frame.area();
    let buf = frame.buffer_mut();
    if area.is_empty() {
        return Vec::new();
    }
    if app.help {
        help(buf, app.help_page);
        return Vec::new();
    }
    if let Some(pane) = app.pick_for {
        app.picker.draw(buf, area, pane);
        return Vec::new();
    }
    if let Some(menu) = &app.menu {
        menu.draw(buf, area);
        return Vec::new();
    }
    if app.on_start() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        app.start.draw(buf, Rect { height: area.height.saturating_sub(1), ..area }, now);
        status(buf, app, area.height.saturating_sub(1), area.width);
        return Vec::new();
    }
    let (body_top, body_rows) = if app.zen { (0, area.height) } else { (1, area.height.saturating_sub(2)) };
    let dim = Style::new().add_modifier(Modifier::DIM);
    if !app.zen || app.search_line.is_some() {
        status(buf, app, area.height.saturating_sub(1), area.width);
    }
    let middle = body_top + body_rows.saturating_sub(1) / 2;
    let cell = app.cell();
    let mut paints = Vec::new();
    for i in 0..app.pane_count() {
        let columns = app.pane_columns(i);
        if !app.zen {
            let title = if i == app.active { Style::new().add_modifier(Modifier::BOLD).fg(Color::Indexed(212)) } else { dim };
            center(buf, columns, 0, &app.title(i), title);
        }
        let error = Style::new().fg(Color::Indexed(203));
        let errors = app.body_errors(i);
        let spread_errors = app.spread_errors(i);
        let image = app.scene_box(i);
        let term = app.search_term(i);
        match app.shown(i) {
            Some(shown) if !spread_errors.is_empty() => {
                paints.extend(shown.scene.layers.iter().filter_map(|layer| draw_layer(buf, image, layer, app.sixel_fresh, cell, term)));
                for (half, text) in spread_errors {
                    center(buf, half, middle, &text, error);
                }
            }
            _ if !errors.is_empty() => center(buf, columns, middle, &errors.join("; "), error),
            Some(shown) if shown.scene.layers.iter().any(|layer| image.shows(layer, area.bottom())) => {
                paints.extend(shown.scene.layers.iter().filter_map(|layer| draw_layer(buf, image, layer, app.sixel_fresh, cell, term)));
            }
            _ if app.empty(i) => center(buf, columns, middle, "no book", dim),
            // A spread shows its loading text in the half of its first page.
            _ => center(buf, app.spread_halves(i).map_or(columns, |[first, _]| first), middle, "loading…", dim),
        }
    }
    // The separator between split panes, beside the titles and bodies.
    if app.split {
        let x = app.pane_columns(1).0 - 1;
        for y in 0..(body_top + body_rows).min(area.height) {
            buf.set_stringn(x, y, "│", 1, dim);
        }
    }
    paints
}

/// How many pages the help takes on a screen of `rows` rows: one when it
/// fits, else as many as it fills above a last row that says which shows.
pub(crate) fn help_pages(rows: u16) -> usize {
    let lines = HELP.lines().count();
    if lines <= usize::from(rows) { 1 } else { lines.div_ceil(usize::from(rows.saturating_sub(1)).max(1)) }
}

/// Draws the help, centered, or page `page` of it with the page number in the
/// last row when it has more lines than the screen has rows.
fn help(buf: &mut Buffer, page: usize) {
    let area = buf.area;
    let lines: Vec<&str> = HELP.lines().collect();
    let widest = lines.iter().map(|line| width(line)).max().unwrap_or(0);
    let x = area.width.saturating_sub(widest as u16) / 2;
    let pages = help_pages(area.height);
    let (lines, rows) = if pages == 1 {
        (&lines[..], area.height)
    } else {
        let rows = area.height.saturating_sub(1).max(1);
        let page = page.min(pages - 1);
        let next = if page + 1 < pages { "any key for the next" } else { "any key to close" };
        let note = format!("page {} of {pages} · {next}", page + 1);
        buf.set_stringn(x, area.height - 1, note, usize::from(area.width), Style::new().add_modifier(Modifier::DIM));
        let per = usize::from(rows);
        (&lines[page * per..lines.len().min((page + 1) * per)], rows)
    };
    let y = rows.saturating_sub(lines.len() as u16) / 2;
    for (row, line) in (y..rows).zip(lines) {
        buf.set_stringn(x, row, line, usize::from(area.width), Style::new());
    }
}

/// Draws `layer` into `image`, the box its scene is placed in. A sixel image
/// draws after the cells: in the frame that paints it, its cells are written
/// blank to clear what was there; later frames skip them, so the image stays.
/// Ratatui's diff compares the diff option too, so once no image covers a
/// cell, it is written again over the old pixels. A sixel image that
/// `ImageBox::shows` refuses draws nothing. A kitty slice leaves the cells it
/// covers, `cell` pixels each, blank for the placement `write_frame` sends.
/// Plain text shows the matches of the search `term` reversed.
fn draw_layer(buf: &mut Buffer, image: ImageBox, layer: &Layer, sixel_fresh: bool, cell: CellSize, term: &str) -> Option<Paint> {
    let color = |Rgb(r, g, b): Rgb| Color::Rgb(r, g, b);
    match layer {
        Layer::KittyRows { id, cols, src_row, rows, at } => {
            let rows = (*rows).min(MAX_CELLS.saturating_sub(*src_row));
            each_cell(buf, image, *at, Grid::new((*cols).min(MAX_CELLS), rows), |col, row, cell| {
                cell.reset();
                cell.set_symbol(&String::from_iter(placeholder(src_row + row, col)))
                    .set_fg(color(id.color()))
                    .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
            });
        }
        Layer::KittySlice { left, width, height, at, offset, .. } => {
            let grid = Grid::new(cells_for(left + width, cell.w, u16::MAX), cells_for(offset + height, cell.h, u16::MAX));
            each_cell(buf, image, *at, grid, |_, _, blank| {
                blank.reset();
            });
        }
        Layer::Sixel { data, grid, at } => {
            if !image.shows(layer, buf.area.bottom()) {
                return None;
            }
            let skip = if sixel_fresh { CellDiffOption::AlwaysUpdate } else { CellDiffOption::Skip };
            each_cell(buf, image, *at, *grid, |_, _, cell| {
                cell.reset();
                cell.set_diff_option(skip);
            });
            return sixel_fresh.then(|| Paint { x: image.x + at.col, y: image.y + at.row, data: data.clone() });
        }
        Layer::Cells { grid, colors, at } => {
            each_cell(buf, image, *at, *grid, |col, row, cell| {
                if let Some([top, bottom]) = colors.get(usize::from(row) * usize::from(grid.cols) + usize::from(col)) {
                    cell.reset();
                    cell.set_char('▀').set_fg(color(*top)).set_bg(color(*bottom));
                }
            });
        }
        Layer::Text { lines, at } => {
            let (x, bottom) = (image.x + at.col, (image.y + image.rows).min(buf.area.bottom()));
            if x >= buf.area.right() {
                return None;
            }
            let marks = yoyomi_search::find_in_lines(lines.iter().map(|line| (line.as_str(), true)), term);
            for (n, (row, line)) in (image.y + at.row..bottom).zip(lines.iter()).enumerate() {
                let (mut x, mut from, end) = (x, 0, x.saturating_add(image.cols.saturating_sub(at.col)));
                let byte = |rune: usize| line.char_indices().nth(rune).map_or(line.len(), |(i, _)| i);
                let marked =
                    marks.iter().filter(|(marked, _)| *marked == n).flat_map(|(_, runes)| [(byte(runes.start), false), (byte(runes.end), true)]);
                for (to, reversed) in marked.chain([(line.len(), false)]) {
                    let (to, style) = (to.max(from), if reversed { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() });
                    (x, _) = buf.set_stringn(x, row, &line[from..to], usize::from(end.saturating_sub(x)), style);
                    from = to;
                }
            }
        }
        _ => {}
    }
    None
}

/// Calls `paint` with each cell of `grid` placed at `at` in the image box,
/// cut to the box.
fn each_cell(buf: &mut Buffer, image: ImageBox, at: At, grid: Grid, mut paint: impl FnMut(u16, u16, &mut Cell)) {
    for row in 0..grid.rows.min(image.rows.saturating_sub(at.row)) {
        for col in 0..grid.cols.min(image.cols.saturating_sub(at.col)) {
            if let Some(cell) = buf.cell_mut((image.x + at.col + col, image.y + at.row + row)) {
                paint(col, row, cell);
            }
        }
    }
}

/// The status bar: what the reader is doing on the left, the tips on the
/// right, and the left part alone when both do not fit.
fn status(buf: &mut Buffer, app: &App, y: u16, cols: u16) {
    if let Some(input) = &app.search_line {
        let (x, _) = buf.set_stringn(0, y, format!(" /{}▏", safe_text(input)), usize::from(cols), search::INPUT_STYLE);
        buf.set_stringn(x, y, search::LINE_HINT, usize::from(cols.saturating_sub(x)), Style::new().add_modifier(Modifier::DIM));
        return;
    }
    let left = safe_text(&app.status_left());
    let tips = if app.on_start() { START_TIPS } else { TIPS };
    let gap = usize::from(cols).checked_sub(width(&left) + width(tips)).filter(|&gap| gap >= 1);
    let line = match gap {
        Some(gap) => format!("{left}{}{tips}", " ".repeat(gap)),
        None => truncate(&left, cols),
    };
    buf.set_stringn(0, y, line, usize::from(cols), Style::new().add_modifier(Modifier::DIM));
}

/// Draws `text` centered on row `y` of the `cols` columns from `x`, cut to
/// them with an ellipsis.
fn center(buf: &mut Buffer, (x, cols): (u16, u16), y: u16, text: &str, style: Style) {
    if y >= buf.area.bottom() || x >= buf.area.right() {
        return;
    }
    let text = truncate(&safe_text(text), cols);
    let x = x + cols.saturating_sub(width(&text) as u16) / 2;
    buf.set_stringn(x, y, text, usize::from(cols), style);
}

/// `text` without terminal escape sequences and then without control
/// characters, so a file name cannot retitle or recolor the terminal. ESC and
/// a byte from `@` to `_` is the 7-bit form of a C1 control: CSI runs to its
/// final byte; DCS, SOS, OSC, PM and APC run to BEL or ST.
pub(crate) fn safe_text(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(mut c) = chars.next() {
        if c == '\u{1b}' {
            let mut ahead = chars.clone();
            if let Some(next @ '@'..='_') = ahead.next() {
                chars = ahead;
                c = char::from_u32(u32::from(next) + 0x40).unwrap_or(c);
            }
        }
        match c {
            '\u{9b}' => {
                chars.by_ref().find(|c| ('@'..='~').contains(c));
            }
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => loop {
                let mut ahead = chars.clone();
                match ahead.next() {
                    None => break,
                    Some('\u{7}' | '\u{9c}') => {
                        chars = ahead;
                        break;
                    }
                    // ESC ends the string; it is ST when `\` follows, else the next sequence.
                    Some('\u{1b}') => {
                        if ahead.next() == Some('\\') {
                            chars = ahead;
                        }
                        break;
                    }
                    Some(_) => chars = ahead,
                }
            },
            // Other escape sequences: intermediates from space to `/`, then one final.
            '\u{1b}' => {
                chars.by_ref().find(|c| !(' '..='/').contains(c));
            }
            c if !c.is_control() => kept.push(c),
            _ => {}
        }
    }
    kept
}

pub(crate) fn width(text: &str) -> usize {
    Span::raw(text).width()
}

/// `text` cut to `cols` cells, ending in an ellipsis when cut.
pub(crate) fn truncate(text: &str, cols: u16) -> String {
    let cols = usize::from(cols);
    if width(text) <= cols {
        return text.to_owned();
    }
    let mut cut = String::new();
    for c in text.chars() {
        let mut next = cut.clone();
        next.push(c);
        if width(&next) + 1 > cols {
            break;
        }
        cut = next;
    }
    cut.push('…');
    cut
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use crossterm::event::{Event as Input, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::backend::TestBackend;
    use ratatui::{TerminalOptions, Viewport};
    use yoyomi_core::CellSize;
    use yoyomi_core::ImageIds;
    use yoyomi_render::{HalfBlock, Kitty, Sixel};
    use yoyomi_view::{Resident, Update};

    use super::*;
    use crate::app::Event;
    use crate::app::tests::{app_on, app_with, deliver, fake, keys, reader, shown};
    use crate::select::tests::TextBook;

    fn open(app: &mut App) {
        deliver(app, 0, "/books/fake.cbz", Ok(fake(2, "/books/fake.cbz")));
    }

    /// A writer that keeps what the terminal would receive.
    #[derive(Clone, Default)]
    pub(crate) struct Recorder(Rc<RefCell<Vec<u8>>>);

    impl Recorder {
        pub(crate) fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.borrow()).into_owned()
        }
    }

    impl Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A terminal that takes bytes until a write holds `<fail>`.
    struct FailingAt(Recorder);

    impl Write for FailingAt {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.windows(6).any(|window| window == b"<fail>") {
                return Err(io::Error::other("terminal gone"));
            }
            self.0.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    /// A terminal of `cols` x `rows` cells that keeps what it is sent.
    pub(crate) fn recording(cols: u16, rows: u16) -> (Terminal<CrosstermBackend<Recorder>>, Recorder) {
        let options = TerminalOptions { viewport: Viewport::Fixed(ratatui::layout::Rect::new(0, 0, cols, rows)) };
        let written = Recorder::default();
        (Terminal::with_options(CrosstermBackend::new(written.clone()), options).unwrap(), written)
    }

    pub(crate) fn render(app: &App) -> (Buffer, usize) {
        let mut terminal = Terminal::new(TestBackend::new(app.cols, app.rows)).unwrap();
        let mut paints = 0;
        let frame = terminal.draw(|frame| paints = draw(app, frame).len()).unwrap();
        (frame.buffer.clone(), paints)
    }

    #[test]
    fn the_status_bar_keeps_the_tips_verbatim() {
        let mut app = reader(3);
        app.cols = 200;
        let (buf, _) = render(&app);
        let status = row(&buf, 23);
        assert!(status.starts_with(" halfblock "));
        assert!(status.ends_with("j/k page e in-browser s spread R rotate tab chapters  ? help  q quit "));
        app.cols = 40;
        let dir = tempfile::tempdir().unwrap();
        app.bookmarks = yoyomi_state::Bookmarks::load_from(Some(dir.path().join("bookmarks.json")));
        keys(&mut app, "b");
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 23).trim_end(), " halfblock  ·  bookmarked Fake p.1");
    }

    #[test]
    fn the_title_centers_and_cuts() {
        let mut app = reader(40);
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 0).trim(), "Fake  1/40 …");
        assert_eq!(row(&buf, 11).trim(), "loading…");
        app.cols = 8;
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 0), "Fake  1…");
    }

    #[test]
    fn help_shows_in_pages_when_longer_than_the_screen() {
        let mut app = reader(2);
        app.rows = 40;
        keys(&mut app, "?");
        let (buf, _) = render(&app);
        let rows: Vec<String> = (0..40).map(|y| row(&buf, y).trim().to_owned()).collect();
        assert_eq!(rows[2], "yy: terminal reader (.cbz/.cbr/.cb7/.cbt/.epub/.fb2/.docx/.doc/.pdf/.djvu)", "{rows:#?}");
        assert!(rows[37].starts_with("Q              forget the positions"), "{rows:#?}");
        assert!(rows.contains(&"+ / -          zoom in / out (webtoon, theater: longer / shorter glide)".to_owned()), "{rows:#?}");
        assert!(rows.contains(&"[ / ]          theater: narrower / wider pages".to_owned()), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.starts_with("page ")));

        app.rows = 24;
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 0).trim(), "yy: terminal reader (.cbz/.cbr/.cb7/.cbt/.epub/.fb2/.docx/.doc/.pdf/.djvu)");
        assert_eq!(row(&buf, 23).trim(), "page 1 of 2 · any key for the next");
        keys(&mut app, " ");
        let (buf, _) = render(&app);
        let rows: Vec<String> = (0..24).map(|y| row(&buf, y).trim().to_owned()).collect();
        assert!(rows[..23].iter().any(|row| row.starts_with("Q              forget the positions")), "{rows:#?}");
        assert_eq!(rows[23], "page 2 of 2 · any key to close");
    }

    #[test]
    fn safe_text_drops_escapes_and_controls() {
        assert_eq!(safe_text("title\x1b]2;spoof\x07\x1b[31mred\x1b[0m\n\t"), "titlered");
        assert_eq!(safe_text("a\x1b]2;x\x1b\\b\x1b(Bc\x1b7d\u{9b}1;2He"), "abcde");
        assert_eq!(safe_text("\x1b]2;x"), "");
        assert_eq!(safe_text("\x1bPdata\x1b[1mbold"), "bold");
    }

    #[test]
    fn the_title_and_status_show_no_escapes() {
        let (mut app, _) = app_with(Arc::new(HalfBlock::new(CellSize::FALLBACK)), 80, 24);
        deliver(&mut app, 0, "/nonexistent/\x1b[2Jbook\x1b]2;x.cbz", Err("open: \x1b[31mfailed\x07".into()));
        app.on_event(Event::Shot(Err("\x1b]0;owned\x07disk full".into())));
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 0).trim(), "book");
        assert_eq!(row(&buf, 11).trim(), "open: failed");
        assert!(row(&buf, 23).starts_with(" halfblock  ·  screenshot failed: disk full "), "{:?}", row(&buf, 23));
    }

    #[test]
    fn split_panes_draw_side_by_side() {
        let (mut app, _) = app_with(Arc::new(HalfBlock::new(CellSize::FALLBACK)), 80, 24);
        app.split = true;
        deliver(&mut app, 0, "/books/a.cbz", Ok(fake(2, "/books/a.cbz")));
        app.apply(shown(vec![Layer::Text { lines: vec!["left".to_owned()].into(), at: At::default() }], Vec::new()));
        keys(&mut app, "w");
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 0)[..39].trim(), "Fake  1/2");
        assert_eq!(&row(&buf, 1)[..5], "left ");
        assert_eq!(row(&buf, 0).chars().skip(40).collect::<String>().trim(), "[empty]  press o to open");
        assert_eq!(row(&buf, 11).chars().skip(40).collect::<String>().trim(), "no book");
        assert!((0..23).all(|y| buf[(39, y)].symbol() == "│"), "the separator runs down to the status bar");
        assert_ne!(buf[(39, 23)].symbol(), "│");
        let title_style = |x| buf[(x, 0)].modifier;
        assert!(title_style(17).contains(Modifier::DIM) && title_style(55).contains(Modifier::BOLD), "the active pane's title stands out");
    }

    #[test]
    fn tiny_screens_draw_what_fits() {
        let mut app = reader(2);
        let text = Layer::Text { lines: vec!["page".to_owned(); 3].into(), at: At::default() };
        app.apply(shown(vec![text], Vec::new()));
        for (cols, rows) in [(1, 1), (2, 2), (3, 1)] {
            (app.cols, app.rows) = (cols, rows);
            render(&app);
        }
    }

    #[test]
    fn kitty_rows_draw_placeholders() {
        let (mut app, _) = app_with(Arc::new(Kitty::new(CellSize::FALLBACK, false)), 20, 8);
        open(&mut app);
        let id = ImageId(0x1203);
        app.apply(shown(vec![Layer::KittyRows { id, cols: 3, src_row: 5, rows: 2, at: At { col: 2, row: 1 } }], Vec::new()));
        let (buf, paints) = render(&app);
        assert_eq!(paints, 0);
        let cell = &buf[(2, 2)];
        assert_eq!(cell.symbol(), String::from_iter(placeholder(5, 0)));
        assert_eq!(cell.fg, Color::Rgb(0, 18, 3));
        assert_eq!(cell.diff_option, CellDiffOption::ForcedWidth(NonZeroU16::MIN));
        assert_eq!(buf[(4, 3)].symbol(), String::from_iter(placeholder(6, 2)));
        assert_eq!(buf[(5, 3)].symbol(), " ");
    }

    #[test]
    fn sixel_cells_clear_once_then_skip() {
        let (mut app, _) = app_with(Arc::new(Sixel::new(CellSize::FALLBACK, 256)), 20, 8);
        let layer = Layer::Sixel { data: b"\x1bPq#0~\x1b\\".as_slice().into(), grid: Grid::new(4, 2), at: At { col: 1, row: 0 } };
        open(&mut app);
        app.apply(shown(vec![layer], Vec::new()));
        let (buf, paints) = render(&app);
        assert_eq!(paints, 1);
        assert_eq!(buf[(2, 1)].diff_option, CellDiffOption::AlwaysUpdate);
        app.sixel_fresh = false;
        let (buf, paints) = render(&app);
        assert_eq!(paints, 0);
        assert_eq!(buf[(2, 1)].diff_option, CellDiffOption::Skip);
        assert_eq!(buf[(6, 1)].diff_option, CellDiffOption::None);
    }

    #[test]
    fn a_sixel_image_paints_and_takes_the_mouse_only_where_all_of_it_fits() {
        let (mut app, received) = app_with(Arc::new(Sixel::new(CellSize::FALLBACK, 256)), 20, 8);
        deliver(&mut app, 0, "/books/text.pdf", Ok(Arc::new(TextBook)));
        keys(&mut app, "z");
        // Focus mode keeps the bottom row free: the image fills the 7 rows above it.
        let layer = Layer::Sixel { data: b"<sixel>".as_slice().into(), grid: Grid::new(20, 7), at: At::default() };
        app.apply(shown(vec![layer], Vec::new()));
        let (buf, paints) = render(&app);
        assert_eq!(paints, 1);
        assert_eq!(buf[(0, 6)].diff_option, CellDiffOption::AlwaysUpdate);
        // Cell (2, 2) lies on "visit", a web link; cell (2, 3) on "next", a link to page 2.
        let mouse = |app: &mut App, kind, (column, row)| {
            app.on_event(Event::Input(Input::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE })));
        };
        mouse(&mut app, MouseEventKind::Moved, (2, 2));
        while !app.status_left().contains('→') {
            app.on_event(received.recv_timeout(Duration::from_secs(5)).expect("the text layer loads"));
        }

        // Leaving focus mode shrinks the box; the old image waits for its
        // render, its cells go out as text over the old pixels, the body says
        // it loads, and the mouse finds nothing on it.
        keys(&mut app, "z");
        let (buf, paints) = render(&app);
        assert_eq!(paints, 0);
        assert_eq!(buf[(1, 2)].diff_option, CellDiffOption::None);
        assert_eq!(row(&buf, 3).trim(), "loading…");
        for y in 0..8 {
            mouse(&mut app, MouseEventKind::Moved, (2, y));
            assert!(!app.status_left().contains('→'), "row {y}: {}", app.status_left());
        }
        for y in [3, 4] {
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (2, y));
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), (2, y));
        }
        assert!(app.title(0).starts_with("text  1/2"), "no link opened: {}", app.title(0));
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (0, 1));
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), (19, 6));
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), (19, 6));
        assert_eq!(app.take_clipboard(), None, "nothing to select");

        // A whole-screen image in focus mode would reach the bottom row.
        keys(&mut app, "z");
        let layer = Layer::Sixel { data: b"<sixel>".as_slice().into(), grid: Grid::new(20, 8), at: At::default() };
        app.apply(shown(vec![layer], Vec::new()));
        assert_eq!(render(&app).1, 0);
        mouse(&mut app, MouseEventKind::Moved, (2, 2));
        assert!(!app.status_left().contains('→'), "{}", app.status_left());
    }

    #[test]
    fn half_blocks_and_text_draw_cells() {
        let mut app = reader(2);
        let colors = vec![[Rgb(1, 2, 3), Rgb(4, 5, 6)], [Rgb(7, 8, 9), Rgb(10, 11, 12)]];
        let cells = Layer::Cells { grid: Grid::new(2, 1), colors: colors.into(), at: At { col: 0, row: 0 } };
        let text = Layer::Text { lines: vec!["hello".to_owned()].into(), at: At { col: 0, row: 2 } };
        app.apply(shown(vec![cells, text], Vec::new()));
        let (buf, _) = render(&app);
        let cell = &buf[(1, 1)];
        assert_eq!((cell.symbol(), cell.fg, cell.bg), ("▀", Color::Rgb(7, 8, 9), Color::Rgb(10, 11, 12)));
        assert_eq!(&row(&buf, 3)[..5], "hello");
    }

    #[test]
    fn errors_replace_an_empty_scene() {
        let mut app = reader(2);
        app.apply(shown(Vec::new(), vec!["page 1: corrupt".into()]));
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 11).trim(), "page 1: corrupt");
    }

    #[test]
    fn a_failed_page_of_a_spread_shows_its_error_in_its_half() {
        let mut app = reader(3);
        keys(&mut app, "s");
        assert_eq!(row(&render(&app).0, 11)[..40].trim(), "loading…", "a spread loads in its left half");
        let left = |text: &str| Layer::Text { lines: vec![text.to_owned()].into(), at: At::default() };
        app.apply(shown(vec![left("left")], vec!["page 2: corrupt".into()]));
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 0).trim(), "Fake  1-2/3", "the title keeps to the pages");
        let middle = row(&buf, 11);
        assert_eq!(middle[..40].trim(), "");
        assert_eq!(middle[40..].trim(), "page 2: corrupt");

        // Both pages fail, also in focus mode, where no title shows.
        keys(&mut app, "z");
        app.apply(shown(Vec::new(), vec!["page 1: corrupt".into(), "page 2: gone".into()]));
        let (buf, _) = render(&app);
        let middle = row(&buf, 11);
        assert_eq!(middle[..40].trim(), "page 1: corrupt");
        assert_eq!(middle[40..].trim(), "page 2: gone");

        // The last page of a spread stands alone on the left.
        keys(&mut app, "j");
        app.apply(Update { shown: Some(Shown { page: 2, scene: Scene::default(), errors: vec!["page 3: corrupt".into()] }), ..Update::default() });
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 11)[..40].trim(), "page 3: corrupt");

        // Right to left, the halves trade places: the spread loads on the
        // right, and a lone last page stands there.
        let mut app = reader(3);
        keys(&mut app, "sm");
        assert_eq!(row(&render(&app).0, 11)[40..].trim(), "loading…", "a spread loads in the half of its first page");
        let right = Layer::Text { lines: vec!["right".to_owned()].into(), at: At { col: 40, row: 0 } };
        app.apply(shown(vec![right], vec!["page 2: corrupt".into()]));
        let middle = row(&render(&app).0, 11);
        assert_eq!((middle[..40].trim(), middle[40..].trim()), ("page 2: corrupt", ""));
        keys(&mut app, "j");
        app.apply(Update { shown: Some(Shown { page: 2, scene: Scene::default(), errors: vec!["page 3: corrupt".into()] }), ..Update::default() });
        let middle = row(&render(&app).0, 11);
        assert_eq!((middle[..40].trim(), middle[40..].trim()), ("", "page 3: corrupt"));
    }

    #[test]
    fn focus_mode_hides_title_and_status() {
        let mut app = reader(2);
        keys(&mut app, "z");
        let text = Layer::Text { lines: vec!["top".to_owned()].into(), at: At::default() };
        app.apply(shown(vec![text], Vec::new()));
        let (buf, _) = render(&app);
        assert_eq!(row(&buf, 0).trim(), "top");
        assert_eq!(row(&buf, 23).trim(), "");
    }

    #[test]
    fn the_writer_orders_uploads_cells_and_sixel_paints() {
        let (mut app, _) = app_with(Arc::new(HalfBlock::new(CellSize::FALLBACK)), 20, 6);
        open(&mut app);
        app.uploads.push(Upload { id: ImageId(8), bytes: b"<ahead>".as_slice().into() });
        app.uploads.push(Upload { id: ImageId(7), bytes: b"<upload>".as_slice().into() });
        let text = Layer::Text { lines: vec!["cells".to_owned()].into(), at: At::default() };
        let kitty = Layer::KittyRows { id: ImageId(7), cols: 1, src_row: 0, rows: 1, at: At { col: 0, row: 3 } };
        let sixel = Layer::Sixel { data: b"<sixel>".as_slice().into(), grid: Grid::new(2, 1), at: At { col: 4, row: 2 } };
        app.apply(shown(vec![text, kitty, sixel], Vec::new()));
        let (mut terminal, written) = recording(20, 6);
        write_frame(&mut terminal, &mut app).unwrap();
        let out = written.text();
        let at = |needle: &str| out.find(needle).unwrap_or_else(|| panic!("{needle:?} missing from {out:?}"));
        assert_eq!(at("\x1b[?2026h"), 0);
        assert!(at("<upload>") < at("cells"));
        assert!(at("cells") < at("\x1b7\x1b[4;5H<sixel>\x1b8"));
        // An upload of an image the frame does not draw waits until it shows.
        assert!(out.ends_with("\x1b8\x1b[?2026l<ahead>"), "{out:?}");
        assert!(app.uploads.is_empty() && !app.sixel_fresh);

        // The next frame sends no upload and leaves the image alone.
        write_frame(&mut terminal, &mut app).unwrap();
        let again = written.text()[out.len()..].to_owned();
        assert!(!again.contains("<upload>") && !again.contains("<ahead>") && !again.contains("<sixel>"), "{again:?}");
    }

    /// Writes a frame and returns its bytes.
    fn write(terminal: &mut Terminal<CrosstermBackend<Recorder>>, written: &Recorder, app: &mut App) -> String {
        let before = written.text().len();
        write_frame(terminal, app).unwrap();
        written.text()[before..].to_owned()
    }

    #[test]
    fn under_tmux_a_frame_sends_the_images_it_draws_anew() {
        for tmux in [true, false] {
            let resident = Arc::new(Resident::new(ImageIds::with_base(0x100), tmux));
            let (mut app, _, _) = app_on(Arc::new(Kitty::new(CellSize::FALLBACK, false)), resident, (20, 6));
            open(&mut app);
            let kitty = Layer::KittyRows { id: ImageId(7), cols: 2, src_row: 0, rows: 1, at: At::default() };
            let upload = |bytes: &str| Upload { id: ImageId(7), bytes: bytes.as_bytes().into() };
            let with = |upload: &Upload| Update { uploads: vec![upload.clone()], ..shown(vec![kitty.clone()], Vec::new()) };
            let (mut terminal, written) = recording(20, 6);

            let one = upload("<one>");
            app.apply(with(&one));
            let out = write(&mut terminal, &written, &mut app);
            assert_eq!(out.starts_with("\x1bPtmux;\x1b\\\x1b[?2026h"), tmux, "{out:?}");
            assert_eq!(out.matches("<one>").count(), 1, "{out:?}");
            assert!(out.find("<one>") < out.find('\u{10EEEE}'), "the upload goes before the cells: {out:?}");
            assert!(!write(&mut terminal, &written, &mut app).contains("<one>"), "cells drawn again send nothing");

            // Help covers the page; the page comes back.
            app.help = true;
            let out = write(&mut terminal, &written, &mut app);
            assert!(!out.contains("<one>"));
            assert_eq!(out.starts_with("\x1bPtmux;\x1b\\"), tmux, "the help frame too: {out:?}");
            app.help = false;
            let out = write(&mut terminal, &written, &mut app);
            assert_eq!(out.matches("<one>").count(), usize::from(tmux), "tmux {tmux}: {out:?}");
            assert!(!tmux || out.find("\x1b[?2026h") < out.find("<one>") && out.find("<one>") < out.find('\u{10EEEE}'), "{out:?}");

            // The same frame again sends nothing until a menu covered it.
            // Outside tmux a view sends an upload once.
            app.apply(if tmux { with(&one) } else { shown(vec![kitty.clone()], Vec::new()) });
            assert!(!write(&mut terminal, &written, &mut app).contains("<one>"));
            app.menu = Some(crate::menus::Menu::bookmarks(&[]));
            write(&mut terminal, &written, &mut app);
            app.menu = None;
            assert_eq!(write(&mut terminal, &written, &mut app).matches("<one>").count(), usize::from(tmux));

            // Another image under the same id goes out once.
            app.apply(with(&upload("<two>")));
            assert_eq!(write(&mut terminal, &written, &mut app).matches("<two>").count(), 1);
            assert!(!write(&mut terminal, &written, &mut app).contains("<two>"));
        }

        // Under tmux other renderers send no passthrough.
        let resident = Arc::new(Resident::new(ImageIds::with_base(0x100), true));
        let (mut app, _, _) = app_on(Arc::new(HalfBlock::new(CellSize::FALLBACK)), resident, (20, 6));
        let (mut terminal, written) = recording(20, 6);
        assert!(write(&mut terminal, &written, &mut app).starts_with("\x1b[?2026h"));
    }

    #[test]
    fn kitty_slices_place_after_the_cells_and_again_only_when_they_change() {
        let (mut app, _) = app_with(Arc::new(Kitty::new(CellSize::FALLBACK, false).with_slides(true)), 20, 8);
        open(&mut app);
        let slice = |id, left, top, height, row, offset| Layer::KittySlice {
            id: ImageId(id),
            left,
            width: 160 - left,
            top,
            height,
            at: At { col: 0, row },
            offset,
        };
        let text = Layer::Text { lines: vec!["cells".to_owned()].into(), at: At { col: 0, row: 5 } };
        app.uploads.push(Upload { id: ImageId(7), bytes: b"<seven>".as_slice().into() });
        app.uploads.push(Upload { id: ImageId(9), bytes: b"<ahead>".as_slice().into() });
        // The body starts on screen row 1: slice 7 fills its rows 0 to 2.5,
        // slice 8 goes on from half of row 2, 20 pixels from the left: half
        // of column 2.
        app.apply(shown(vec![slice(7, 0, 5, 40, 0, 0), slice(8, 20, 0, 30, 2, 8), text.clone()], Vec::new()));
        let (mut terminal, written) = recording(20, 8);
        let out = write(&mut terminal, &written, &mut app);
        let at = |needle: &str| out.find(needle).unwrap_or_else(|| panic!("{needle:?} missing from {out:?}"));
        let seven = "\x1b7\x1b[2;1H\x1b_Ga=p,i=7,p=1,x=0,y=5,w=160,h=40,X=0,Y=0,C=1,q=2\x1b\\\x1b8";
        let eight = "\x1b7\x1b[4;3H\x1b_Ga=p,i=8,p=1,x=0,y=0,w=140,h=30,X=4,Y=8,C=1,q=2\x1b\\\x1b8";
        assert_eq!(at("\x1b[?2026h"), 0);
        assert!(at("<seven>") < at("cells") && at("cells") < at(seven) && at(seven) < at(eight), "{out:?}");
        assert!(out.ends_with(&format!("{eight}\x1b[?2026l<ahead>")), "{out:?}");
        let (buf, _) = render(&app);
        assert!((1..5).all(|y| (0..20).all(|x| buf[(x, y)].symbol() == " ")), "the cells under the slices are blank");

        let out = write(&mut terminal, &written, &mut app);
        assert!(!out.contains("\x1b_G"), "an unchanged frame places nothing: {out:?}");

        // Slice 8 moves and slice 7 leaves: 7 is unplaced once, 8 placed anew.
        app.apply(shown(vec![slice(8, 0, 0, 30, 0, 9), text.clone()], Vec::new()));
        let out = write(&mut terminal, &written, &mut app);
        assert_eq!(out.matches("\x1b_G").count(), 2, "{out:?}");
        assert!(out.contains("\x1b_Ga=d,d=i,i=7,p=1,q=2\x1b\\") && out.contains("\x1b[2;1H\x1b_Ga=p,i=8,p=1,x=0,y=0,w=160,h=30,X=0,Y=9,"), "{out:?}");
        assert!(!write(&mut terminal, &written, &mut app).contains("\x1b_G"), "a slice that left is unplaced once");

        // An overlay unplaces the slices, and its closing places them again.
        for overlay in [true, false] {
            app.help = overlay;
            let out = write(&mut terminal, &written, &mut app);
            assert_eq!(out.matches("\x1b_G").count(), 1, "{out:?}");
            assert_eq!(out.contains("a=d,d=i,i=8,p=1"), overlay, "{out:?}");
        }
        // An upload under the id replaces the image, and the slice goes out again after it.
        app.uploads.push(Upload { id: ImageId(8), bytes: b"<eight>".as_slice().into() });
        let out = write(&mut terminal, &written, &mut app);
        assert!(out.find("<eight>") < out.find("a=p,i=8") && out.contains("a=p,i=8"), "{out:?}");
        // Columns start at their rounded pixel, as rows do.
        assert_eq!([cell_at(20, 8.0), cell_at(20, 7.3), cell_at(21, 7.3), cell_at(0, 7.3)], [(2, 4), (2, 5), (2, 6), (0, 0)]);
    }

    #[test]
    fn a_smaller_sixel_image_rewrites_the_cells_it_no_longer_covers() {
        let (mut app, _) = app_with(Arc::new(Sixel::new(CellSize::FALLBACK, 256)), 20, 8);
        open(&mut app);
        let sixel = |data: &str, grid, col| Layer::Sixel { data: data.as_bytes().into(), grid, at: At { col, row: 0 } };
        app.apply(shown(vec![sixel("<left>", Grid::new(4, 2), 0), sixel("<right>", Grid::new(4, 2), 4)], Vec::new()));
        let (mut terminal, written) = recording(20, 8);
        write_frame(&mut terminal, &mut app).unwrap();
        // A key that redraws, such as `t`, paints the spread once more.
        app.sixel_fresh = true;
        write_frame(&mut terminal, &mut app).unwrap();

        // One 3x1 image replaces the spread: both rows of the old 8x2
        // rectangle go out blank before the new image paints.
        app.apply(shown(vec![sixel("<one>", Grid::new(3, 1), 0)], Vec::new()));
        let out = write(&mut terminal, &written, &mut app);
        assert!(out.contains("\x1b[2;1H        ") && out.contains("\x1b[3;1H        "), "{out:?}");
        assert!(out.contains("\x1b[2;1H<one>"), "{out:?}");

        // Once no image is left, its cells go out blank as well.
        let text = Layer::Text { lines: vec!["x".to_owned()].into(), at: At { col: 8, row: 0 } };
        app.apply(shown(vec![text], Vec::new()));
        let out = write(&mut terminal, &written, &mut app);
        assert!(out.contains("\x1b[2;1H   "), "{out:?}");
    }

    #[test]
    fn a_failed_frame_still_ends_the_update() {
        let (mut app, _) = app_with(Arc::new(HalfBlock::new(CellSize::FALLBACK)), 20, 6);
        open(&mut app);
        let text = Layer::Text { lines: vec!["cells".to_owned()].into(), at: At::default() };
        let sixel = Layer::Sixel { data: b"<fail>".as_slice().into(), grid: Grid::new(2, 1), at: At { col: 4, row: 2 } };
        app.apply(shown(vec![text, sixel], Vec::new()));
        let options = TerminalOptions { viewport: Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 20, 6)) };
        let written = Recorder::default();
        let mut terminal = Terminal::with_options(CrosstermBackend::new(FailingAt(written.clone())), options).unwrap();
        assert!(write_frame(&mut terminal, &mut app).is_err());
        let out = written.text();
        assert!(out.starts_with("\x1b[?2026h") && out.contains("cells"), "{out:?}");
        assert!(out.ends_with("\x1b[?2026l"), "{out:?}");
    }
}
