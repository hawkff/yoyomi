//! Right-to-left spreads, as manga reads: page N on the right and N + 1 on
//! the left. The book says which way it reads; `m` overrides that per book,
//! and the saved position keeps the choice.

use std::sync::Arc;

use yoyomi_core::PageCache;

use super::{App, Pane};

impl Pane {
    /// Whether spreads of the pane's book run right to left: as the reader
    /// chose with `m`, or else as the book says.
    pub(super) fn reads_right_to_left(&self) -> bool {
        self.right_to_left.unwrap_or(self.book_right_to_left)
    }
}

impl App {
    /// `m`: the active pane's book the other way round, as the reader's
    /// choice for it. Webtoon and theater mode show no spreads.
    pub(super) fn toggle_right_to_left(&mut self) {
        if self.webtoon {
            let (mode, leave) = self.strip_mode();
            self.status = format!("right to left applies to spreads, not {mode} mode ({leave} to leave)");
            return;
        }
        let i = self.active;
        let pane = &mut self.panes[i];
        if pane.reader.is_none() {
            return;
        }
        let right_to_left = !pane.reads_right_to_left();
        pane.right_to_left = Some(right_to_left);
        self.status = if right_to_left { "right to left" } else { "left to right" }.to_owned();
        if self.spread_halves(i).is_some() {
            self.show_pane(i);
        }
    }

    /// The pane reading `book` learns that the book reads right to left. Its
    /// spread turns round unless the reader chose a direction.
    pub(super) fn on_right_to_left(&mut self, book: &Arc<PageCache>) {
        let Some(i) = self.pane_of(book) else { return };
        let pane = &mut self.panes[i];
        pane.book_right_to_left = true;
        if pane.right_to_left.is_none() && self.spread_halves(i).is_some() {
            self.show_pane(i);
        }
    }

    /// Takes the direction the native window closed with for the active
    /// pane: a change there, by `m`, is the reader's choice.
    pub(super) fn take_native_direction(&mut self, right_to_left: bool) {
        let pane = &mut self.panes[self.active];
        if pane.reads_right_to_left() != right_to_left {
            pane.right_to_left = Some(right_to_left);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use yoyomi_core::{At, Book, Cancel, CellSize, Grid, Layer, PageKind, Pixels, Result, Scene};
    use yoyomi_render::HalfBlock;
    use yoyomi_state::{BookKey, Position};
    use yoyomi_view::{Shown, Update};

    use super::*;
    use crate::app::tests::{FakeBook, app_with, deliver, keys, reader};
    use crate::app::{Event, Quit};

    /// A fake book whose metadata says it reads right to left.
    struct Manga(FakeBook);

    impl Book for Manga {
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn title(&self) -> &str {
            "Manga"
        }
        fn len(&self) -> usize {
            self.0.len
        }
        fn kind(&self, page: usize) -> PageKind {
            self.0.kind(page)
        }
        fn page(&self, page: usize, cancel: &Cancel) -> Result<Pixels> {
            self.0.page(page, cancel)
        }
        fn right_to_left(&self, cancel: &Cancel) -> Result<bool> {
            cancel.check()?;
            Ok(true)
        }
    }

    fn status_ends_with(app: &App, want: &str) {
        assert!(app.status_left().ends_with(want), "{}", app.status_left());
    }

    #[test]
    fn m_turns_spreads_round_and_keeps_turns_and_titles() {
        let mut app = reader(10);
        keys(&mut app, "m");
        status_ends_with(&app, "  ·  right to left");
        assert!(!app.page_request(0).right_to_left, "a single page has no direction");
        keys(&mut app, "s");
        assert!(app.page_request(0).right_to_left);
        assert_eq!(app.spread_halves(0), Some([(40, 40), (0, 39)]), "page 1 takes the right half");
        keys(&mut app, "j");
        app.wheel(1, 0);
        assert_eq!(app.panes[0].page, 4, "j and the wheel still turn forward");
        app.panes[0].loading = false;
        assert_eq!(app.title(0), "Fake  5-6/10", "the title counts pages in reading order");
        keys(&mut app, "m");
        status_ends_with(&app, "  ·  left to right");
        assert!(!app.page_request(0).right_to_left);
        assert_eq!(app.spread_halves(0), Some([(0, 39), (40, 40)]));
    }

    #[test]
    fn m_in_the_strip_modes_says_it_applies_to_spreads() {
        let mut app = reader(10);
        keys(&mut app, "tm");
        status_ends_with(&app, "right to left applies to spreads, not webtoon mode (t to leave)");
        keys(&mut app, "Tm");
        status_ends_with(&app, "right to left applies to spreads, not theater mode (T to leave)");
        assert_eq!(app.panes[0].right_to_left, None);
    }

    #[test]
    fn the_book_sets_the_direction_until_the_reader_chooses() {
        let (mut app, received) = app_with(Arc::new(HalfBlock::new(CellSize::FALLBACK)), 80, 24);
        let manga = Manga(FakeBook { len: 6, path: "/books/manga.cbz".into() });
        deliver(&mut app, 0, "/books/manga.cbz", Ok(Arc::new(manga)));
        keys(&mut app, "s");
        assert!(!app.page_request(0).right_to_left, "the direction loads in the background");
        let said = received.recv_timeout(Duration::from_secs(5)).expect("the direction loads");
        assert!(matches!(said, Event::RightToLeft(_)));
        app.on_event(said);
        assert!(app.page_request(0).right_to_left && app.panes[0].right_to_left.is_none());
        keys(&mut app, "m");
        let book = app.panes[0].reader.as_ref().expect("an open book").book.clone();
        app.on_event(Event::RightToLeft(book));
        assert!(!app.page_request(0).right_to_left, "the reader's choice wins");
    }

    #[test]
    fn the_choice_is_saved_and_restored_per_book() {
        let key = BookKey::new(Path::new("/books/fake.cbz"));
        let mut app = reader(5);
        keys(&mut app, "q");
        app.finish();
        assert_eq!(app.positions.get(&key).map(|position| position.right_to_left), Some(None), "no choice, none saved");

        let (mut app, _) = app_with(Arc::new(HalfBlock::new(CellSize::FALLBACK)), 80, 24);
        app.positions.set(&key, Position { page: 2, right_to_left: Some(true), ..Position::default() });
        deliver(&mut app, 0, "/books/fake.cbz", Ok(crate::app::tests::fake(5, "/books/fake.cbz")));
        keys(&mut app, "s");
        assert!(app.page_request(0).right_to_left, "the saved choice comes back");
        keys(&mut app, "mq");
        app.finish();
        assert_eq!(app.positions.get(&key).map(|position| (position.page, position.right_to_left)), Some((2, Some(false))));
    }

    #[test]
    fn mouse_slots_follow_the_halves() {
        let (mut app, _) = app_with(Arc::new(HalfBlock::new(CellSize::FALLBACK)), 80, 24);
        deliver(&mut app, 0, "/books/text.pdf", Ok(Arc::new(crate::select::tests::TextBook)));
        keys(&mut app, "sm");
        let cells = |col| Layer::Cells { grid: Grid::new(38, 20), colors: Arc::from([]), at: At { col, row: 0 } };
        app.apply(Update {
            shown: Some(Shown { page: 0, scene: Scene { layers: vec![cells(41), cells(1)] }, errors: Vec::new() }),
            ..Update::default()
        });
        let pages: Vec<(usize, u16)> = app.select_view(0).slots.iter().map(|slot| (slot.page, slot.x)).collect();
        assert_eq!(pages, [(0, 41), (1, 1)]);
    }

    #[test]
    fn the_direction_goes_to_the_native_window_and_back() {
        let mut app = reader(10);
        keys(&mut app, "sm");
        let (_, state) = app.native_state().expect("an open book");
        assert!(state.spread && state.right_to_left);
        let back = yoyomi_native::State { right_to_left: false, spread: true, ..yoyomi_native::State::default() };
        let closed = yoyomi_native::Outcome { state: back, action: yoyomi_native::Action::Return, error: None };
        app.native_done(yoyomi_native::State::default(), Ok(closed));
        assert_eq!(app.panes[0].right_to_left, Some(false));
        assert!(!app.page_request(0).right_to_left);

        // An unchanged direction stays the book's; `m` in the window saves with q there.
        let key = BookKey::new(Path::new("/books/fake.cbz"));
        for (right_to_left, saved) in [(false, None), (true, Some(true))] {
            let mut app = reader(10);
            let state = yoyomi_native::State { page: 3, right_to_left, ..yoyomi_native::State::default() };
            let closed = yoyomi_native::Outcome { state, action: yoyomi_native::Action::Save, error: None };
            app.native_done(yoyomi_native::State::default(), Ok(closed));
            assert_eq!(app.quit, Some(Quit::Save));
            app.finish();
            assert_eq!(app.positions.get(&key).map(|position| (position.page, position.right_to_left)), Some((3, saved)));
        }
    }

    #[test]
    fn the_browser_opens_a_right_to_left_book_with_its_direction() {
        let mut app = reader(5);
        app.open_browser = |_| Ok(());
        keys(&mut app, "me");
        let port = app.web.port().expect("the server runs");
        let link = app.status_left().split("  ·  ").last().expect("the link").to_owned();
        let path = link.strip_prefix(&format!("http://127.0.0.1:{port}")).expect("a local link");
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        std::io::Write::write_all(&mut stream, request.as_bytes()).unwrap();
        let mut reply = String::new();
        std::io::Read::read_to_string(&mut stream, &mut reply).unwrap();
        let location = reply.lines().find_map(|line| line.strip_prefix("Location: ")).expect("a redirect");
        assert!(location.ends_with("b/0/?p=0&rtl=1"), "{location}");
        app.finish();
    }
}
