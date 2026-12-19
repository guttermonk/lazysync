//! How the cursor row is drawn, checked against a real render.
//!
//! The unit tests in `config::theme` pin what `cursor_style` returns; these
//! pin what ratatui then does with it. The distinction matters for
//! `cursor = "bold"`, whose whole behaviour rests on a style with no colours
//! being *patched* over the row rather than replacing it -- a thing no
//! assertion about a `Style` can show.

use std::fs;

use lazysync::{
    app::App,
    config::{theme::CursorMark, Config},
};
use ratatui::{
    backend::TestBackend,
    style::{Color, Modifier},
    Terminal,
};
use tempfile::TempDir;

/// One directory, so the row under the cursor has a colour of its own to
/// keep or lose: `dir` is blue, and `file` in the default preset is `Reset`.
fn one_dir() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("left/alpha")).unwrap();
    fs::create_dir_all(dir.path().join("right")).unwrap();
    dir
}

/// The style of the first cell of the `alpha` row, as drawn.
fn cursor_row_style(cursor: CursorMark) -> ratatui::buffer::Cell {
    let dir = one_dir();

    let mut config = Config::default();
    config.theme.cursor = cursor;

    let mut app = App::new(config, dir.path().join("left"), dir.path().join("right")).unwrap();

    let mut terminal = Terminal::new(TestBackend::new(110, 12)).unwrap();
    terminal
        .draw(|frame| lazysync::ui::draw(frame, &mut app))
        .unwrap();

    let buffer = terminal.backend().buffer();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width.saturating_sub(5) {
            let word: String = (0..5).map(|i| buffer[(x + i, y)].symbol()).collect();
            if word == "alpha" {
                return buffer[(x, y)].clone();
            }
        }
    }
    panic!("the entry was not drawn at all");
}

/// The default, unchanged: the row is repainted, and `alpha` stops being
/// blue while the cursor is on it.
#[test]
fn a_filled_cursor_paints_over_the_row() {
    let cell = cursor_row_style(CursorMark::Fill);

    assert_eq!(cell.fg, Color::Black);
    assert_eq!(cell.bg, Color::Cyan);
}

/// lazygit's way. The claim being tested is the one that matters and the one
/// that could silently not work: the directory is *still blue*, with weight
/// added rather than colour replaced.
#[test]
fn a_bold_cursor_keeps_the_row_blue() {
    let cell = cursor_row_style(CursorMark::Bold);

    assert_eq!(
        cell.fg,
        Color::Blue,
        "a directory under the cursor must still look like a directory"
    );
    assert_eq!(cell.bg, Color::Reset, "nothing is painted behind it");
    assert!(cell.modifier.contains(Modifier::BOLD));
}
