//! The start screen, which `yy` shows without a book: the books read last,
//! beside a house at night. Each of its lit windows stands for a book of the
//! list, and someone reads in the window of the selected one. The moon has
//! the phase of the day.

use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use yoyomi_state::{BookKey, Position};

use crate::draw::{safe_text, truncate, width};

/// How many books the list holds: one for each window of three floors.
pub const MAX_RECENT: usize = 9;
/// The narrowest screen and the lowest one that leave room for the house.
const MIN_COLS: u16 = 72;
const MIN_ROWS: u16 = 18;

/// What a key asks the app to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Open(BookKey),
    /// Take the book off the list and forget its position.
    Forget(BookKey),
}

#[derive(Default)]
pub struct Start {
    /// The books read last, the latest first; `None` until the list loads.
    recent: Option<Vec<(BookKey, Position)>>,
    cursor: usize,
}

impl Start {
    pub fn set(&mut self, recent: Vec<(BookKey, Position)>) {
        self.cursor = self.cursor.min(recent.len().saturating_sub(1));
        self.recent = Some(recent);
    }

    /// Takes `book` off the list.
    pub fn remove(&mut self, book: &BookKey) {
        let mut recent = self.recent.take().unwrap_or_default();
        recent.retain(|(listed, _)| listed != book);
        self.set(recent);
    }

    /// Handles a key of the list by its name, or returns `Err` for a key that
    /// means here what it means elsewhere.
    pub fn key(&mut self, key: &str) -> Result<Option<Action>, ()> {
        let recent = self.recent.as_deref().unwrap_or_default();
        let book = |i: usize| recent.get(i).map(|(book, _)| book.clone());
        match key {
            "j" | "down" => self.cursor = (self.cursor + 1).min(recent.len().saturating_sub(1)),
            "k" | "up" => self.cursor = self.cursor.saturating_sub(1),
            "enter" | "l" => return Ok(book(self.cursor).map(Action::Open)),
            "d" => return Ok(book(self.cursor).map(Action::Forget)),
            _ => match key.parse::<usize>() {
                Ok(n @ 1..=9) => return Ok(book(n - 1).map(Action::Open)),
                _ => return Err(()),
            },
        }
        Ok(None)
    }

    /// Draws the screen over `area`, with the moon of `now`, in seconds since
    /// 1970.
    pub fn draw(&self, buf: &mut Buffer, area: Rect, now: u64) {
        let scene = if area.width >= MIN_COLS && area.height >= MIN_ROWS { (area.width * 9 / 20).clamp(HOUSE as u16, 96) } else { 0 };
        if scene > 0 {
            let lit = self.recent.as_ref().map_or(0, Vec::len);
            // Without books, someone still reads in the first window.
            let night =
                Night { width: scene.into(), height: usize::from(area.height) * 2, lit: lit.max(1), reading: self.cursor, moon: moon_phase(now) };
            for y in 0..area.height {
                for x in 0..scene {
                    let color = |row| Color::from(night.pixel(x.into(), row));
                    let row = usize::from(y) * 2;
                    buf[(area.x + x, area.y + y)].set_char('▀').set_fg(color(row)).set_bg(color(row + 1));
                }
            }
        }
        let gap = if scene > 0 { 4 } else { 2 };
        let list = Rect { x: area.x + scene + gap, width: area.width.saturating_sub(scene + gap + 2), ..area };
        self.draw_list(buf, list);
    }

    fn draw_list(&self, buf: &mut Buffer, area: Rect) {
        let (accent, dim) = (Style::new().add_modifier(Modifier::BOLD).fg(Color::Indexed(212)), Style::new().add_modifier(Modifier::DIM));
        let Some(recent) = &self.recent else { return };
        let mut lines: Vec<[(String, Style); 2]> = vec![[("夜読み".into(), accent), ("  yoyomi".into(), dim)], Default::default()];
        if recent.is_empty() {
            lines.push([("Press ".into(), Style::new()), ("o to open a comic or a book".into(), Style::new())]);
            lines.push([("or start with yy book.cbz".into(), dim), Default::default()]);
        }
        let cols = area.width.min(64);
        // A short screen scrolls the list to keep the selected book in view.
        let rows = usize::from(area.height).saturating_sub(lines.len()).max(1);
        for (i, (book, at)) in recent.iter().enumerate().skip((self.cursor + 1).saturating_sub(rows)).take(rows) {
            let page = if at.pages > 0 { format!("{}/{}", at.page + 1, at.pages) } else { format!("p.{}", at.page + 1) };
            let room = cols.saturating_sub(page.len() as u16 + 6);
            // Books with one title, such as a comic in two formats, show their extensions.
            let twin = recent.iter().any(|(other, _)| other != book && title(other.path()) == title(book.path()));
            let name = if twin { safe_text(&book.path().file_name().unwrap_or_default().to_string_lossy()) } else { title(book.path()) };
            let name = truncate(&name, room);
            let pad = usize::from(room).saturating_sub(width(&name)) + 2;
            let (mark, style) = if i == self.cursor { (">", accent) } else { (" ", Style::new()) };
            lines.push([(format!("{mark} {} {name}{}", i + 1, " ".repeat(pad)), style), (page, dim)]);
        }
        let top = area.y + area.height.saturating_sub(lines.len() as u16) / 2;
        for (y, line) in (top..area.bottom()).zip(lines) {
            let mut x = area.x;
            for (text, style) in line {
                (x, _) = buf.set_stringn(x, y, text, usize::from(area.right().saturating_sub(x)), style);
            }
        }
    }
}

/// The name of the book at `path`: its file name without the extension.
fn title(path: &Path) -> String {
    safe_text(&path.file_stem().unwrap_or(path.as_os_str()).to_string_lossy())
}

/// How far the moon is through its phases at `now`: 0 is new, 0.5 full.
fn moon_phase(now: u64) -> f64 {
    const NEW_MOON: f64 = 947_182_440.0; // 2000-01-06 18:14 UTC
    const MONTH: f64 = 29.530_588_853 * 86_400.0;
    ((now as f64 - NEW_MOON) / MONTH).rem_euclid(1.0)
}

type Rgb = (u8, u8, u8);

/// The width of the house in pixels: three windows and the wall around them.
const HOUSE: usize = 38;
const WINDOW: (usize, usize) = (9, 8);
/// A window with the wall right of it and below it.
const BAY: (usize, usize) = (12, 12);
/// The wall above the first floor of windows, with the roof's edge.
const EAVES: usize = 4;

const WALL: Rgb = (24, 26, 38);
const ROOF: Rgb = (44, 46, 64);
const DARK: Rgb = (14, 18, 30);
const GLOW: Rgb = (255, 196, 104);

/// The window someone reads in: `#` is the reader against the light, `=` the
/// open book, and `o` the lamp on its cord `|`.
const READER: [&[u8; 9]; 8] = [b".......|.", b".###..ooo", b".####....", b".###.=.=.", b"..##.===.", b"#######..", b"#####....", b"#####...."];

/// The picture beside the list, by the pixel; a cell holds two, one above the
/// other.
struct Night {
    width: usize,
    height: usize,
    /// How many windows are lit.
    lit: usize,
    /// The window someone reads in.
    reading: usize,
    moon: f64,
}

impl Night {
    fn pixel(&self, x: usize, y: usize) -> Rgb {
        // A large screen shows a larger house. Stars stay one pixel.
        let scale = (self.width / HOUSE).min(self.height / (EAVES + 3 * BAY.1)).max(1);
        let (star, width, height) = (noise(x, y), self.width / scale, self.height.div_ceil(scale));
        // The ground stays at the bottom when the height does not divide.
        let (x, y) = ((x / scale).min(width - 1), (y + height * scale - self.height) / scale);
        let left = (width - HOUSE) * 3 / 5;
        // Tall screens show more dark floors, and more sky.
        let floors = ((height * 3 / 5).saturating_sub(EAVES) / BAY.1).max(3);
        let roof = height.saturating_sub(EAVES + floors * BAY.1);
        if x >= left && x < left + HOUSE && y >= roof {
            return self.house(x - left, y - roof);
        }
        // The roofs of the houses behind, lower and paler with the haze.
        let behind = height - height * (22 + noise(x / 11, 1) as usize % 16) / 100;
        if y >= behind {
            let window = x % 11 % 4 == 2 && (y - behind) % 5 == 2;
            return if window && noise(x, y).is_multiple_of(9) { (120, 92, 58) } else { (20, 27, 42) };
        }
        self.sky(x, y, width, height, star)
    }

    fn house(&self, x: usize, y: usize) -> Rgb {
        if y < 2 {
            return ROOF;
        }
        let (Some(across), Some(down)) = (x.checked_sub(3), y.checked_sub(EAVES)) else { return WALL };
        let (column, floor) = (across / BAY.0, down / BAY.1);
        let (px, py) = (across % BAY.0, down % BAY.1);
        if column >= 3 || px >= WINDOW.0 || py > WINDOW.1 {
            return WALL;
        }
        if py == WINDOW.1 {
            return ROOF; // the sill
        }
        let window = floor * 3 + column;
        if window >= self.lit {
            // Glass that mirrors a little of the sky.
            return if px + py < 5 { (22, 29, 46) } else { DARK };
        }
        if window != self.reading {
            // Curtains, each drawn to its own width, a little light between.
            let open = 3 + noise(window, 7) as usize % 3;
            return if px.abs_diff(4) * 2 < open { (222, 154, 78) } else { (150, 92, 52) };
        }
        match READER[py][px] {
            b'#' => (40, 26, 30),
            b'=' => (255, 246, 222),
            b'o' => (255, 238, 184),
            b'|' => (120, 78, 48),
            _ => GLOW,
        }
    }

    fn sky(&self, x: usize, y: usize, width: usize, height: usize, star: u32) -> Rgb {
        let (radius, depth) = (5.0, y as f64 / height as f64);
        let (dx, dy) = (x as f64 + 0.5 - width as f64 * 0.2 - 2.0, y as f64 + 0.5 - 8.0);
        let base = mix((10, 14, 30), (32, 48, 72), depth);
        if dx * dx + dy * dy <= radius * radius {
            // The edge of the light runs from one side to the other and back.
            let edge = (self.moon * std::f64::consts::TAU).cos() * (radius * radius - dy * dy).sqrt();
            let lit = if self.moon < 0.5 { dx > edge } else { dx < -edge };
            return if lit { (236, 230, 208) } else { mix(base, (70, 80, 104), 0.45) };
        }
        // Stars fade toward the roofs, as in the light of a town.
        match star % 260 {
            0 => mix(base, (220, 226, 240), 0.8 - depth),
            1 | 2 => mix(base, (220, 226, 240), 0.35 - depth / 3.0),
            _ => base,
        }
    }
}

fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let channel = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * t) as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

/// A number that looks random but stays the same for the same place, so the
/// stars do not move between frames.
fn noise(x: usize, y: usize) -> u32 {
    let mut n = (x as u32 + 1).wrapping_mul(0x9E37_79B1).wrapping_add((y as u32).wrapping_mul(0x85EB_CA77));
    for _ in 0..2 {
        n = (n ^ (n >> 15)).wrapping_mul(0x2C1B_3C6D);
        n = (n ^ (n >> 12)).wrapping_mul(0x297A_2D39);
    }
    n ^ (n >> 15)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(names: &[&str]) -> Start {
        let mut start = Start::default();
        let at = Position { page: 44, pages: 210, ..Position::default() };
        start.set(names.iter().map(|name| (BookKey::new(Path::new(name)), at)).collect());
        start
    }

    fn rows(start: &Start, cols: u16, screen_rows: u16) -> (Vec<String>, Buffer) {
        let area = Rect::new(0, 0, cols, screen_rows);
        let mut buf = Buffer::empty(area);
        start.draw(&mut buf, area, 0);
        ((0..screen_rows).map(|y| (0..cols).map(|x| buf[(x, y)].symbol()).collect()).collect(), buf)
    }

    #[test]
    fn keys_pick_a_book_of_the_list() {
        let mut start = start(&["/a.cbz", "/b.cbz", "/c.cbz"]);
        let book = |name: &str| BookKey::new(Path::new(name));
        assert_eq!(start.key("k"), Ok(None));
        assert_eq!(start.key("enter"), Ok(Some(Action::Open(book("/a.cbz")))));
        for _ in 0..5 {
            assert_eq!(start.key("j"), Ok(None));
        }
        assert_eq!(start.key("d"), Ok(Some(Action::Forget(book("/c.cbz")))));
        assert_eq!(start.key("2"), Ok(Some(Action::Open(book("/b.cbz")))));
        assert_eq!(start.key("9"), Ok(None), "no ninth book");
        assert_eq!(start.key("o"), Err(()), "other keys keep their meaning");
        start.set(Vec::new());
        assert_eq!((start.key("enter"), start.key("j")), (Ok(None), Ok(None)));
    }

    #[test]
    fn the_list_shows_with_and_without_the_house() {
        let start = start(&["/books/Berserk v03.cbz", "/books/a\x1b[31m very long title that runs past the edge of the list.epub"]);
        for (cols, screen_rows, house) in [(80, 24, true), (200, 60, true), (71, 24, false), (80, 17, false), (20, 5, false), (3, 1, false)] {
            let (rows, _) = rows(&start, cols, screen_rows);
            let all = rows.join("\n");
            assert_eq!(all.contains('▀'), house, "{cols}x{screen_rows}");
            assert!(cols < 40 || all.contains("> 1 Berserk v03") && all.contains("45/210"), "{all}");
            assert!(!all.contains('\x1b'));
        }
    }

    #[test]
    fn a_short_screen_keeps_the_selected_book_in_view() {
        let names: Vec<String> = (1..=9).map(|i| format!("/book {i}.cbz")).collect();
        let mut start = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
        for (downs, first, last) in [(0, 1, 6), (5, 1, 6), (3, 4, 9)] {
            (0..downs).for_each(|_| drop(start.key("j")));
            let all = rows(&start, 60, 8).0.join("\n");
            let shown: Vec<usize> = (1..=9).filter(|i| all.contains(&format!("{i} book {i}"))).collect();
            assert_eq!(shown, (first..=last).collect::<Vec<_>>(), "{all}");
            assert!(all.contains(&format!("> {} ", start.cursor + 1)), "{all}");
        }
    }

    #[test]
    fn books_with_one_title_show_their_extensions() {
        let (rows, _) = rows(&start(&["/a/big.cb7", "/a/big.cbt", "/a/other.cbz"]), 60, 10);
        let all = rows.join("\n");
        assert!(all.contains("1 big.cb7") && all.contains("2 big.cbt") && all.contains("3 other "), "{all}");
    }

    #[test]
    fn each_book_lights_a_window_and_the_selected_one_shows_the_reader() {
        // The windows by whether light comes out of them, and the bright one.
        let windows = |lit, reading| {
            let night = Night { width: HOUSE, height: EAVES + 3 * BAY.1, lit, reading, moon: 0.0 };
            let middle = |i: usize| night.pixel(3 + i % 3 * BAY.0 + 4, EAVES + i / 3 * BAY.1 + 2);
            let lights: Vec<usize> = (0..9).filter(|&i| middle(i).0 > 100 || i == reading).collect();
            let readers: Vec<usize> = (0..9).filter(|&i| night.pixel(3 + i % 3 * BAY.0 + 5, EAVES + i / 3 * BAY.1 + 2) == GLOW).collect();
            (lights, readers)
        };
        assert_eq!(windows(5, 3), ((0..5).collect(), vec![3]));
        assert_eq!(windows(1, 0), (vec![0], vec![0]));
        assert_eq!(windows(9, 8), ((0..9).collect(), vec![8]));
    }

    #[test]
    fn the_moon_keeps_its_calendar() {
        // Full on 2026-12-24 01:28 UTC, new on 2026-12-09 00:52 UTC.
        assert!((moon_phase(1_798_075_680) - 0.5).abs() < 0.03, "{}", moon_phase(1_798_075_680));
        let new = moon_phase(1_796_777_520);
        assert!(!(0.03..=0.97).contains(&new), "{new}");
    }
}
